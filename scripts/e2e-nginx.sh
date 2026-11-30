#!/usr/bin/env bash
# End-to-end test: the real crate-vault binary behind real nginx, using the shipped
# deploy/nginx/crate-vault.locations.conf and the same log redaction as the shipped configs.
# Needs nginx, ffmpeg, curl and a Redis/Valkey at $REDIS_URL (default redis://127.0.0.1:6379/0).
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
field() { sed -E "s/.*\"$1\":\"([^\"]*)\".*/\1/"; }          # string field of a one-line JSON object
code()  { curl -s -o /dev/null -w '%{http_code}' "$@"; }
enc()   { printf %s "$1" | sed 's#/#%2F#g; s# #%20#g'; }     # enough for the ids used here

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
[purge]
retention_days = 30
EOF

USER_LINE=""
[[ "$(id -u)" == "0" ]] && USER_LINE="user root;"
sed -e "s#/srv/crate-vault#$ROOT#g" "$REPO/deploy/nginx/crate-vault.locations.conf" > "$WORK/locations.conf"
# the log redaction map is taken from the shipped http-level config, so the test checks what ships
REDACT="$(sed -n '/^map \$request_uri \$crate_log_uri/,/^}/p' "$REPO/deploy/nginx/crate-vault.conf")"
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
    upstream crate_vault { server 127.0.0.1:$APP_PORT; keepalive 8; }
$REDACT
    log_format crate '\$remote_addr "\$request_method \$crate_log_uri" \$status';
    limit_req_zone \$binary_remote_addr zone=crate_links:1m rate=1000r/s;
    limit_req_zone \$binary_remote_addr zone=crate_api:1m rate=1000r/s;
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

# ---- 1. upload with the caller's own id, then a one-time link, served by nginx -------------------
head -c 3000000 /dev/urandom > "$WORK/payslip.pdf"
SHA=$(sha256sum "$WORK/payslip.pdf" | cut -d' ' -f1)
RES=$(curl -sf -H "$AUTH" -F path=payroll/payslips/2026 -F private=1 -F id=/files/private/vp.pdf -F "file=@$WORK/payslip.pdf;type=application/pdf" "$BASE/v1/files")
ID=$(field file_id <<<"$RES")
expect "upload returns file_id and the caller's id" "$(field foreign_id <<<"$RES")" "/files/private/vp.pdf"
expect "upload stores the sha256" "$(field sha256 <<<"$RES")" "$SHA"
[[ -f "$ROOT/private/payroll/payslips/2026/${ID:0:2}/$ID" ]] && ok "stored at private/payroll/payslips/2026/${ID:0:2}/$ID" || fail "storage path"
expect "same id again -> 409" "$(code -H "$AUTH" -F path=x -F id=/files/private/vp.pdf -F file=@"$WORK/payslip.pdf" "$BASE/v1/files")" 409
expect "info by the caller's id (encoded)" "$(curl -sf -H "$AUTH" "$BASE/v1/files/info/$(enc /files/private/vp.pdf)" | field file_id)" "$ID"
expect "info by the caller's id (raw slashes)" "$(curl -sf -H "$AUTH" "$BASE/v1/files/info//files/private/vp.pdf" | field file_id)" "$ID"
expect "info without a key -> 401" "$(code "$BASE/v1/files/info/$ID")" 401

LINK=$(curl -sf -H "$AUTH" -d '{}' "$BASE/v1/files/link/$(enc /files/private/vp.pdf)")
URL=$(field url <<<"$LINK")
TOKEN=$(sed -E 's#.*/v1/files/([A-Za-z0-9_-]{43})/.*#\1#' <<<"$URL")
curl -sf -A client-a -D "$WORK/h1" -o "$WORK/dl1" "$URL"
expect "download content matches" "$(sha256sum "$WORK/dl1" | cut -d' ' -f1)" "$SHA"
expect "content-type preserved through X-Accel" "$(grep -i '^content-type:' "$WORK/h1" | tr -d '\r' | cut -d' ' -f2-)" "application/pdf"
expect "content-disposition preserved (PDF shows inline)" "$(grep -ci '^content-disposition: inline; filename="payslip.pdf"' "$WORK/h1")" 1
expect "accept-ranges advertised" "$(grep -ci '^accept-ranges: bytes' "$WORK/h1")" 1
expect "x-accel-redirect not leaked to client" "$(grep -ci '^x-accel-redirect' "$WORK/h1" || true)" 0
expect "single nosniff header" "$(grep -ci '^x-content-type-options' "$WORK/h1")" 1
expect "sandbox CSP header" "$(grep -ci "^content-security-policy: default-src 'none'; sandbox" "$WORK/h1")" 1
expect "cache-control private, no-store" "$(grep -i '^cache-control:' "$WORK/h1" | tr -d '\r' | cut -d' ' -f2-)" "private, no-store"
expect "dwn=1 forces a download" "$(curl -s -A client-a -D - -o /dev/null "$URL?dwn=1" | grep -ci '^content-disposition: attachment')" 1

# ---- 2. resume, one-time, and who can reach what ------------------------------------------------
expect "range request -> 206" "$(curl -s -A client-a -r 1000-1999 -o "$WORK/part" -w '%{http_code}' "$URL")" 206
expect "range bytes correct" "$(sha256sum < "$WORK/part")" "$(tail -c +1001 "$WORK/payslip.pdf" | head -c 1000 | sha256sum)"
head -c 1234567 "$WORK/payslip.pdf" > "$WORK/resumed"
curl -sf -A client-a -C - -o "$WORK/resumed" "$URL"
expect "curl -C - resume completes the file" "$(sha256sum "$WORK/resumed" | cut -d' ' -f1)" "$SHA"
expect "other client -> 404" "$(code -A client-b "$URL")" 404
expect "private file by its id alone -> 404" "$(code "$BASE/v1/files/$ID")" 404
expect "private file by its id, even with the key -> 404" "$(code -H "$AUTH" "$BASE/v1/files/$ID")" 404
expect "private file by the caller's id -> 404" "$(code "$BASE/v1/files/$(enc /files/private/vp.pdf)")" 404
expect "direct /_vault access -> 404" "$(code "$BASE/_vault/private/payroll/payslips/2026/${ID:0:2}/$ID")" 404
expect "old /d/ route is gone" "$(code "$BASE/d/$TOKEN")" 404
expect "API without a key -> 401" "$(code "$BASE/v1/files/list?path=payroll")" 401
expect "status without a key -> 401" "$(code "$BASE/v1/files/status/$TOKEN")" 401
expect "status with the key" "$(curl -sf -H "$AUTH" "$BASE/v1/files/status/$TOKEN" | grep -o '"claimed":true')" '"claimed":true'
expect "status by the link URL (encoded)" "$(code -H "$AUTH" "$BASE/v1/files/status/$(printf %s "$URL" | sed 's#:#%3A#; s#/#%2F#g')")" 200

# ---- 3. tokens never reach the access log ---------------------------------------------------------
curl -s -o /dev/null -H "$AUTH" -X DELETE "$BASE/v1/files/revoke/$TOKEN"
expect "revoked link -> 404" "$(code -A client-a "$URL")" 404
expect "raw token absent from the access log" "$(grep -c "$TOKEN" "$WORK/access.log" || true)" 0
expect "serve, status and revoke paths are redacted" "$(grep -cE '/v1/files/(status/|revoke/)?<redacted>' "$WORK/access.log")" "$(grep -cE '"(GET|DELETE) /v1/files/(status/|revoke/)?<redacted>' "$WORK/access.log")"
[[ "$(grep -c '<redacted>' "$WORK/access.log")" -ge 6 ]] && ok "at least 6 redacted lines" || fail "redaction not applied"

# ---- 4. public files: permanent URL, by file id or the caller's id --------------------------------
echo "hello public" > "$WORK/logo.txt"
RES=$(curl -sf -H "$AUTH" -F path=assets -F private=0 -F id=brand/logo.txt -F "file=@$WORK/logo.txt" "$BASE/v1/files")
PID=$(field file_id <<<"$RES")
PURL=$(field public_url <<<"$RES")
expect "public URL uses the file id" "$PURL" "$BASE/v1/files/$PID/logo.txt"
expect "public URL serves the file" "$(curl -sf "$PURL")" "hello public"
expect "public file by the caller's id (raw slash)" "$(curl -sf "$BASE/v1/files/brand/logo.txt")" "hello public"
expect "public file by the caller's id (encoded)" "$(curl -sf "$BASE/v1/files/$(enc brand/logo.txt)")" "hello public"
expect "link without ttl/one_time = the permanent URL" "$(curl -sf -H "$AUTH" -d '{}' "$BASE/v1/files/link/$PID" | grep -o '"permanent":true')" '"permanent":true'
expect "link with a ttl = a temporary one" "$(curl -sf -H "$AUTH" -d '{"ttl_secs":60}' "$BASE/v1/files/link/$PID" | grep -o '"permanent":false')" '"permanent":false'

# ---- 5. resumable upload (default for backends), resumed by the caller's own id ---------------------
head -c 2500000 /dev/urandom > "$WORK/big.bin"
BSHA=$(sha256sum "$WORK/big.bin" | cut -d' ' -f1)
b64() { printf %s "$1" | base64 -w0; }
MD="path $(b64 payroll/exports),private $(b64 1),id $(b64 /private/files/big.bin),filename $(b64 big.bin),sha256 $(b64 "$BSHA")"
CREATED=$(curl -sf -D "$WORK/th" -H "$AUTH" -H "Tus-Resumable: 1.0.0" -H "Upload-Length: 2500000" -H "Upload-Metadata: $MD" -X POST "$BASE/v1/files")
LOC=$(grep -i '^location:' "$WORK/th" | tr -d '\r' | cut -d' ' -f2)
expect "tus create: status uploading" "$(field status <<<"$CREATED")" uploading
expect "tus create: same id again -> 409" "$(code -H "$AUTH" -H "Tus-Resumable: 1.0.0" -H "Upload-Length: 5" -H "Upload-Metadata: $MD" -X POST "$BASE/v1/files")" 409
split -b 1000000 -d "$WORK/big.bin" "$WORK/chunk."
OFF=0; N=0
for c in "$WORK"/chunk.*; do
    N=$((N + 1))
    # after the first chunk, find the upload again knowing only the caller's id
    UP="$LOC"; [[ $N -gt 1 ]] && UP="$BASE/v1/files/upload/$(enc /private/files/big.bin)"
    [[ $N -gt 1 ]] && OFF=$(curl -sf -I -H "$AUTH" -H "Tus-Resumable: 1.0.0" "$UP" | grep -i '^upload-offset:' | tr -d '\r' | cut -d' ' -f2)
    HDRS=$(curl -sf -D - -o /dev/null -H "$AUTH" -H "Tus-Resumable: 1.0.0" -H "Upload-Offset: $OFF" \
        -H "Content-Type: application/offset+octet-stream" -X PATCH --data-binary "@$c" "$UP")
    OFF=$(grep -i '^upload-offset:' <<<"$HDRS" | tr -d '\r' | cut -d' ' -f2)
done
FID=$(grep -i '^crate-file-id:' <<<"$HDRS" | tr -d '\r' | cut -d' ' -f2)
expect "tus final offset" "$OFF" 2500000
expect "tus: file id from Location equals the final Crate-File-Id" "$(sed 's#.*/##' <<<"$LOC")" "$FID"
TURL=$(curl -sf -H "$AUTH" -d '{"one_time":false}' "$BASE/v1/files/link/$FID" | field url)
expect "tus upload downloads intact" "$(curl -sf "$TURL" | sha256sum | cut -d' ' -f1)" "$BSHA"

# ---- 6. reusable links, thumbnails, originals -------------------------------------------------------
RURL=$(curl -sf -H "$AUTH" -d '{"one_time":false}' "$BASE/v1/files/link/$ID" | field url)
expect "reusable link, client A" "$(code -A a "$RURL")" 200
expect "reusable link, client B" "$(code -A b "$RURL")" 200

ffmpeg -loglevel error -f lavfi -i testsrc=size=1600x1200 -frames:v 1 -y "$WORK/photo.png"
RES=$(curl -sf -H "$AUTH" -F path=photos -F private=1 -F "file=@$WORK/photo.png" "$BASE/v1/files")
IID=$(field file_id <<<"$RES")
TURL=$(curl -sf -H "$AUTH" -d '{}' "$BASE/v1/files/link/$IID" | field url)
curl -sf -D "$WORK/th" -o "$WORK/thumb.jpg" "$TURL"
expect "default link serves an image/jpeg thumbnail" "$(grep -i '^content-type:' "$WORK/th" | tr -d '\r' | cut -d' ' -f2-)" "image/jpeg"
expect "thumbnail is 480x360" "$(ffprobe -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 "$WORK/thumb.jpg")" "480,360"
# same client as before (a one-time link belongs to the client that opened it)
curl -s -D "$WORK/th2" -o /dev/null "$TURL?original=true&size=lg"
expect "original=true on a thumbnail link is ignored (still the JPEG thumbnail)" "$(grep -i '^content-type:' "$WORK/th2" | tr -d '\r' | cut -d' ' -f2-)" "image/jpeg"
OURL=$(curl -sf -H "$AUTH" -d '{"original":true}' "$BASE/v1/files/link/$IID" | field url)
expect "explicit original is byte-identical" "$(curl -sf "$OURL" | sha256sum)" "$(sha256sum < "$WORK/photo.png")"

ffmpeg -loglevel error -f lavfi -i testsrc=duration=2:size=640x360:rate=10 -pix_fmt yuv420p -y "$WORK/clip.mp4"
RES=$(curl -sf -H "$AUTH" -F path=videos -F private=0 -F "file=@$WORK/clip.mp4" "$BASE/v1/files")
VURL=$(field public_url <<<"$RES")
curl -sf -o "$WORK/vthumb.jpg" "$VURL?size=sm"
expect "public video URL serves a 160x90 thumbnail" "$(ffprobe -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 "$WORK/vthumb.jpg")" "160,90"
expect "public ?original=true serves the video" "$(curl -sf "$VURL?original=true" | sha256sum)" "$(sha256sum < "$WORK/clip.mp4")"

# ---- 7. browsing ----------------------------------------------------------------------------------------
LIST=$(curl -sf -H "$AUTH" "$BASE/v1/files/list?path=/payroll")
expect "list shows the sub-folders" "$(grep -o '"name":"[a-z]*","path":"payroll/[a-z]*"' <<<"$LIST" | tr '\n' ' ')" '"name":"exports","path":"payroll/exports" "name":"payslips","path":"payroll/payslips" '
expect "list of the top level" "$(curl -sf -H "$AUTH" "$BASE/v1/files/list" | grep -o '"folders":\[[^]]*\]' | grep -o '"name":"[a-z]*"' | tr '\n' ' ')" '"name":"assets" "name":"payroll" "name":"photos" "name":"videos" '

# ---- 8. soft delete goes through the same nginx location as serving --------------------------------------
expect "DELETE without a key -> 401" "$(code -X DELETE "$BASE/v1/files/$PID")" 401
expect "DELETE with the key -> 204" "$(code -X DELETE -H "$AUTH" "$BASE/v1/files/$(enc brand/logo.txt)")" 204
expect "deleted public file -> 404" "$(code "$PURL")" 404
expect "deleted file: info -> 404" "$(code -H "$AUTH" "$BASE/v1/files/info/$PID")" 404
[[ -f "$ROOT/public/assets/${PID:0:2}/$PID" ]] && ok "bytes are kept until the purge job runs" || fail "soft delete removed the bytes"
expect "its caller id is free again" "$(code -H "$AUTH" -F path=assets -F private=0 -F id=brand/logo.txt -F "file=@$WORK/logo.txt" "$BASE/v1/files")" 201
expect "serve route rejects POST" "$(code -X POST -H "$AUTH" "$BASE/v1/files/$PID")" 403

echo "all $pass checks passed"
