# crate-vault

A lightweight, secure file storage and serving server written in Rust and
served through Nginx.

* Stores files under `~/crate-vault/{public,private}/<path ≤ 3 levels>/<aa>/<bb>/<uuid>`.
  Missing directories are created automatically, and each file is sharded by
  its UUIDv4 (no hyphens).
* Keeps embedded metadata (redb) for fast lookup by id and folder listing.
* Issues **temporary, one-time download URLs** with a configurable TTL.
* Nginx serves the bytes (`X-Accel-Redirect`): sendfile, **Range / resume /
  streaming**, ETag.
* Supports **multipart uploads** (streamed, constant memory) and **resumable
  chunked uploads** (tus 1.0, works with Uppy and tus-js-client).
* Ships as one 4 MB binary using about 8 MB RAM. No external
  database.

See **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)** for the design,
data flows and security model.

## Quick start (development, no nginx)

```bash
cargo build --release
./target/release/crate-vault gen-key
#   api key (give to clients): Zk3...   ← keep this
#   sha256 (put in config)   : 9a1...

export CRATE_API_KEY_HASHES=9a1...
cat > dev.toml <<'EOF'
delivery = "direct"                       # app streams files itself
public_base_url = "http://127.0.0.1:8088"
EOF
./target/release/crate-vault serve --config dev.toml
```

```bash
KEY=Zk3...
# upload (private=1 is the default)
curl -H "Authorization: Bearer $KEY" \
     -F path=payroll/payslips/2026 -F private=1 -F file=@payslip.pdf \
     http://127.0.0.1:8088/v1/files
# {"id":"f74d3a8c...","visibility":"private","path":"payroll/payslips/2026",
#  "name":"payslip.pdf","content_type":"application/pdf","size":48213,"sha256":"…"}

# temporary one-time URL (TTL in seconds)
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":600}' \
     http://127.0.0.1:8088/v1/files/f74d3a8c.../links
# {"url":"http://127.0.0.1:8088/d/q8W...Zk/payslip.pdf","expires_at":…,"mode":"bound"}

curl -O -C - "http://127.0.0.1:8088/d/q8W...Zk/payslip.pdf"   # resumable
```

Resumable upload with any tus client, for example:

```js
new tus.Upload(file, {
  endpoint: "https://files.example.com/v1/uploads",
  headers: { Authorization: `Bearer ${KEY}` },
  chunkSize: 8 * 1024 * 1024,
  metadata: { path: "payroll/payslips/2026", private: "1", filename: file.name, filetype: file.type },
  onSuccess() { /* the last PATCH response carries Crate-File-Id */ },
}).start();
```

## Production

1. Create a `crate` user and the vault root, for example `/srv/crate-vault`.
   Add the nginx user to group `crate`.
2. Copy `config.example.toml` to `/etc/crate-vault/config.toml` and set
   `storage_root`, `public_base_url` and `api_key_hashes`.
3. Install `deploy/systemd/crate-vault.service` (sandboxed unit).
4. Install `deploy/nginx/crate-vault.conf` into `conf.d/` and
   `deploy/nginx/crate-vault.locations.conf` into `snippets/`. Replace
   `/srv/crate-vault` and the server name.

## Tests

```bash
cargo test                 # unit + HTTP integration tests
scripts/e2e-nginx.sh       # real binary behind real nginx (needs nginx installed)
```
