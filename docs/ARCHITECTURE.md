# crate-vault: Architecture

A file storage and serving server. A small Rust service owns **writes,
metadata and authorisation**. Nginx owns **reads**. The two meet at a single
point: the `X-Accel-Redirect` header.

```
                         ┌──────────────────────────── host ─────────────────────────────┐
                         │                                                               │
  client ──HTTPS──► Nginx│:443                                                           │
                         │   /v1/*  ──proxy (streaming, no buffering)──► crate-vault     │
                         │   /d/*   ──proxy (no body)─────────────────►  127.0.0.1:8088  │
                         │   /p/*   ──proxy (no body)─────────────────►   │ axum + tokio │
                         │                                                │              │
                         │   ◄──── 200, empty body, X-Accel-Redirect ─────┤              │
                         │                                                ▼              │
                         │   /_vault/{public,private}/  (internal)     redb  meta.redb   │
                         │        │ sendfile, Range, ETag                                 │
                         │        ▼                                                       │
                         │   ~/crate-vault/ ── public/  private/  .crate/                 │
                         └───────────────────────────────────────────────────────────────┘
```

## 1. Why this split

| Concern | Who | Why |
|---|---|---|
| TLS, rate limits, slow clients | Nginx | It is already very good at this. |
| Byte serving: sendfile, `Range`, `If-Range`, ETag, HEAD, media seeking | Nginx | Zero-copy kernel sendfile; it implements resume and streaming correctly out of the box. |
| Upload handling, path validation, ids, metadata, tokens, API auth | Rust app | Needs logic and state. |

On a download the app reads a few hundred bytes from redb and answers with an
empty response. It never streams file bytes, so a large download costs the app
the same as a small one, and the app stays at about 8 MB RSS with a 4 MB
binary.

## 2. On-disk layout

```
~/crate-vault/                                  0750  (storage_root, configurable)
├── public/                                     0750
│   └── assets/9c/1e/9c1e5a...                  0640
├── private/
│   └── payroll/payslips/2026/                  ← logical path (≤ 3 segments, auto-created)
│       └── f7/4d/                              ← shard = id[0..2] / id[2..4]
│           └── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d   ← UUIDv4, no hyphens, no extension
└── .crate/                                     0700  (never mapped in nginx)
    ├── meta.redb                               metadata DB
    ├── tmp/                                    multipart uploads in flight
    └── uploads/                                tus uploads in flight
```

* **Logical path.** Clients send `path` (for example `payroll/payslips/2026`).
  It may have at most 3 segments, and each segment must match
  `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Because this is an allow-list, `..`,
  `.hidden`, absolute paths, `\`, NUL, `%2e%2e` and Unicode look-alikes are all
  rejected. Missing directories are created (`mkdir -p`, mode 0750).
* **Sharding.** Each file is placed under two 2-hex-character levels taken from
  its id (`f7/4d/`). That gives 65,536 buckets per logical directory, so even
  millions of files per folder keep directory sizes small. Directory lookups
  stay fast and tools like `ls` and `rsync` stay usable.
* **The name is the id.** The stored file has no extension and nothing taken
  from the client. The original name, content type, size and SHA-256 live only
  in metadata. Because no user input reaches the filename, injection and
  collision attacks on the filesystem are not possible.
* **Atomic writes.** Bytes go to `.crate/tmp` (or `.crate/uploads`) first, are
  `fsync`ed, then `rename(2)`d into place, and the parent directory is
  `fsync`ed. Nginx can never serve a half-written file, and a crash leaves at
  worst an orphan in `.crate/`, which GC removes.

## 3. Metadata store (fast lookup)

`redb` is an embedded, pure-Rust, ACID key-value store kept in a single file.
It needs no server, no C dependency and no migrations.

| table | key | value |
|---|---|---|
| `files` | id | `{id, visibility, path, name, content_type, size, sha256, created_at}` |
| `path_index` | `private/payroll/payslips/2026/<id>` | – |
| `tokens` | **SHA-256(token)** | `{file_id, disposition, expires_at, claim?}` |
| `uploads` | upload id | tus session `{length, offset, path, name, ..., file_id?}` |

* id → metadata is a single B-tree lookup (O(log n)).
* Listing a folder is a prefix range scan over `path_index`. Direct children
  are the default; pass `recursive=true` for the whole subtree.
* Only token hashes are stored, so a leaked database backup contains no usable
  download links.
* The physical location is derived (`visibility/path/aa/bb/id`) rather than
  stored, so metadata and layout cannot drift apart.

## 4. Upload paths

### 4.1 Simple: `POST /v1/files` (multipart)

Fields: `path`, `private` (`0`/`1`, default **1**), `file`.

The file part is streamed chunk by chunk to `.crate/tmp`, and SHA-256 and the
size limit are computed while it streams. Memory use stays constant whatever
the file size. Nginx runs with `proxy_request_buffering off`, so it does not
spool the body to disk first. Field order does not matter.

### 4.2 Resumable / chunked: tus 1.0 (`/v1/uploads`)

The server implements the [tus](https://tus.io/protocols/resumable-upload)
core protocol plus the creation, termination and expiration extensions, so
off-the-shelf clients (Uppy, tus-js-client, tus-py-client, TUSKit, ...) work
unchanged.

```
POST  /v1/uploads           Upload-Length: 2500000
                            Upload-Metadata: path <b64>,private <b64>,filename <b64>,sha256 <b64>
  ◄── 201 Location: /v1/uploads/<id>

PATCH /v1/uploads/<id>      Upload-Offset: 0        (1 MB chunk)
  ◄── 204 Upload-Offset: 1000000
          ✗ network drops ✗
HEAD  /v1/uploads/<id>
  ◄── 200 Upload-Offset: 1000000                     ← resume point
PATCH /v1/uploads/<id>      Upload-Offset: 1000000  ...
  ◄── 204 Upload-Offset: 2500000, Crate-File-Id: f74d...   ← finalised
```

Correctness details:

* **Per-upload lock.** Two concurrent PATCHes to one upload get `423`, so
  writes never interleave.
* **Offset check.** A PATCH whose offset does not match the server's gets
  `409`.
* **Crash safety.** Before appending, the partial file is truncated back to
  the last *committed* offset. Bytes written after a crash but never recorded
  are discarded instead of corrupting the file.
* **Interrupted body.** The bytes that did arrive are kept and committed, so
  the client resumes exactly where the connection dropped.
* **Finalise.** The partial file is hashed and checked against the optional
  `sha256`, then renamed into the sharded path. The file metadata and the
  "session complete" marker are written in **one transaction**.
* **Expiry.** An idle session expires after `session_ttl_secs`; each chunk
  refreshes it. GC deletes expired partials.

## 5. Serving: temporary, one-time URLs

### 5.1 Issuing

`POST /v1/files/{id}/links  {"ttl_secs": 300, "disposition": "attachment"}`

```json
{ "url": "https://files.example.com/d/Qm9...43 chars.../payslip.pdf",
  "expires_at": 1764400000, "ttl_secs": 300, "mode": "bound" }
```

* The token is 32 bytes from the OS CSPRNG, base64url encoded (256 bits), so
  it cannot be guessed.
* Only `SHA-256(token)` is stored.
* The TTL is configurable (`default_ttl_secs`) and capped (`max_ttl_secs`).
* The trailing file name is cosmetic and ignored by the server. It lets
  `wget` and `curl -O` save the file under a sensible name.

### 5.2 Redeeming

```
GET /d/<token>          (nginx → app, X-Real-IP added by nginx)
  app: hash token → redb lookup → claim (single-writer txn, race-free)
  app ◄── 200, empty body
          X-Accel-Redirect: /_vault/private/payroll/payslips/2026/f7/4d/f74d...
          Content-Type: application/pdf
          Content-Disposition: attachment; filename="payslip.pdf"; filename*=UTF-8''payslip.pdf
          Cache-Control: private, no-store
  nginx: internal redirect → sendfile with Range / ETag / If-Range
```

Content-Type, Content-Disposition and Cache-Control from the app survive the
internal redirect. The end-to-end test checks this against nginx 1.24.
Security headers (`nosniff`, `CSP: sandbox`, `Referrer-Policy`) are added in
the internal location.

### 5.3 "One-time" vs. resume: two modes

A strictly single-use URL conflicts with resume, because resuming means
requesting the same URL again with `Range:`. The server therefore offers two
modes:

| | `strict` | `bound` (default) |
|---|---|---|
| First GET | deletes the token | **claims** it for this client: SHA-256(IP + User-Agent) |
| `Range` in that first response | ✅ | ✅ |
| Later GET / resume, same client | ❌ 404 | ✅ until `resume_window_secs` after the claim |
| Later GET, any other client | ❌ 404 | ❌ 404 |
| HEAD | never consumes | never consumes (link previews and scanners cannot burn links) |

In both modes the link can be *claimed* exactly once. The claim runs inside
redb's single-writer transaction, so two simultaneous first requests cannot
both succeed. `bind_ip = false` binds only to the User-Agent, for mobile
clients that change networks mid-download.

Every failure returns the same `404`: unknown, malformed, expired, consumed,
claimed by someone else, or file deleted. A caller learns nothing from probing.

### 5.4 Public files

`GET /p/{id}/{name}` is a permanent, cacheable URL (`Cache-Control: public`),
returned as `public_url` at upload time. It goes through the same
X-Accel-Redirect path, so public files keep their real Content-Type and name.
A private id requested on `/p/` gets `404`. One-time links work for public
files too.

## 6. Security model

| Threat | Mitigation |
|---|---|
| Path traversal / odd names | Allow-list path segments, ≤ 3 depth; the stored filename is a server-generated UUID |
| Direct access to the disk tree | Files only reachable through `internal` nginx locations; only `public/` and `private/` are mapped; `.crate/` never is; `disable_symlinks on` |
| Guessing or brute-forcing links | 256-bit tokens, uniform 404, nginx `limit_req` on `/d/` |
| Link sharing / replay | One-time claim bound to a client fingerprint; TTL; resume window |
| DB leak | Token hashes only; API keys stored as SHA-256 hashes |
| Token leakage through logs | App logs route templates (`/d/{token}`), never URIs; nginx `log_format` redacts `/d/<token>` |
| API abuse | Bearer API keys compared in constant time (`subtle`); app bound to loopback |
| Stored XSS via uploaded HTML/SVG | Default `attachment`; `X-Content-Type-Options: nosniff`; `Content-Security-Policy: sandbox`; content type sanitised. Serving from a dedicated domain is recommended. |
| Large / slow uploads exhausting resources | Streaming with a hard size limit while streaming; no body buffering; tus chunking |
| Partial or corrupt files | tmp → fsync → rename → fsync dir; SHA-256 recorded; optional end-to-end checksum for tus |
| Process compromise | systemd sandbox (`ProtectSystem=strict`, write access only to the vault, no capabilities, seccomp filter), `UMask=0027` |

Permissions: the app runs as user `crate`. Files are `0640` and directories
`0750`. The nginx worker user joins group `crate`, so it can **read** the
vault but never write to it. `.crate/` is `0700`, so nginx cannot read
metadata even if it is misconfigured.

## 7. Housekeeping

A background task runs every `gc_interval_secs`. It removes expired or used-up
tokens and expired tus sessions with their partial files. It also deletes
staging files older than a day left in `.crate/tmp`.

## 8. API summary

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/v1/files` | key | multipart upload (`path`, `private`, `file`) |
| GET | `/v1/files?path=&private=&recursive=&limit=` | key | list a folder |
| GET | `/v1/files/{id}` | key | metadata |
| DELETE | `/v1/files/{id}` | key | delete (outstanding links stop working) |
| POST | `/v1/files/{id}/links` | key | issue a temporary one-time URL |
| OPTIONS | `/v1/uploads` | – | tus capability discovery |
| POST | `/v1/uploads` | key | tus: create |
| HEAD | `/v1/uploads/{id}` | key | tus: get the resume offset |
| PATCH | `/v1/uploads/{id}` | key | tus: append a chunk |
| DELETE | `/v1/uploads/{id}` | key | tus: abort |
| GET/HEAD | `/d/{token}[/{name}]` | token | one-time download |
| GET/HEAD | `/p/{id}[/{name}][?inline=1]` | – | public file |
| GET | `/healthz` | – | liveness |

## 9. Trade-offs and extension points

* **Single node.** redb allows one process per database file. To scale out,
  shard by logical path across nodes, or reimplement `Store` on Postgres. Its
  surface is small: about 12 methods. Bytes can move to object storage with
  nginx `proxy_pass` to S3 in the internal location, without changing the API.
* **Fingerprint binding is best-effort.** IP + User-Agent stops casual
  forwarding of a claimed link. It does not stop an attacker on the same
  network who also copies the User-Agent. `strict` mode closes that gap at the
  cost of resume.
* **Backups.** Back up `meta.redb` together with `public/` and `private/`.
  Do not copy `meta.redb` with plain `cp` while the server is writing. Use a
  filesystem snapshot (LVM, ZFS, btrfs) or stop the service briefly. File
  bytes never change after commit, so incremental `rsync` of the data tree is
  cheap.
* **Not included, easy to add:** per-key scopes (read-only keys, path
  prefixes), a Unix socket listener, server-side encryption at rest (use LUKS
  or fscrypt below the vault instead), virus scanning before finalise, and
  tus `checksum` / `concatenation` extensions for parallel chunk uploads.
