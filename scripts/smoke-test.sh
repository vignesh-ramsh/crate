#!/usr/bin/env bash
# Smoke test for a running crate-vault (Docker stack, systemd install, or direct mode).
#   scripts/smoke-test.sh http://127.0.0.1:8080 <api-key>
# Uploads a small PNG, checks thumbnail-by-default, explicit original, Range, one-time links
# and auth, then deletes the file. Needs only bash, curl and base64.
set -uo pipefail
BASE="${1:?usage: smoke-test.sh <base-url> <api-key>}"; BASE="${BASE%/}"
KEY="${2:?usage: smoke-test.sh <base-url> <api-key>}"
AUTH="Authorization: Bearer $KEY"
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
fails=0
ok()   { echo "  ok    $*"; }
bad()  { echo "  FAIL  $*"; fails=$((fails + 1)); }
check() { [[ "$2" == "$3" ]] && ok "$1" || bad "$1 (expected '$3', got '$2')"; }
json() { sed -E "s/.*\"$1\":\"([^\"]+)\".*/\\1/"; }
ctype() { grep -i '^content-type:' "$1" | tr -d '\r' | cut -d' ' -f2- | cut -d';' -f1; }

base64 -d > "$W/pic.png" <<'B64'
iVBORw0KGgoAAAANSUhEUgAAAGAAAABACAIAAABqVuVZAAAAmklEQVR42u3QQY1FIRRAsScHESMCOci5IkYEsr6GsyVNqqDf902yoh2daKIbfYIECRIkSJAgQYIECRIkSJAgQa8F/U2yoh2daKIbCRIkSJAgQYIECRIkSJAgQYIEPRd0JlnRjk400Y0ECRIkSJAgQYIECRIkSJAgQYKeC/qfZEU7OtFENxIkSJAgQYIECRIkSJAgQYIECXos6AcQC9HhLT3HxQAAAABJRU5ErkJggg==
B64

echo "crate-vault smoke test against $BASE"
check "API rejects a wrong key" "$(curl -s -o /dev/null -w '%{http_code}' -H 'Authorization: Bearer wrong' "$BASE/v1/files?path=smoke")" 401

RES=$(curl -s -H "$AUTH" -F path=smoke/test -F private=1 -F "file=@$W/pic.png;filename=pic.png" "$BASE/v1/files")
ID=$(json id <<<"$RES")
if [[ ${#ID} -ne 32 ]]; then bad "upload failed: $RES"; echo "$fails check(s) failed"; exit 1; fi
ok "uploaded private file $ID"
check "image detected" "$(json kind <<<"$RES")" image

link() { curl -s -H "$AUTH" -d "$1" "$BASE/v1/files/$ID/links" | json url; }

URL=$(link '{"one_time":true}')
curl -s -D "$W/h" -o "$W/thumb" -A client-a "$URL"
check "default link serves a JPEG thumbnail" "$(ctype "$W/h")" image/jpeg
check "other client cannot reuse a one-time link" "$(curl -s -o /dev/null -w '%{http_code}' -A client-b "$URL")" 404

URL=$(link '{"variant":"original","one_time":false}')
curl -s -D "$W/h" -o "$W/orig" "$URL"
check "explicit original is image/png" "$(ctype "$W/h")" image/png
check "original is byte-identical" "$(cmp -s "$W/pic.png" "$W/orig" && echo same || echo different)" same
check "Range request returns 206" "$(curl -s -o /dev/null -w '%{http_code}' -r 0-9 "$URL")" 206

check "bad link token is a plain 404" "$(curl -s -o /dev/null -w '%{http_code}' "$BASE/d/not-a-token")" 404
check "delete file" "$(curl -s -o /dev/null -w '%{http_code}' -X DELETE -H "$AUTH" "$BASE/v1/files/$ID")" 204
check "links die with the file" "$(curl -s -o /dev/null -w '%{http_code}' "$URL")" 404

if (( fails )); then echo "$fails check(s) FAILED"; exit 1; fi
echo "all checks passed"
