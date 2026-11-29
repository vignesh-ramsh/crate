#!/usr/bin/env bash
# End-to-end test: real crate-vault binary behind real nginx, using the
# shipped deploy/nginx/crate-vault.locations.conf. Needs nginx, ffmpeg and a
# Redis/Valkey at $REDIS_URL (default redis://127.0.0.1:6379/0).
#
#   cargo build && scripts/e2e-nginx.sh
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${BIN:-$REPO/target/debug/crate-vault}"
WORK="$(mktemp -d)"
ROOT="$WORK/vault"
APP_PORT=18088
NGX_PORT=18080
BASE="http://127.0.0.1:$NGX_PORT"
KEY="e2e-$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
AUTH="Authorization: Bearer $KEY"
pass=0

cleanup() {
    [[ -f "$WORK/nginx.pid" ]] && kill "$(cat "$WORK/nginx.pid")" 2>/dev/null || true
    [[ -n "${APP_PID:-}" ]] && kill "$APP_PID" 2>/dev/null || true
    rm -rf "$WORK"
}
trap cleanup EXIT

ok()   { pass=$((pass + 1)); echo "  ok  $*"; }
fail() { echo "  FAIL $*"; echo "--- app log"; tail -20 "$WORK/app.log"; echo "--- nginx error log"; tail -20 "$WORK/error.log" 2>/dev/null; exit 1; }
expect() { [[ "$2" == "$3" ]] && ok "$1" || fail "$1: expected '$3', got '$2'"; }

cat > "$WORK/config.toml" <<EOF
listen = "127.0.0.1:$APP_PORT"
storage_root = "$ROOT"
public_base_url = "$BASE"
api_key_hashes = ["$(printf %s "$KEY" | sha256sum | cut -d' ' -f1)"]
redis_url = "${REDIS_URL:-redis://127.0.0.1:6379/0}"
redis_prefix = "crate-e2e:$KEY:"
[link]
one_time = true
one_time_mode = "bound"
default_ttl_secs = 60
[upload]
min_free_bytes = 0
EOF

USER_LINE=""
[[ "$(id -u)" == "0" ]] && USER_LINE="user root;"
sed -e "s#/srv/crate-vault#$ROOT#g" "$REPO/deploy/nginx/crate-vault.locations.conf" > "$WORK/locations.conf"
cat > "$WORK/nginx.conf" <<EOF
$USER_LINE
worker_processes 1;
pid $WORK/nginx.pid;
error_log $WORK/error.log warn;
events { worker_connections 64; }
http {
    include /etc/nginx/mime.types;
    client_body_temp_path $WORK/tmp_body;
    proxy_temp_path $WORK/tmp_proxy;
    fastcgi_temp_path $WORK/tmp_fcgi;
    uwsgi_temp_path $WORK/tmp_uwsgi;
    scgi_temp_path $WORK/tmp_scgi;
    access_log $WORK/access.log;
    upstream crate_vault { server 127.0.0.1:$APP_PORT; keepalive 8; }
    map \$request_uri \$crate_log_uri {
        "~^/d/[^/?]+(?<crate_rest>.*)\$"  "/d/<redacted>\$crate_rest";
        default \$request_uri;
    }
    log_format crate '\$remote_addr "\$request_method \$crate_log_uri" \$status';
    limit_req_zone \$binary_remote_addr zone=crate_links:1m rate=100r/s;
    limit_req_zone \$binary_remote_addr zone=crate_api:1m rate=100r/s;
    server {
        listen 127.0.0.1:$NGX_PORT;
        access_log $WORK/access.log crate;
        include $WORK/locations.conf;
    }
}
EOF

RUST_LOG=info "$BIN" serve --config "$WORK/config.toml" > "$WORK/app.log" 2>&1 &
APP_PID=$!
nginx -t -q -c "$WORK/nginx.conf" -p "$WORK" 2>/dev/null || { nginx -t -c "$WORK/nginx.conf" -p "$WORK"; exit 1; }
nginx -c "$WORK/nginx.conf" -p "$WORK"
for _ in $(seq 50); do curl -sf "$BASE/healthz" >/dev/null && break; sleep 0.1; done
echo "crate-vault e2e (nginx $(nginx -v 2>&1 | cut -d/ -f2))"

# 1. multipart upload through nginx
head -c 3000000 /dev/urandom > "$WORK/payslip.pdf"
SHA=$(sha256sum "$WORK/payslip.pdf" | cut -d' ' -f1)
RES=$(curl -sf -H "$AUTH" -F path=payroll/payslips/2026 -F private=1 -F "file=@$WORK/payslip.pdf;type=application/pdf" "$BASE/v1/files")
ID=$(sed -E 's/.*"id":"([0-9a-f]{32})".*/\1/' <<<"$RES")
expect "multipart upload stores sha256" "$(grep -o "\"sha256\":\"$SHA\"" <<<"$RES" | wc -l)" 1
[[ -f "$ROOT/private/payroll/payslips/2026/${ID:0:2}/$ID" ]] && ok "stored at private/payroll/payslips/2026/${ID:0:2}/$ID" || fail "storage path"

# 2. one-time link, full download via X-Accel-Redirect
URL=$(curl -sf -H "$AUTH" -X POST "$BASE/v1/files/$ID/links" | sed -E 's/.*"url":"([^"]+)".*/\1/')
curl -sf -A client-a -D "$WORK/h1" -o "$WORK/dl1" "$URL"
expect "download content matches" "$(sha256sum "$WORK/dl1" | cut -d' ' -f1)" "$SHA"
expect "content-type preserved through X-Accel" "$(grep -i '^content-type:' "$WORK/h1" | tr -d '\r' | cut -d' ' -f2-)" "application/pdf"
expect "content-disposition preserved" "$(grep -ci '^content-disposition: attachment; filename="payslip.pdf"' "$WORK/h1")" 1
expect "accept-ranges advertised" "$(grep -ci '^accept-ranges: bytes' "$WORK/h1")" 1
expect "x-accel-redirect not leaked to client" "$(grep -ci '^x-accel-redirect' "$WORK/h1" || true)" 0
expect "single nosniff header" "$(grep -ci '^x-content-type-options' "$WORK/h1")" 1
expect "sandbox CSP header" "$(grep -ci "^content-security-policy: default-src 'none'; sandbox" "$WORK/h1")" 1
expect "cache-control private, no-store" "$(grep -i '^cache-control:' "$WORK/h1" | tr -d '\r' | cut -d' ' -f2-)" "private, no-store"

# 3. resume / range by the claiming client
expect "range request -> 206" "$(curl -s -A client-a -r 1000-1999 -o "$WORK/part" -w '%{http_code}' "$URL")" 206
expect "range bytes correct" "$(sha256sum < "$WORK/part")" "$(tail -c +1001 "$WORK/payslip.pdf" | head -c 1000 | sha256sum)"
head -c 1234567 "$WORK/payslip.pdf" > "$WORK/resumed"
curl -sf -A client-a -C - -o "$WORK/resumed" "$URL"
expect "curl -C - resume completes file" "$(sha256sum "$WORK/resumed" | cut -d' ' -f1)" "$SHA"

# 4. one-time: any other client is refused
expect "other client -> 404" "$(curl -s -A client-b -o /dev/null -w '%{http_code}' "$URL")" 404

# 5. internal locations are not directly reachable
expect "direct /_vault access -> 404" "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/_vault/private/payroll/payslips/2026/${ID:0:2}/$ID")" 404
expect "API without key -> 401" "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/v1/files?path=payroll")" 401
expect "token redacted in access log" "$(grep -c '/d/<redacted>' "$WORK/access.log")" "$(grep -c '"GET /d/' "$WORK/access.log")"

# 6. public file permanent URL
echo "hello public" > "$WORK/logo.txt"
RES=$(curl -sf -H "$AUTH" -F path=assets -F private=0 -F "file=@$WORK/logo.txt" "$BASE/v1/files")
PURL=$(sed -E 's/.*"public_url":"([^"]+)".*/\1/' <<<"$RES")
expect "public URL serves file" "$(curl -sf "$PURL")" "hello public"
expect "public URL reusable" "$(curl -sf "$PURL")" "hello public"

# 7. tus resumable upload through nginx in 3 chunks
head -c 2500000 /dev/urandom > "$WORK/big.bin"
BSHA=$(sha256sum "$WORK/big.bin" | cut -d' ' -f1)
b64() { printf %s "$1" | base64 -w0; }
MD="path $(b64 payroll/exports),private $(b64 1),filename $(b64 big.bin),sha256 $(b64 "$BSHA")"
LOC=$(curl -sf -D - -o /dev/null -H "$AUTH" -H "Tus-Resumable: 1.0.0" -H "Upload-Length: 2500000" -H "Upload-Metadata: $MD" -X POST "$BASE/v1/uploads" | grep -i '^location:' | tr -d '\r' | cut -d' ' -f2)
split -b 1000000 -d "$WORK/big.bin" "$WORK/chunk."
OFF=0
for c in "$WORK"/chunk.*; do
    HDRS=$(curl -sf -D - -o /dev/null -H "$AUTH" -H "Tus-Resumable: 1.0.0" -H "Upload-Offset: $OFF" \
        -H "Content-Type: application/offset+octet-stream" -X PATCH --data-binary "@$c" "$LOC")
    OFF=$(grep -i '^upload-offset:' <<<"$HDRS" | tr -d '\r' | cut -d' ' -f2)
done
FID=$(grep -i '^crate-file-id:' <<<"$HDRS" | tr -d '\r' | cut -d' ' -f2)
expect "tus final offset" "$OFF" 2500000
TURL=$(curl -sf -H "$AUTH" -X POST "$BASE/v1/files/$FID/links" | sed -E 's/.*"url":"([^"]+)".*/\1/')
expect "tus upload downloads intact" "$(curl -sf "$TURL" | sha256sum | cut -d' ' -f1)" "$BSHA"

# 8. reusable link when asked
RURL=$(curl -sf -H "$AUTH" -d '{"one_time":false}' "$BASE/v1/files/$ID/links" | sed -E 's/.*"url":"([^"]+)".*/\1/')
expect "reusable link, client A" "$(curl -s -A a -o /dev/null -w '%{http_code}' "$RURL")" 200
expect "reusable link, client B" "$(curl -s -A b -o /dev/null -w '%{http_code}' "$RURL")" 200

# 9. image: thumbnail by default, original on request
ffmpeg -loglevel error -f lavfi -i testsrc=size=1600x1200 -frames:v 1 -y "$WORK/photo.png"
RES=$(curl -sf -H "$AUTH" -F path=photos -F private=1 -F "file=@$WORK/photo.png" "$BASE/v1/files")
PID=$(sed -E 's/.*"id":"([0-9a-f]{32})".*/\1/' <<<"$RES")
TURL=$(curl -sf -H "$AUTH" -X POST "$BASE/v1/files/$PID/links" | sed -E 's/.*"url":"([^"]+)".*/\1/')
curl -sf -D "$WORK/th" -o "$WORK/thumb.jpg" "$TURL"
expect "default link serves image/jpeg thumbnail" "$(grep -i '^content-type:' "$WORK/th" | tr -d '\r' | cut -d' ' -f2-)" "image/jpeg"
expect "thumbnail is 480x360" "$(ffprobe -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 "$WORK/thumb.jpg")" "480,360"
OURL=$(curl -sf -H "$AUTH" -d '{"variant":"original"}' "$BASE/v1/files/$PID/links" | sed -E 's/.*"url":"([^"]+)".*/\1/')
expect "explicit original is byte-identical" "$(curl -sf "$OURL" | sha256sum)" "$(sha256sum < "$WORK/photo.png")"

# 10. video thumbnail via ffmpeg
ffmpeg -loglevel error -f lavfi -i testsrc=duration=2:size=640x360:rate=10 -pix_fmt yuv420p -y "$WORK/clip.mp4"
RES=$(curl -sf -H "$AUTH" -F path=videos -F private=0 -F "file=@$WORK/clip.mp4" "$BASE/v1/files")
PURL=$(sed -E 's/.*"public_url":"([^"]+)".*/\1/' <<<"$RES")
curl -sf -o "$WORK/vthumb.jpg" "$PURL?size=sm"
expect "public video URL serves 160x90 thumbnail" "$(ffprobe -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 "$WORK/vthumb.jpg")" "160,90"
expect "public ?original=1 serves the video" "$(curl -sf "${PURL}?original=1" | sha256sum)" "$(sha256sum < "$WORK/clip.mp4")"

echo "all $pass checks passed"
