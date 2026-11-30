# crate-vault: Architecture

A file storage and serving server. A small Rust service owns **writes,
metadata, thumbnails and authorisation**. Nginx owns **reads**. Redis/Valkey
holds the **temporary links**.

```
                     ┌─────────────────────────────── host ───────────────────────────────┐
                     │                                                                    │
 client ──HTTPS──► Nginx :443                                                             │
                     │  /v1/*  ─ proxy, streamed ───────►  crate-vault  127.0.0.1:8088    │
                     │  /d/*   ─ proxy, no body ────────►   ┌───────────────────────────┐ │
                     │  /p/*   ─ proxy, no body ────────►   │ guard: allowlist → rate   │ │
                     │                                      │ auth (API routes)         │ │
                     │  ◄── 200, empty, X-Accel-Redirect ── │ handlers                  │ │
                     │                                      └──┬─────────┬─────────┬────┘ │
                     │  /_vault/{public,private}/ (internal)   │         │         │      │
                     │      │ sendfile · Range · ETag      redb meta  Redis/Valkey ffmpeg │
                     │      ▼                              (files,   (links+TTL) (video  │
                     │  ~/crate-vault/ public/ private/     uploads)            thumbs)  │
                     └────────────────────────────────────────────────────────────────────┘
```

## 1. Responsibilities

| Concern | Who | Why |
|---|---|---|
| TLS, slow clients, coarse rate limit | Nginx | It is already very good at this. |
| Byte serving: sendfile, `Range`, `If-Range`, ETag, HEAD | Nginx | Zero-copy; resume and media seeking work correctly out of the box. |
| IP allowlists, per-IP rate limits | App (`net.rs`) | Configurable per class (upload / download), applied before auth. |
| Uploads, ids, paths, metadata | App + redb | Needs logic and durable state. |
| Temporary links | App + **Redis/Valkey** | Native TTL expiry; atomic claim with Lua; shared across instances. |
| Thumbnails | App (`media.rs`) + ffmpeg for video | Bounded, sandboxed rendering. |

## 2. On-disk layout

```
~/crate-vault/                                   0750  (storage_root, configurable)
├── public/
│   └── site/9c/9c1e5a...                        original
│   └── site/9c/9c1e5a....md.jpg                 thumbnail (size "md")
├── private/
│   └── payroll/payslips/2026/                   ← logical path (≤ 3 segments, auto-created)
│       └── f7/                                  ← first two hex chars of the id
│           ├── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d          original (no extension)
│           ├── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d.sm.jpg   thumbnails, rendered on demand
│           └── f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d.md.jpg
└── .crate/                                      0700  (never mapped in nginx)
    ├── meta.redb                                metadata DB
    ├── tmp/                                     uploads / thumbnails in flight
    └── uploads/                                 tus uploads in flight
```

* **Logical path.** At most 3 segments, each matching the allow-list
  `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. This rules out `..`, hidden names,
  absolute paths, `\`, NUL, `%2e%2e` and Unicode look-alikes. Missing
  directories are created.
* **One prefix directory.** Under the user's path there is exactly one extra
  level, named after the id's first two hex characters. That gives up to 256
  buckets per folder, which keeps directories small without deep nesting.
* **The name is the id.** The stored name is a server-generated UUIDv4 in hex.
  Nothing the client sends reaches the filesystem.
* **Atomic writes.** Bytes go to `.crate/tmp` and are fsynced, then renamed
  into place, and the parent directory is fsynced. Thumbnails are written the
  same way. Nginx can never serve a partial file.

## 3. Metadata (redb) and links (Redis/Valkey)

**redb** (embedded, ACID, single file) holds durable state:

| table | key | value |
|---|---|---|
| `files` | id | `{id, visibility, path, name, content_type, size, sha256, created_at, kind, thumbnail}` |
| `path_index` | `private/payroll/payslips/2026/<id>` | – (prefix scans for listing) |
| `uploads` | upload id | tus session |

**Redis/Valkey** holds the temporary links, which expire on their own:

```
<prefix>link:<sha256(token)>   HASH  data=<{file_id, variant, size, disposition, one_time, expires_at}>
                                     once=0|1   fp=<fingerprint, set on claim>
                               TTL   link TTL  →  resume window after a bound claim
```

* Only the token's hash is stored. A Redis dump or `MONITOR` session contains
  no usable URLs.
* Expiry uses Redis's native TTL, so there is no garbage collection.
* Redemption is one **Lua script**, which makes check-and-claim atomic even
  with several app instances on one Redis.
* **Fail closed:** if Redis is unreachable, downloads and link creation return
  `503` with `Retry-After`. Connection and response timeouts are 2 s, so a hung
  Redis cannot stall requests. Startup fails after 10 s instead of hanging.

## 4. Uploads

### 4.1 Multipart `POST /v1/files`

Fields: `path`, `private` (`0`/`1`, default **1**), `file`.

* The file is streamed to disk while SHA-256 and the size limit are checked.
  Memory use is constant.
* Unknown or duplicate parts are rejected.
* Free disk space is checked against `Content-Length + min_free_bytes` before
  any byte is written. The upload is refused with `507` if there is not enough
  room.
* The **type is detected from magic bytes**. Images (JPEG/PNG/GIF/WebP/BMP/TIFF)
  and videos (MP4/MOV/3GP, WebM/MKV, AVI, FLV, MPEG-PS/TS) get their real MIME
  type, whatever the client claimed.

### 4.2 Resumable tus 1.0 `/v1/uploads`

This is the tus core protocol plus creation, termination and expiration, so
Uppy, tus-js-client and similar clients work unchanged. It adds a per-upload
lock (`423`), offset checks (`409`), truncate-to-committed-offset crash
recovery, an optional end-to-end `sha256`, and a cap on unfinished sessions
(`max_pending_sessions` → `503`). The detection above runs at finalise.

## 5. Thumbnails

**Images and videos are served as thumbnails by default. The original must be
requested explicitly.**

| | default | original |
|---|---|---|
| Link | `POST /v1/files/{id}/links` → thumbnail of `default_size` | `{"variant":"original"}` |
| Pick a size | `{"size":"sm"}` | – |
| Public file | `GET /p/{id}` → thumbnail | `GET /p/{id}?original=1` |
| Non-media (PDF, ...) | original | original |

* **The variant is locked into the link.** A thumbnail link can never be
  turned into an original download by editing the URL.
* **Named sizes only** (`sm/md/lg` by default, configurable). Requests for
  other sizes get `400`, so nobody can fill the disk or burn CPU with
  arbitrary sizes.
* **When thumbnails are made.** The default size is rendered right after
  upload (`eager`). Other sizes are rendered on first request. A link for a
  thumbnail is rendered *before* the link is issued, so a one-time link is
  never burnt on a failed render.
* **Status** is tracked in metadata: `none | pending | ready | failed`. If a
  render fails (corrupt or unsupported media), link creation returns `409`
  saying to use the original. `POST /v1/files/{id}/thumbnails` clears the
  thumbnails and renders again.
* **Images** are decoded in-process by the pure-Rust `image` crate, so no C
  decoders are involved. A header-only pass rejects images over
  `max_input_pixels` before decoding. The decoder also has allocation limits.
  EXIF orientation is applied, and transparency is flattened onto white.
* **Videos** use `ffmpeg` as a child process, with these restrictions:
  * `-format_whitelist` allows only real video demuxers. Without it, the
    `concat` demuxer could read *neighbouring files by relative path*, which
    could leak other private videos. This was verified with ffmpeg 6.1.
  * `-protocol_whitelist file` and the `file:` prefix on input and output
    block network access and odd URL schemes.
  * `-max_alloc` caps each memory allocation.
  * A hard timeout applies, with `kill_on_drop`.
  * One frame is taken about 1 s in, falling back to the first frame for short
    clips.
* Thumbnails are re-encoded JPEGs, so **EXIF/GPS metadata is never served**
  from a thumbnail.
* **Load limits:** one render per (file, size) at a time, and
  `concurrency` renders in total (semaphore).
* Deleting a file deletes its thumbnails too, including sizes since removed
  from the config.

## 6. Temporary links

`POST /v1/files/{id}/links`
`{"ttl_secs":300, "one_time":true, "variant":"thumbnail"|"original", "size":"md", "disposition":"inline"|"attachment"}`

* The token is 256 bits from the OS CSPRNG. The TTL is configurable and
  capped.
* `DELETE /v1/links/{token}` revokes a link early.

### Configurable one-time usage

| setting | effect |
|---|---|
| `link.one_time = true/false` | server default: single-use or reusable until expiry |
| `link.allow_override` | whether callers may choose per link with `"one_time"` |
| `link.one_time_mode = bound` | the first GET *claims* the link for that client (SHA-256 of IP + User-Agent). Only that client may re-request it, for Range/resume, during `resume_window_secs`. |
| `link.one_time_mode = strict` | the first GET deletes the link (no resume after a broken download) |

HEAD never consumes a link, so link previews and scanners cannot burn it. Every
failure is the same `404`: unknown, malformed, expired, used, claimed by
another client, or file deleted.

### Redemption

```
GET /d/<token>      nginx adds X-Real-IP
  app: guard (allowlist, rate limit) → Lua redeem in Redis → redb lookup
       → (thumbnail? ensure rendered)
  ◄── 200, empty body, X-Accel-Redirect: /_vault/private/.../f7/<id>[.md.jpg]
      Content-Type / Content-Disposition / Cache-Control: private, no-store
  nginx: internal redirect → sendfile with Range / ETag / If-Range
```

## 7. Access control

### Client IP

`X-Real-IP` is believed **only when the TCP peer is in `trusted_proxies`**
(Nginx on loopback by default). Anyone else who sends the header is
identified by the peer address, so the header cannot be used to dodge
allowlists or limits. `::ffff:a.b.c.d` is normalised to IPv4. Behind a CDN or
load balancer, configure Nginx's `real_ip` module so that `$remote_addr` is
the real client.

### IP allowlists (default: open to all)

| list | applies to |
|---|---|
| `ip_allowlist.upload` | the whole management API `/v1/*`: uploads, links, metadata, delete |
| `ip_allowlist.download` | delivery: `/d/*` links and `/p/*` public files |

These are CIDR lists, and an empty list allows everyone. Blocked requests get
`403` and are logged.

### Rate limits

Each class (upload and download) has its own token bucket per client:
`per_second` sustained plus `burst`. Over the limit the response is `429` with
`Retry-After`.

* IPv6 clients are bucketed **per /64**, so rotating addresses inside one
  allocation does not reset the limit.
* The limit runs **before authentication**, so wrong API-key attempts consume
  budget and are logged.
* Memory is capped (`max_tracked_ips`); idle buckets are pruned by GC.
* Limits are per instance. Nginx `limit_req` stays in front as a coarse first
  line of defence.

## 8. Security review: threats and mitigations

| Threat / loophole | Mitigation |
|---|---|
| Path traversal, odd names | Allow-listed segments, depth ≤ 3; stored name is a server UUID; thumbnail size names validated at startup and per request |
| Direct disk access | Files only via `internal` nginx locations; only `public/` and `private/` are mapped, never `.crate/`; `disable_symlinks on` |
| Forged `X-Accel-Redirect` from API routes | Nginx ignores and hides the header on `/v1/*` and `/healthz`; only `/d/` and `/p/` may redirect |
| Guessing links | 256-bit tokens, uniform 404, per-IP rate limit on `/d/` |
| Link replay / sharing | Configurable one-time claim bound to the client; TTL; resume window; revocation |
| Thumbnail link upgraded to the original | Variant stored server-side in the link record, never read from the URL |
| Redis/DB leaks | Token hashes only; API keys stored as SHA-256; Redis records that fail to parse are treated as absent |
| Redis outage or hang | Fail closed (503); 2 s timeouts; fast startup failure |
| Spoofed `X-Real-IP` | Trusted only from `trusted_proxies` |
| IPv6 address rotation | Rate-limit buckets per /64 |
| Key brute force | Rate limit before auth; constant-time comparison; failures logged |
| Stored XSS (HTML/SVG/XML uploads) | Magic-byte type detection; inline only for a safe list (raster images, video, audio, PDF, plain text), everything else forced to `attachment`; `nosniff`; `CSP: sandbox`; `Referrer-Policy: no-referrer` |
| Malicious media (ffmpeg file disclosure, decoder bugs) | Pure-Rust image decoding; ffmpeg demuxer and protocol whitelists, allocation cap, timeout, killed on drop; systemd syscall filter and memory cap also cover the child |
| Decompression bombs | Header-only size check, `max_input_pixels`, decoder allocation limits |
| CPU/disk exhaustion through thumbnails | Named sizes only; one render per file and size; global concurrency semaphore; failed renders are not retried automatically |
| Memory exhaustion through request bodies | Streaming uploads; 16 KB body limit on JSON endpoints; 1 KB multipart text fields; unknown parts rejected |
| Disk filling | `max_file_size`, `min_free_bytes` checked before writing, `max_pending_sessions`, GC of stale partial uploads |
| Rate-limiter memory exhaustion | `max_tracked_ips` cap with pruning |
| Token leakage through logs and Referer | App logs route templates only; nginx log format redacts `/d/<token>`; `no-referrer` |
| Metadata privacy | Thumbnails strip EXIF/GPS. Originals are served byte-for-byte as uploaded, by design. |
| Process compromise | systemd sandbox (`ProtectSystem=strict`, write access only to the vault, no capabilities, seccomp with EPERM, `MemoryMax`, `TasksMax`), `UMask=0027`, nginx group read-only |

## 9. API summary

Real sample requests and responses for every endpoint: [API.md](API.md).

| Method | Path | Auth | Purpose |
|---|---|---|---|
| POST | `/v1/files` | key | multipart upload (`path`, `private`, `file`) |
| GET | `/v1/files?path=&private=&recursive=&limit=` | key | list a folder |
| GET | `/v1/files/{id}` | key | metadata, including `kind` and `thumbnail` status |
| DELETE | `/v1/files/{id}` | key | delete the file and its thumbnails; links stop working |
| POST | `/v1/files/{id}/links` | key | issue a temporary link |
| POST | `/v1/files/{id}/thumbnails` | key | re-render thumbnails |
| DELETE | `/v1/links/{token}` | key | revoke a link |
| OPTIONS / POST | `/v1/uploads` | – / key | tus: discovery / create |
| HEAD / PATCH / DELETE | `/v1/uploads/{id}` | key | tus: offset / append / abort |
| GET/HEAD | `/d/{token}[/{name}]` | token | download (thumbnail or original, as fixed in the link) |
| GET/HEAD | `/p/{id}[/{name}][?size=][&original=1]` | – | public file |
| GET | `/healthz` | – | liveness, including Redis (nginx limits it to localhost) |

Classes: every `/v1/*` route uses the **upload** allowlist and rate limit;
`/d/*` and `/p/*` use the **download** ones.

## 10. Deployment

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

## 11. Trade-offs

* **Single writer for metadata.** redb allows one process per file. Links in
  Redis are already shared, so running several instances only needs a shared
  metadata store (for example Postgres behind the same `Store` methods) and
  shared storage.
* **Rate limits are per instance.** With several instances, move the bucket
  into Redis (a Lua token bucket), or rely on Nginx/the load balancer.
* **Fingerprint binding is best-effort.** IP + User-Agent stops casual
  forwarding of a claimed link. It does not stop an attacker on the same
  network who also copies the User-Agent. `strict` mode closes that gap at the
  cost of resume.
* **Failed thumbnails stay failed** until `POST /v1/files/{id}/thumbnails`.
  This avoids retry storms, but a transient failure (for example an ffmpeg
  timeout under load) needs that manual re-render.
* **Backups.** Snapshot `meta.redb` together with `public/` and `private/`, using
  a filesystem snapshot or a brief stop. Links in Redis are short-lived and do
  not need a backup.
