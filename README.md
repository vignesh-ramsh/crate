# crate-vault

A lightweight, secure file storage and serving server written in Rust and
served through Nginx.

* **Storage:** `~/crate-vault/{public,private}/<path ≤ 3 levels>/<id prefix>/<uuid>`.
  Directories are created automatically, and each file is named by its
  UUIDv4 (no hyphens).
* **Metadata:** embedded (redb), with fast lookup by id and folder listing.
* **Temporary links** live in **Redis/Valkey** with a native TTL. One-time
  usage is configurable: single-use (strict, or bound to the first client so
  it can resume) or reusable until expiry, set server-wide or per link.
* **Thumbnails** for images and videos are served by default. The original
  must be requested explicitly.
* **IP allowlists** (separate for upload and download, open by default) and
  **per-IP rate limits**.
* **Nginx serves the bytes** (`X-Accel-Redirect`): sendfile, Range, resume,
  streaming.
* **Uploads:** multipart (streamed) and **resumable chunked uploads** (tus 1.0).

See **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** for the design, data
flows and the security review.

## Requirements

* Redis ≥ 6.2 or Valkey
* `ffmpeg`, for video thumbnails (optional: `thumbnail.video = false`)
* Nginx, for production delivery

## Quick start (development, no nginx)

```bash
cargo build --release
./target/release/crate-vault gen-key
#   api key (give to clients): Zk3...   ← keep this
#   sha256 (put in config)   : 9a1...

export CRATE_API_KEY_HASHES=9a1... CRATE_REDIS_URL=redis://127.0.0.1:6379/0
printf 'delivery = "direct"\npublic_base_url = "http://127.0.0.1:8088"\n' > dev.toml
./target/release/crate-vault serve --config dev.toml
```

```bash
KEY=Zk3...; API=http://127.0.0.1:8088
# upload (private=1 is the default)
curl -H "Authorization: Bearer $KEY" -F path=hr/photos/2026 -F private=1 -F file=@team.jpg $API/v1/files
# {"id":"f74d…","kind":"image","content_type":"image/jpeg","thumbnail":"pending",…}

# temporary link: thumbnail (default for images/videos), one-time
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":600}' $API/v1/files/f74d…/links
# {"url":"…/d/q8W…/team.jpg","variant":"thumbnail","size":"md","one_time":true,…}

# the original must be asked for explicitly; this one is reusable for 10 minutes
curl -H "Authorization: Bearer $KEY" -d '{"variant":"original","one_time":false}' $API/v1/files/f74d…/links

curl -O -C - "http://127.0.0.1:8088/d/q8W…/team.jpg"   # resumable
```

Resumable upload with any tus client:

```js
new tus.Upload(file, {
  endpoint: "https://files.example.com/v1/uploads",
  headers: { Authorization: `Bearer ${KEY}` },
  chunkSize: 8 * 1024 * 1024,
  metadata: { path: "payroll/payslips/2026", private: "1", filename: file.name, filetype: file.type },
}).start();   // the last PATCH response carries Crate-File-Id
```

## Production

1. Create a `crate` user and the vault root, for example `/srv/crate-vault`.
   Add the nginx user to group `crate`.
2. Copy `config.example.toml` to `/etc/crate-vault/config.toml` (mode 0640).
   Set `storage_root`, `public_base_url`, `api_key_hashes`, `redis_url`,
   allowlists and limits.
3. Install `deploy/systemd/crate-vault.service` (sandboxed unit).
4. Install `deploy/nginx/crate-vault.conf` into `conf.d/` and
   `deploy/nginx/crate-vault.locations.conf` into `snippets/`. Replace
   `/srv/crate-vault` and the server name.

## Tests

```bash
cargo test               # unit + HTTP tests (needs Redis/Valkey; video test needs ffmpeg)
scripts/e2e-nginx.sh     # real binary behind real nginx + Redis + ffmpeg
```
