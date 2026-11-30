# crate-vault: Setup Guide (from scratch)

This guide takes you from an empty server to a working, secured installation.
Pick **one** path:

| Path | Best for | Time |
|---|---|---|
| **A. Docker Compose** (recommended) | Production and development. One command starts the app, Nginx and Valkey. | ~15 min |
| **B. Bare metal** (systemd + Nginx) | Servers where Docker is not allowed. | ~45 min |
| **C. Development mode** (no Nginx) | Trying it on a laptop. The app serves the files itself. | ~5 min |

How the pieces fit together:

```
 your app server ──(API key)──► crate-vault  ◄── Nginx ◄── browsers / users
                                    │               │
                                    ▼               ▼
                       Valkey (temporary links)   files on disk
```

* **crate-vault** (Rust): uploads, metadata, thumbnails, link creation, access checks.
* **Nginx**: sends the actual file bytes (Range, resume, streaming).
* **Valkey** (or Redis): holds the temporary download links, which expire by themselves.
* **Your application** talks to crate-vault with an API key and hands users short-lived links.
  See [INTEGRATION.md](INTEGRATION.md).

---

## 1. Requirements

### 1.1 Hardware sizing

These figures come from measurements on a 4-vCPU test machine (release build).
They are sizing guidance, not benchmarks of throughput.

| Measured | Result |
|---|---|
| App idle memory | ~9 MB |
| Peak memory while making a thumbnail of a 24-megapixel image | ~108 MB (about **4.5 bytes per pixel**) |
| Worst case per render job | ~450 MB at the default 100-megapixel input cap |
| ffmpeg (video thumbnails) | capped at 512 MB per job by `-max_alloc` |
| Docker image | 761 MB with ffmpeg, **132 MB** without |

| | Minimum | Recommended |
|---|---|---|
| **CPU** | 1 vCPU | 2+ vCPU (thumbnails are CPU-bound) |
| **RAM** | 1 GB. Set `thumbnail.max_input_pixels = 40000000`, `thumbnail.concurrency = 1`, or build without ffmpeg. | 4 GB with the defaults (2 parallel renders) |
| **Disk** | OS + 2 GB for images and logs, plus your files, plus a 1 GB free margin | SSD or NVMe, sized for your data × 1.1 |
| **Network** | 1 Mbit/s | Whatever your download volume needs; Nginx streams large files efficiently |

* Only the thumbnail sizes you actually use are stored (by default just `md`, generated right after upload), each a small fraction of its original. I have not measured the overall overhead for your kind of images; check `du` on a sample.
* Uploads are refused when free space would drop below `upload.min_free_bytes` (default 1 GiB), so a full disk does not corrupt anything.
* The 1 GB minimum is an estimate derived from the measurements above. I have not tested on a 1 GB machine.

### 1.2 Software

| | Docker path | Bare-metal path |
|---|---|---|
| OS | Any Linux with Docker (x86_64 tested) | Ubuntu 24.04 LTS (tested) |
| Container | Docker Engine + Compose v2 (tested: Docker 29.9, Compose 5.7) | n/a |
| Nginx | 1.27 (inside the container) | 1.24 or newer |
| Link store | Valkey 8 (inside a container) | Valkey 7.2+ or Redis (tested with Valkey) |
| ffmpeg | 6.1 (inside the image) | 6.1 (optional: only for video thumbnails) |
| Rust | not needed | stable toolchain (tested: 1.97) |

### 1.3 Network and DNS

* A DNS name for the files, e.g. `files.example.com`, pointing at the server. A **dedicated subdomain** is
  strongly recommended (see the security checklist in section 6).
* Inbound ports **80** and **443** only. Nothing else needs to be reachable from outside.
* Outbound: Docker Hub / apt mirrors / crates.io during installation.

---

## 2. Path A: Docker Compose

### Step 1. Install Docker

On Ubuntu or Debian:

```bash
curl -fsSL https://get.docker.com | sudo sh
sudo usermod -aG docker $USER      # log out and back in afterwards
docker compose version             # must print v2.x or newer
```

### Step 2. Get the code

```bash
git clone <your-repo-url> crate-vault
cd crate-vault
```

### Step 3. Create your secrets

```bash
scripts/init-env.sh https://files.example.com
```

This writes `.env` (mode 0600) with a fresh Valkey password and the SHA-256 of a new API key, and
**prints the API key once**. Copy it into your application's secret store now. Only its hash is stored
on the server, so it cannot be recovered; to get a new one, see "Rotate the API key" below.

For a local trial, run it without an argument; the public URL then defaults to `http://127.0.0.1:8080`.

### Step 4. Review the settings (optional)

Non-secret settings live in `deploy/docker/config.toml`. The defaults are safe. Common edits:

```toml
[link]
one_time = true                 # false = links are reusable until they expire
default_ttl_secs = 300          # how long an unused link stays valid

[ip_allowlist]
upload   = ["203.0.113.10/32"]  # only your app server may call /v1/*
download = []                   # empty = anyone with a link may download

[thumbnail]
default_size = "md"
```

Section 5 lists every setting.

### Step 5. Start

```bash
docker compose up -d --build
docker compose ps               # all three services should become "healthy"
```

The first build compiles the Rust code and takes a few minutes. Later starts take seconds.

Want a smaller image without video thumbnails? Run `docker compose build --build-arg WITH_FFMPEG=false`
(or put `WITH_FFMPEG=false` in `.env`) and set `video = false` under `[thumbnail]`.

### Step 6. Verify

```bash
scripts/smoke-test.sh http://127.0.0.1:8080 <your-api-key>
```

You should see `all checks passed`. The test uploads a small image under an id of its own, checks that the
default link serves a thumbnail and that the original must be asked for, that a private file is never served by
its id, Range, one-time behaviour, `status`, revoke, and soft delete, and cleans up after itself.

At this point the service listens only on `127.0.0.1:8080`. Next, put HTTPS in front of it.

### Step 7. HTTPS and public access

The compose stack deliberately publishes only on `127.0.0.1`. Terminate TLS on the host.

**Option 1: host Nginx (shipped config).**

```bash
sudo apt install -y nginx certbot
sudo systemctl stop nginx
sudo certbot certonly --standalone -d files.example.com       # port 80 must be free
sudo cp deploy/nginx/host-tls-proxy.conf /etc/nginx/conf.d/crate-vault.conf
sudo sed -i 's/files.example.com/YOUR.DOMAIN/g' /etc/nginx/conf.d/crate-vault.conf
sudo nginx -t && sudo systemctl start nginx
```

**Option 2: Caddy** (automatic certificates; I have not tested this one):

```
files.example.com {
    reverse_proxy 127.0.0.1:8080
}
```

Caddy sets `X-Forwarded-For` itself, so the real-IP step below applies unchanged.

**Tell crate-vault the real client address.** Behind a TLS proxy, Nginx in the container sees the proxy as
the client, so allowlists and per-IP rate limits would apply to the proxy instead of your users. Fix it by
editing `deploy/docker/realip.conf` so it contains:

```nginx
set_real_ip_from  172.30.0.1;      # the compose network gateway = where the host proxy connects from
real_ip_header    X-Forwarded-For;
real_ip_recursive on;
```

Then apply it and update the public URL:

```bash
docker compose restart nginx
# .env: CRATE_PUBLIC_BASE_URL=https://files.example.com
docker compose up -d
```

This is safe because the stack publishes only on `127.0.0.1`: only processes on the host itself can
reach it, and they all arrive from `172.30.0.1`. If you set `CRATE_BIND=0.0.0.0`, do not trust that address.

Check it works from outside:

```bash
scripts/smoke-test.sh https://files.example.com <your-api-key>
```

### Step 8. Open the firewall

```bash
sudo ufw allow 80,443/tcp && sudo ufw allow OpenSSH && sudo ufw enable
```

Docker publishes ports through its own firewall rules, which bypass `ufw`. The stack avoids that problem
by binding to `127.0.0.1`; keep it that way.

### Everyday operations (Docker)

| Task | Command |
|---|---|
| Logs | `docker compose logs -f app` (also `nginx`, `valkey`) |
| Status | `docker compose ps` |
| Apply config changes | edit `deploy/docker/config.toml` or `.env`, then `docker compose up -d` |
| Update to a new version | `git pull && docker compose up -d --build` |
| Stop / start | `docker compose stop` / `docker compose start` |
| Development without Nginx | `docker compose -f docker-compose.yml -f docker-compose.direct.yml up -d --build` (app on `127.0.0.1:8088`) |

**Back up** (briefly stops the app so the metadata database is consistent):

```bash
docker compose stop app
docker run --rm -v crate-vault_vault:/data:ro -v "$PWD":/backup ubuntu:24.04 \
    tar czf /backup/crate-vault-$(date +%F).tgz -C /data .
docker compose start app
```

**Restore** into an empty volume (file ownership is preserved):

```bash
docker compose down
docker volume rm crate-vault_vault && docker volume create crate-vault_vault
docker run --rm -v crate-vault_vault:/data -v "$PWD":/backup ubuntu:24.04 \
    tar xzf /backup/crate-vault-YYYY-MM-DD.tgz -C /data
docker compose up -d
```

Links live in Valkey and are short-lived, so they do not need a backup. For very large vaults, use a
filesystem snapshot (LVM, ZFS, btrfs) instead of `tar`.

**Rotate the API key** (no downtime; you can have several keys at once, one per integration):

```bash
KEY=$(openssl rand -base64 32 | tr '+/' '-_' | tr -d '=\n')
HASH=$(printf %s "$KEY" | openssl dgst -sha256 -r | cut -d' ' -f1)
echo "new key: $KEY"
# 1. append ",$HASH" to CRATE_API_KEY_HASHES in .env, then:
docker compose up -d app
# 2. switch your clients to the new key
# 3. remove the old hash from .env, then:
docker compose up -d app
```

**Where is my data?** In the Docker volume `crate-vault_vault`
(`docker volume inspect crate-vault_vault`). To use a host folder instead, replace `vault:/srv/crate-vault`
in `docker-compose.yml` with `/srv/crate-data:/srv/crate-vault` and run `sudo chown -R 10001:10001 /srv/crate-data`.

---

## 3. Path B: Bare metal (Ubuntu 24.04)

> The Nginx configuration and the application are tested end to end (`scripts/e2e-nginx.sh`).
> The systemd unit has not been run under systemd in my test environment, so check the service on first install.

### Step 1. Install packages

```bash
sudo apt update
sudo apt install -y nginx valkey-server ffmpeg build-essential pkg-config git curl certbot
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"
```

Skip `ffmpeg` if you do not need video thumbnails (then set `video = false` in the config).

### Step 2. Build and install

```bash
git clone <your-repo-url> crate-vault && cd crate-vault
cargo build --release
sudo install -m 0755 target/release/crate-vault /usr/local/bin/crate-vault
```

### Step 3. Create the user and the storage folder

```bash
sudo useradd --system --home-dir /srv/crate-vault --shell /usr/sbin/nologin crate
sudo install -d -o crate -g crate -m 0750 /srv/crate-vault
sudo usermod -aG crate www-data          # lets Nginx READ the vault (it can never write)
```

### Step 4. Protect Valkey with a password

Valkey listens on localhost only by default. Add a password anyway:

```bash
PASS=$(openssl rand -hex 24)
echo "requirepass $PASS" | sudo tee -a /etc/valkey/valkey.conf >/dev/null
sudo systemctl restart valkey-server
echo "redis_url = redis://:$PASS@127.0.0.1:6379/0"     # keep this line for the config below
```

### Step 5. Configure

```bash
sudo install -d -m 0750 -o root -g crate /etc/crate-vault
crate-vault gen-key        # prints "api key" (for your app) and "sha256" (for the config)
sudo cp config.example.toml /etc/crate-vault/config.toml
sudo chmod 0640 /etc/crate-vault/config.toml && sudo chgrp crate /etc/crate-vault/config.toml
sudoedit /etc/crate-vault/config.toml
```

Set at least:

```toml
storage_root    = "/srv/crate-vault"
public_base_url = "https://files.example.com"
api_key_hashes  = ["<the sha256 from gen-key>"]
redis_url       = "redis://:<PASS>@127.0.0.1:6379/0"
```

The file contains the Valkey password, which is why it is `0640 root:crate`.

### Step 6. Run it as a service

```bash
sudo cp deploy/systemd/crate-vault.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now crate-vault
sudo systemctl status crate-vault        # active (running)
journalctl -u crate-vault -f             # logs
```

The unit file restricts the process to writing inside the vault only, caps memory at 2 GB, and drops all
capabilities. If your `storage_root` is not `/srv/crate-vault`, change `ReadWritePaths` in the unit.

### Step 7. Nginx with HTTPS

```bash
sudo systemctl stop nginx
sudo certbot certonly --standalone -d files.example.com
sudo cp deploy/nginx/crate-vault.conf /etc/nginx/conf.d/
sudo mkdir -p /etc/nginx/snippets
sudo cp deploy/nginx/crate-vault.locations.conf /etc/nginx/snippets/crate-vault.locations.conf
sudo sed -i 's#files.example.com#YOUR.DOMAIN#g' /etc/nginx/conf.d/crate-vault.conf
# Only if your storage_root is not /srv/crate-vault: the Nginx alias must equal it.
# sudo sed -i 's#/srv/crate-vault#/your/vault/path#g' /etc/nginx/snippets/crate-vault.locations.conf
sudo nginx -t && sudo systemctl start nginx
```

(Starting Nginx after the `usermod` in step 3 means its workers pick up the new group.)

### Step 8. Verify

```bash
scripts/smoke-test.sh https://files.example.com <your-api-key>
```

On bare metal Nginx talks to the app on `127.0.0.1`, which is already in the default `trusted_proxies`,
so client IPs, allowlists and rate limits work without extra setup.

---

## 4. Path C: Development mode (no Nginx)

```bash
docker compose -f docker-compose.yml -f docker-compose.direct.yml up -d --build   # needs Docker
# or without Docker, with your own Valkey/Redis running locally:
cargo build --release
export CRATE_API_KEY_HASHES=$(./target/release/crate-vault hash-key mykey)
export CRATE_DELIVERY=direct CRATE_PUBLIC_BASE_URL=http://127.0.0.1:8088
./target/release/crate-vault serve
scripts/smoke-test.sh http://127.0.0.1:8088 mykey
```

The app sends the file bytes itself. All access rules, links and thumbnails behave exactly as in production;
only the final step differs. It is fine for development, tests and small installs, but Nginx is better for
large files and heavy traffic.

---

## 5. Configuration reference ("I want to...")

Every setting is in `config.example.toml` (bare metal) or `deploy/docker/config.toml` (Docker). Environment
variables (`CRATE_*`) override the file.

| I want to... | Setting |
|---|---|
| Make links single-use or reusable | `link.one_time = true / false` |
| Let my app choose per link | `link.allow_override = true`, then send `{"one_time": false}` |
| Allow resuming a one-time download | `link.one_time_mode = "bound"` (default); `"strict"` = one request only |
| Keep deleted files for a while, then remove them for good | `purge.retention_days = 30` (default), `purge.enabled`. Deleting a file is a soft delete; this background job removes the bytes later. `0` = at the next run. |
| Change how long links last | `link.default_ttl_secs`, `link.max_ttl_secs` |
| Allow only my app server to upload | `ip_allowlist.upload = ["203.0.113.10/32"]` |
| Allow downloads only from the office | `ip_allowlist.download = ["198.51.100.0/24"]` |
| Slow down abusive clients | `rate_limit.upload` / `rate_limit.download` (`per_second`, `burst`) |
| Change thumbnail sizes | `thumbnail.sizes = { sm = 160, md = 480, lg = 1024 }`, `thumbnail.default_size` |
| Turn thumbnails off | `thumbnail.enabled = false` (all files then download as originals) |
| Skip video thumbnails | `thumbnail.video = false` |
| Allow bigger uploads | `upload.max_file_size` **and** `client_max_body_size` in Nginx (both) |
| Keep more free disk | `upload.min_free_bytes` |
| Use another Valkey/Redis | `redis_url` / `CRATE_REDIS_URL` |

Allowlists and limits are empty/open by default. An empty allowlist means "everyone".

Defaults at a glance: links last 5 minutes, are single-use and bound to the first client for resume; images
and videos are served as 480 px thumbnails unless the original is requested explicitly; deleted files are kept
30 days and then purged; upload rate 10 req/s (burst 30), download 20 req/s (burst 60); 10 GiB maximum file size.

The two classes of endpoint: `ip_allowlist.upload` and `rate_limit.upload` apply to everything that needs the API
key (`/v1/files/...` except serving); `ip_allowlist.download` and `rate_limit.download` apply to serving
(`GET /v1/files/{token or public id}`).

---

## 6. Security checklist before going live

* [ ] The API key is stored in your application's secret store, never in a browser, mobile app or git repository.
* [ ] `ip_allowlist.upload` lists only your application servers.
* [ ] One API key per integration, so you can revoke each independently.
* [ ] HTTPS only; the service is not reachable on plain HTTP except for the redirect.
* [ ] Files are served from a **dedicated domain** (`files.example.com`), not from the same domain as your
      application. Uploaded content then cannot read your application's cookies, even if a browser ignores
      the sandbox headers, as long as your session cookies are not scoped to the parent domain.
* [ ] The real-client-IP setting matches your proxy layout (section 2, step 7), so limits apply per user.
* [ ] Valkey is not exposed to the network and has a password (the Docker stack does both).
* [ ] `.env` and `/etc/crate-vault/config.toml` are not world-readable and not in git.
* [ ] Backups are scheduled and a restore has been tried.
* [ ] Disk usage is monitored; the server refuses uploads below `min_free_bytes`, but your users will notice.
* [ ] Updates: `git pull && docker compose up -d --build` regularly; also pull new base images.

---

## 7. Troubleshooting

| Symptom | Likely cause and fix |
|---|---|
| `docker compose up` says a required variable is missing | Run `scripts/init-env.sh` first. |
| `app` is unhealthy; log says it cannot connect to Redis/Valkey | The Valkey password differs between `.env` and the running container. Run `docker compose up -d` so both are recreated with the same value. |
| **401** from the API | Wrong or missing key. The header must be `Authorization: Bearer <key>`. |
| **403** | An allowlist blocks the client. The app logs `blocked by ip allowlist ip=...`: that address is what it sees. If it is your proxy's address, fix the real-IP setting (section 2, step 7). |
| **429** with `Retry-After` | Per-IP rate limit. Slow down, or raise `rate_limit.*`. If everyone is limited at once, all clients share one address: real-IP setting again. |
| **413** from Nginx | `client_max_body_size` is smaller than the upload. |
| **413** from the app | File exceeds `upload.max_file_size`. |
| **507** | Free disk would drop below `upload.min_free_bytes`. Free space or lower the setting. |
| **503** "link store unavailable" | Valkey/Redis is down or unreachable. Links fail closed by design; they recover on their own when it is back. |
| A link returns **404** | Expired, already used (one-time), opened by a different client (different IP or browser), revoked, or the file was deleted. The server gives the same answer for all of these on purpose; `GET /v1/files/status/<token>` (with the API key) tells you whether the link still exists and whether it was claimed. |
| `GET /v1/files/<id>` returns **404** for a file that exists | It is **private**: private files are only served through temporary links (`POST /v1/files/link/<id>`). Also check that the id is percent-encoded (`%2F` for each `/`). |
| **409** on upload | The `id` already exists (an active file or a running upload). After `DELETE`, the caller's id is free at once; a UUID file id stays reserved until the purge job runs. To continue an interrupted resumable upload, `HEAD /v1/files/upload/<your id>` and `PATCH` from its offset (the shipped clients do this). |
| **400** "must not start with the reserved word" | An id may not start with `info`, `list`, `link`, `revoke`, `status`, `thumbnails` or `upload`: those paths are other endpoints. |
| **409** when asking for a thumbnail | The image or video is corrupt or unsupported. Ask for the original (`"original": true`). After a fix, `POST /v1/files/thumbnails/<id>` renders again. |
| Disk usage does not drop after deleting files | Deleting is a **soft delete**: the bytes stay until the purge job removes them after `purge.retention_days` (default 30). Lower it, or set `0`, if you need space back sooner. |
| Downloads answer **200 with an empty body** | The request went through an Nginx location that ignores `X-Accel-Redirect`. Serving must go through the shipped regex location for `/v1/files/<id>` (`deploy/nginx/crate-vault.locations.conf`); check that it is included and that no other location catches `/v1/files/`. |
| Upload works, downloads return 404 from Nginx | Nginx cannot read the vault. Docker: both containers must use uid 10001 (the shipped files do). Bare metal: `www-data` must be in group `crate`, and the Nginx `alias` path must equal `storage_root`. |
| No video thumbnails | The image was built with `WITH_FFMPEG=false`, or ffmpeg is not installed on the host. |
| Large uploads fail partway | A timeout in a proxy in front of Nginx. Use resumable (tus) uploads, and raise `proxy_read_timeout` / `client_body_timeout` in front. |

---

## 8. Uninstall

```bash
docker compose down -v        # removes containers AND the data volumes. This deletes all files!
```

Back up first if there is anything to keep. For bare metal, stop and disable the service, then remove
`/srv/crate-vault`, `/etc/crate-vault`, the Nginx files and the `crate` user.
