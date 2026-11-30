# crate-vault: Architecture

A file storage and serving server. A small Rust service owns **writes,
metadata, thumbnails and authorisation**. Nginx owns **reads**. Redis/Valkey
holds the **temporary links**.

```
                     ┌─────────────────────────────── host ───────────────────────────────┐
                     │                                                                    │
 client ──HTTPS──► Nginx :443                                                             │
                     │  /v1/files/<id|token|url> GET/HEAD/DELETE (no body) ─►  crate-vault │
                     │  every other /v1/*  ─ proxy, streamed ──────────────►  127.0.0.1:8088
                     │                                      ┌───────────────────────────┐ │
                     │                                      │ guard: allowlist → rate   │ │
                     │  ◄── 200, empty, X-Accel-Redirect ── │ auth (management routes)  │ │
                     │                                      │ handlers                  │ │
                     │                                      └──┬─────────┬─────────┬────┘ │
                     │  /_vault/{public,private}/ (internal)   │         │         │      │
                     │      │ sendfile · Range · ETag      redb meta  Redis/Valkey ffmpeg │
                     │      ▼                              (files,   (links+TTL) (video  │
                     │  ~/crate-vault/ public/ private/     ids, uploads)        thumbs)  │
                     └────────────────────────────────────────────────────────────────────┘
```

## 1. Responsibilities

| Concern | Who | Why |
|---|---|---|
| TLS, slow clients, coarse rate limit | Nginx | It is already very good at this. |
| Byte serving: sendfile, `Range`, `If-Range`, ETag, HEAD | Nginx | Zero-copy; resume and media seeking work correctly out of the box. |
| IP allowlists, per-IP rate limits | App (`net.rs`) | Configurable per class (management API / serving), applied before auth. |
| Uploads, ids, paths, metadata, soft delete, purge | App + redb | Needs logic and durable state. |
| Temporary links | App + **Redis/Valkey** | Native TTL expiry; atomic claim with Lua; shared across instances. |
| Thumbnails | App (`media.rs`) + ffmpeg for video | Bounded, sandboxed rendering. |

## 2. Ids

Every file has a **file id**: a UUIDv4 in 32 lowercase hex characters. It is the stored file name. A caller
may also give their **own id** at upload (for example Frappe's `/private/files/vp.jpeg`), kept as the
`foreign_id`. Both work in the same single `{id}` argument of every endpoint.

| Caller's `id` at upload | File id | `foreign_id` |
|---|---|---|
| none | generated | `null` |
| a UUIDv4 (any case, with or without hyphens) | **that UUID** | `null` |
| anything else | generated | the value, exactly as given |

* A foreign id is an **opaque string** that never touches the filesystem: slashes, spaces and Unicode are
  fine (max 512 bytes, no control characters, no leading/trailing whitespace). It is matched exactly
  (case-sensitive; `/a` is not `a`). UUID-shaped values that are not v4 (and md5-like hex) are ordinary
  foreign ids.
* An id may not start with a route word (`info list link revoke status thumbnails upload`), because that
  path belongs to another endpoint.
* **Uniqueness** is vault-wide and **always 409**: an active file or a running upload holds both its ids. A
  soft-deleted file releases the foreign id at once and keeps the file id until it is purged.
* The id is **reserved in the metadata before any byte is moved into place** (one transaction), so two
  concurrent uploads of the same id cannot both succeed.
* In URL paths the whole id must be percent-encoded (`%2Fprivate%2Ffiles%2Fvp.jpeg`); raw slashes also work,
  but proxies may rewrite `//` and `..`. Public URLs always contain the file id, never the foreign id, which
  may be a business identifier.

`{x}` in `GET /v1/files/{x}` additionally accepts a **token** (43 characters) or one of our own **URLs**
(`<public_base_url>/v1/files/...`; any other URL-looking value is just an id). Resolution order: token
(if it redeems), then id. A token-shaped id therefore still works if no such token exists.

## 3. On-disk layout

```
~/crate-vault/                                   0750  (storage_root, configurable)
├── public/
│   └── site/9c/9c1e5a...                        original
│   └── site/9c/9c1e5a....md.jpg                 thumbnail (size "md")
├── private/
│   └── payroll/payslips/2026/                   ← logical path (≤ 3 segments, auto-created)
│       └── f7/                                  ← first two hex chars of the file id
│           ├── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d          original (no extension)
│           ├── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d.sm.jpg   thumbnails, rendered on demand
│           └── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d.md.jpg
└── .crate/                                      0700  (never mapped in nginx)
    ├── meta.redb                                metadata DB
    ├── tmp/                                     multipart uploads / thumbnails in flight
    └── uploads/                                 resumable uploads in flight
```

* **Logical path.** At most 3 segments, each matching the allow-list
  `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. This rules out `..`, hidden names,
  absolute paths, `\`, NUL, `%2e%2e` and Unicode look-alikes. Missing
  directories are created.
* **One prefix directory.** Under the user's path there is exactly one extra
  level, named after the file id's first two hex characters (up to 256 buckets).
* **The name is the file id.** Nothing else the client sends reaches the filesystem.
* **Atomic writes.** Bytes go to `.crate/` and are fsynced, then renamed
  into place, and the parent directory is fsynced. Nginx can never serve a partial file.

## 4. Metadata (redb) and links (Redis/Valkey)

**redb** (embedded, ACID, single file) holds durable state:

| table | key | value |
|---|---|---|
| `files` | file id | `{file_id, foreign_id, status, visibility, path, name, content_type, size, sha256, created_at, kind, thumbnail, deleted_at?}` |
| `uploads` | file id | a running upload (offset, declared length, expected sha256, expiry) |
| `foreign` | the caller's id | file id (active files and running uploads only) |
| `by_path` | `<path>\0<name>\0<file id>` | – (active files; gives name-sorted listings) |
| `folders` | `<parent>\0<child>` | public/private file counts below the folder (browsing) |
| `trash` | `<deleted_at>:<file id>` | – (the purge queue) |

A file's life: **reserved** (upload running) → **active** (last byte stored) → **deleted** (soft) → gone (purged).

**Redis/Valkey** holds the temporary links, which expire on their own:

```
<prefix>link:<sha256(token)>   HASH  data=<{file_id, variant, size, disposition, one_time, expires_at}>
                                     once=0|1   fp=<fingerprint, set on claim>
                               TTL   link TTL  →  resume window after a bound claim
```

* Only the token's hash is stored. A Redis dump or `MONITOR` session contains no usable URLs.
* Expiry uses Redis's native TTL, so there is no garbage collection.
* Redemption is one **Lua script**, which makes check-and-claim atomic even with several app instances on one Redis.
* **Fail closed:** if Redis is unreachable, links fail with `503` and `Retry-After`. Connection and response
  timeouts are 2 s. Startup fails after 10 s instead of hanging.

## 5. Uploads

`POST /v1/files` has two forms. Both end in the same step (verify, move into place, activate), and both take
`path`, `private` (`0`/`1`, default **1**) and `id`.

* **Resumable (tus 1.0)**, selected by a `Tus-Resumable` header: the default for backends. Creating the
  upload reserves the file id and your id, answers `201` with the file object (`status: "uploading"`) and a
  `Location`. Chunks go to `PATCH /v1/files/upload/{id}`, `HEAD` tells where to resume, `DELETE` aborts.
  `{id}` can be **your own id**, so an interrupted client resumes knowing nothing else. It is standard tus
  (core, creation, termination, expiration), so stock clients work. The file is invisible (not in `info`, `list`
  or serving) until the last byte arrives. Idle sessions expire after `session_ttl_secs` and release their
  ids; `max_pending_sessions` caps them (`503`).
* **One request (multipart)**: streamed to disk while SHA-256 and the size limit are checked; constant memory.
  Unknown and duplicate parts are rejected.

Shared behaviour: free disk space is checked first (`507` below `min_free_bytes`); an optional end-to-end
`sha256` (tus metadata) discards the upload on mismatch (`409`); a per-upload lock (`423`), offset checks
(`409`) and truncate-to-committed-offset crash recovery protect resumable uploads. The **type is detected
from magic bytes** (images: JPEG/PNG/GIF/WebP/BMP/TIFF; videos: MP4/MOV/3GP, WebM/MKV, AVI, FLV, MPEG-PS/TS),
whatever the client claimed.

## 6. Serving and thumbnails

`GET|HEAD /v1/files/{x}` is the **only endpoint that sends bytes**, and it needs no API key:

| `{x}` is | Result |
|---|---|
| a **temporary link** (token or our URL) | the file, in the rendition fixed when the link was created |
| the id of a **public** file (file id or your own id) | the file: a thumbnail for images/videos by default; `?original=true` for the original; `?size=` for another thumbnail size |
| the id of a **private** file | **generic `404`**, with or without an API key. Private files are reachable only through temporary links. |
| unknown / expired / used / foreign / revoked / deleted | the same generic `404` |

`?dwn=true` forces a download. Without it, safe types (raster images, video, audio, PDF, plain text) are shown
in the browser and anything else (HTML, SVG, XML...) is always sent as an attachment.

**Images and videos are served as thumbnails by default; the original must be requested explicitly** (`original: true`
when creating a link, `?original=true` on a public URL).

* **The rendition is locked into the link.** `original=true` or `size=` on a temporary link is ignored: a
  thumbnail link can never be turned into an original download by editing the URL.
* **Named sizes only** (`sm/md/lg` by default). Other sizes get `400`, so nobody can fill the disk or burn CPU
  with arbitrary sizes.
* **When thumbnails are made.** The default size is rendered right after upload (`eager`); other sizes on first
  use. A thumbnail link is rendered *before* it is issued, so a one-time link is never burnt on a failed render.
* **Status** is tracked: `none | pending | ready | failed`. A failed render makes link creation answer `409`
  (use the original). `POST /v1/files/thumbnails/{id}` clears the thumbnails and renders again.
* **Images** are decoded in-process by the pure-Rust `image` crate. A header-only pass rejects images over
  `max_input_pixels`; the decoder has allocation limits; EXIF orientation is applied; transparency is flattened
  onto white.
* **Videos** use `ffmpeg` as a child process with `-format_whitelist` (only real video demuxers: without it the
  `concat` demuxer could read neighbouring files; verified with ffmpeg 6.1), `-protocol_whitelist file`,
  `-max_alloc`, a hard timeout and `kill_on_drop`. One frame is taken about 1 s in.
* Thumbnails are re-encoded JPEGs, so **EXIF/GPS metadata is never served** from a thumbnail.
* **Load limits:** one render per (file, size) at a time, `concurrency` renders in total.

## 7. Links

`POST /v1/files/link/{id}`: body (all optional) `ttl_secs`, `one_time`, `original`, `size`, `disposition`.

* The token is 256 bits from the OS CSPRNG. The TTL is configurable and capped.
* **Private files** always get a temporary link. **Public files** get their **permanent URL**
  (`<base>/v1/files/<file id>/<name>`, `permanent: true`) unless the body contains `ttl_secs` or `one_time`
  (either key, any value): then a temporary link is created. A permanent URL cannot be revoked; deleting the file
  removes it (browsers and CDNs may keep a cached copy for up to the public `max-age`, one hour).
* `DELETE /v1/files/revoke/{token or url}` revokes a temporary link early.
* `GET /v1/files/status/{token or url}` (API key required) looks at a link without using it: validity, expiry,
  whether a client claimed it, the file it belongs to.

### Configurable one-time usage

| setting | effect |
|---|---|
| `link.one_time = true/false` | server default: single-use or reusable until expiry |
| `link.allow_override` | whether callers may choose per link with `"one_time"` |
| `link.one_time_mode = bound` | the first GET *claims* the link for that client (SHA-256 of IP + User-Agent). Only that client may re-request it, for Range/resume, during `resume_window_secs`. |
| `link.one_time_mode = strict` | the first GET deletes the link (no resume after a broken download) |

`HEAD` and `status` never consume a link, so link previews and scanners cannot burn it.

### Redemption

```
GET /v1/files/<token>/<name>      nginx adds X-Real-IP
  app: guard (allowlist, rate limit) → Lua redeem in Redis → redb lookup (active file?)
       → (thumbnail? ensure rendered)
  ◄── 200, empty body, X-Accel-Redirect: /_vault/private/.../f7/<id>[.md.jpg]
      Content-Type / Content-Disposition / Cache-Control: private, no-store
  nginx: internal redirect → sendfile with Range / ETag / If-Range
```

## 8. Deleting and purging

`DELETE /v1/files/{id}` is a **soft delete**: the row is marked deleted and queued in `trash`; the file is gone at
once from lookups, listings, links, public URLs and thumbnails (all `404`), the caller's own id is released, and
the folder counters drop. The bytes and thumbnails **stay on disk**. A background job (`gc.rs`, every
`gc_interval_secs`) removes, for every file deleted more than `purge.retention_days` ago, the original, all
thumbnails, then the row (in that order, so a crash just leaves it to be retried). There is no API for the
purge. `purge.enabled = false` keeps deleted files forever; `retention_days = 0` purges at the next run. On an
unfinished upload `DELETE` aborts it instead and frees its ids.

## 9. Browsing

`GET /v1/files/list?path=` returns the sub-folders and the files **directly inside** a folder (`/payroll` and
`payroll` are the same; empty or `/` is the top level), folders first, each sorted by name, paged with an
opaque cursor. Folders are derived from the `folders` counters (kept in step by upload, delete and purge), so
listing is a range scan, not a tree walk, and a folder with only deleted files disappears. `private=0|1` looks at
one tree; by default both are merged. `thumbs=true` adds reusable `thumbnail_url`s to images whose thumbnail
already exists (a listing never starts a render).

## 10. Access control

### Client IP

`X-Real-IP` is believed **only when the TCP peer is in `trusted_proxies`** (Nginx on loopback by default).
Anyone else who sends the header is identified by the peer address, so it cannot be used to dodge allowlists
or limits. `::ffff:a.b.c.d` is normalised to IPv4. Behind a CDN or load balancer, configure Nginx's `real_ip`
module so that `$remote_addr` is the real client.

### Classes: IP allowlists and rate limits (default: open to all)

| class | covers | allowlist | rate limit |
|---|---|---|---|
| management | every `/v1/files/...` route except serving, and `DELETE /v1/files/{id}`; API key required | `ip_allowlist.upload` | `rate_limit.upload` |
| serving | `GET`/`HEAD /v1/files/{x}`; no key | `ip_allowlist.download` | `rate_limit.download` |

CIDR lists; an empty list allows everyone. Blocked requests get `403` and are logged. Each class has a token
bucket per client (`per_second` sustained plus `burst`), answered with `429` and `Retry-After`. IPv6 clients are
bucketed **per /64**. The check runs **before authentication**, so wrong API keys consume budget. Memory is
capped (`max_tracked_ips`). Limits are per instance; Nginx `limit_req` stays in front as a coarse first line.

### Nginx layout

The shipped config has a regex location for `GET/HEAD/DELETE /v1/files/<anything except the management words>`
(redirect-allowed, no request body, serving rate limit) and a strict `/v1/` location for everything else, where
`X-Accel-Redirect` is ignored. The internal `/_vault/...` locations are the only way to the bytes.

## 11. Security review: threats and mitigations

| Threat / loophole | Mitigation |
|---|---|
| Path traversal, odd names | Allow-listed path segments, depth ≤ 3; the stored name is a server UUID; the caller's id never touches the filesystem; thumbnail sizes validated |
| Caller's id colliding with another file or with a route | Vault-wide uniqueness reserved in one transaction (always 409); ids starting with a route word refused; UUIDv4-shaped ids become the file id |
| Private file reached by guessing an id | Serving by id works for public files only; a private id yields the same generic 404 as a missing file, key or not |
| Direct disk access | Files only via `internal` nginx locations; only `public/` and `private/` are mapped, never `.crate/`; `disable_symlinks on` |
| Forged `X-Accel-Redirect` from management routes | Nginx ignores and hides the header on `/v1/` (management) and `/healthz`; only the serve location may redirect |
| Guessing links | 256-bit tokens, uniform 404, per-IP rate limit on serving |
| Link replay / sharing | One-time claim bound to the client; TTL; resume window; revocation; `status` shows whether a link was claimed |
| Thumbnail link upgraded to the original | The rendition is stored in the link record; `original`/`size` in the URL are ignored for tokens |
| Permanent URL when expiry was wanted | A public file gets a temporary link whenever `ttl_secs` or `one_time` is in the request |
| Deleted data lingering | Soft delete hides it at once; the purge job removes bytes, thumbnails and metadata after `retention_days` (public caches may hold a copy up to one hour) |
| Redis/DB leaks | Token hashes only; API keys stored as SHA-256; unparsable Redis records are treated as absent |
| Redis outage or hang | Fail closed (503); 2 s timeouts; fast startup failure |
| Spoofed `X-Real-IP` | Trusted only from `trusted_proxies` |
| IPv6 address rotation | Rate-limit buckets per /64 |
| Key brute force | Rate limit before auth; constant-time comparison; failures logged |
| Stored XSS (HTML/SVG/XML uploads) | Magic-byte type detection; inline only for a safe list, everything else forced to `attachment`; `nosniff`; `CSP: sandbox`; `Referrer-Policy: no-referrer` |
| Malicious media (ffmpeg file disclosure, decoder bugs) | Pure-Rust image decoding; ffmpeg demuxer and protocol whitelists, allocation cap, timeout, killed on drop; systemd syscall filter and memory cap also cover the child |
| Decompression bombs | Header-only size check, `max_input_pixels`, decoder allocation limits |
| CPU/disk exhaustion through thumbnails | Named sizes only; one render per file and size; global concurrency semaphore; failed renders are not retried automatically |
| Memory exhaustion through request bodies | Streaming uploads; 16 KB limit on JSON endpoints; 1 KB multipart text fields; unknown parts rejected |
| Disk filling | `max_file_size`, `min_free_bytes` checked before writing, `max_pending_sessions`, expiry of stale partial uploads |
| Rate-limiter memory exhaustion | `max_tracked_ips` cap with pruning |
| Token leakage through logs and Referer | App logs route templates only; nginx log format redacts any token in `/v1/files/<token>`, `status/<token>`, `revoke/<token>` and encoded URLs; `no-referrer` |
| Metadata privacy | Thumbnails strip EXIF/GPS. Originals are served byte-for-byte as uploaded, by design. |
| Process compromise | systemd sandbox (`ProtectSystem=strict`, write access only to the vault, no capabilities, seccomp with EPERM, `MemoryMax`, `TasksMax`), `UMask=0027`, nginx group read-only |

## 12. API summary

Real sample requests and responses for every endpoint: [API.md](API.md).

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/v1/files` | key | upload: multipart, or resumable with `Tus-Resumable` (create) |
| OPTIONS | `/v1/files` | – | resumable upload capabilities |
| HEAD / PATCH / DELETE | `/v1/files/upload/{id}` | key | resumable: offset / append / abort |
| GET | `/v1/files/info/{id}` | key | file information |
| GET | `/v1/files/list?path=` | key | sub-folders and files of a folder |
| DELETE | `/v1/files/{id}` | key | soft delete |
| POST | `/v1/files/thumbnails/{id}` | key | regenerate thumbnails |
| POST | `/v1/files/link/{id}` | key | temporary URL, or the permanent URL of a public file |
| DELETE | `/v1/files/revoke/{token or url}` | key | revoke a temporary URL |
| GET | `/v1/files/status/{token or url}` | key | check a URL without using it |
| GET / HEAD | `/v1/files/{token or url or id}` | – | serve or download (public ids and temporary links only) |
| GET | `/healthz` | – | liveness, including the link store (nginx limits it to localhost) |

## 13. Deployment

* **Docker Compose** (`docker-compose.yml`): `valkey` (password, AOF persistence, never published), `app`
  (the Rust binary plus ffmpeg) and `nginx` (unprivileged, serves the vault read-only). The app and Nginx run as
  the same uid (10001) so Nginx can read the `0640` files; both containers have read-only root filesystems, no
  capabilities, memory and process limits. Nginx has a fixed address on the compose network, and the app trusts
  `X-Real-IP` only from that address (`CRATE_TRUSTED_PROXIES`). A TLS proxy in front is declared in
  `deploy/docker/realip.conf`.
* **Development without Nginx:** `docker-compose.direct.yml` (or `CRATE_DELIVERY=direct`). Same checks and
  links; the app sends the bytes itself.
* **Bare metal:** systemd unit and Nginx files under `deploy/`.
* Setup steps: [SETUP.md](SETUP.md). Application integration: [INTEGRATION.md](INTEGRATION.md).

## 14. Trade-offs

* **Single writer for metadata.** redb allows one process per file. Links in Redis are already shared, so running
  several instances only needs a shared metadata store (for example Postgres behind the same `Store` methods) and
  shared storage.
* **Rate limits are per instance.** With several instances, move the bucket into Redis, or rely on Nginx/the load balancer.
* **Fingerprint binding is best-effort.** IP + User-Agent stops casual forwarding of a claimed link. It does not
  stop an attacker on the same network who also copies the User-Agent. `strict` mode closes that gap at the cost of resume.
* **Failed thumbnails stay failed** until `POST /v1/files/thumbnails/{id}`. This avoids retry storms, but a
  transient failure (for example an ffmpeg timeout under load) needs that manual re-render.
* **Soft delete keeps data.** Until the purge runs, deleted files still use disk and still exist on it (and in
  backups). Set `purge.retention_days` to what your policy allows; there is deliberately no way to purge through the API.
* **No move/rename and no way to change a file's id or visibility.** Upload the new version, delete the old one.
* **Empty folders are not shown** (folders are derived from files).
* **Backups.** Snapshot `meta.redb` together with `public/` and `private/`, using a filesystem snapshot or a brief
  stop. Links in Redis are short-lived and do not need a backup.
