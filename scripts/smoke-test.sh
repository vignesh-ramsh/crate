#!/usr/bin/env bash
# Smoke test for a running crate-vault (Docker stack, systemd install, or direct mode).
#   scripts/smoke-test.sh http://127.0.0.1:8080 <api-key>
# Uploads a small PNG with your own id, checks thumbnail-by-default, the explicit original, Range,
# one-time links, status, "private files are not served by id", and soft delete, then cleans up.
# Needs only bash, curl and base64.
set -uo pipefail
BASE="${1:?usage: smoke-test.sh <base-url> <api-key>}"; BASE="${BASE%/}"
KEY="${2:?usage: smoke-test.sh <base-url> <api-key>}"
AUTH="Authorization: Bearer $KEY"
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
fails=0
ok()   { echo "  ok    $*"; }
bad()  { echo "  FAIL  $*"; fails=$((fails + 1)); }
check() { [[ "$2" == "$3" ]] && ok "$1" || bad "$1 (expected '$3', got '$2')"; }
json()  { sed -E "s/.*\"$1\":\"([^\"]*)\".*/\1/"; }
ctype() { grep -i '^content-type:' "$1" | tr -d '\r' | cut -d' ' -f2- | cut -d';' -f1; }
code()  { curl -s -o /dev/null -w '%{http_code}' "$@"; }

base64 -d > "$W/pic.png" <<'B64'
iVBORw0KGgoAAAANSUhEUgAAAGAAAABACAIAAABqVuVZAAAAmklEQVR42u3QQY1FIRRAsScHESMCOci5IkYEsr6GsyVNqqDf902yoh2daKIbfYIECRIkSJAgQYIECRIkSJAgQa8F/U2yoh2daKIbCRIkSJAgQYIECRIkSJAgQYIEPRd0JlnRjk400Y0ECRIkSJAgQYIECRIkSJAgQYKeC/qfZEU7OtFENxIkSJAgQYIECRIkSJAgQYIECXos6AcQC9HhLT3HxQAAAABJRU5ErkJggg==
B64

MYID="/smoke/$(date +%s)-$RANDOM/pic.png"            # an id of your own, with slashes, like a Frappe file_url
ENC=$(printf %s "$MYID" | sed 's#/#%2F#g')

echo "crate-vault smoke test against $BASE"
check "API rejects a wrong key" "$(code -H 'Authorization: Bearer wrong' "$BASE/v1/files/list?path=smoke")" 401

RES=$(curl -s -H "$AUTH" -F path=smoke/test -F private=1 -F "id=$MYID" -F "file=@$W/pic.png;filename=pic.png" "$BASE/v1/files")
ID=$(json file_id <<<"$RES")
if [[ ${#ID} -ne 32 ]]; then bad "upload failed: $RES"; echo "$fails check(s) failed"; exit 1; fi
ok "uploaded private file $ID"
check "image detected" "$(json kind <<<"$RES")" image
check "your id is returned as foreign_id" "$(json foreign_id <<<"$RES")" "$MYID"
check "same id again is refused" "$(code -H "$AUTH" -F path=smoke/test -F "id=$MYID" -F "file=@$W/pic.png" "$BASE/v1/files")" 409
check "info by your id" "$(curl -s -H "$AUTH" "$BASE/v1/files/info/$ENC" | json file_id)" "$ID"
check "a private file is never served by id alone" "$(code "$BASE/v1/files/$ID")" 404
check "...not even with the key" "$(code -H "$AUTH" "$BASE/v1/files/$ID")" 404
check "browsing shows the folder" "$(curl -s -H "$AUTH" "$BASE/v1/files/list?path=/smoke" | grep -c '"name":"test"')" 1

link() { curl -s -H "$AUTH" -d "$1" "$BASE/v1/files/link/$ENC" | json url; }

URL=$(link '{"one_time":true}')
curl -s -D "$W/h" -o "$W/thumb" -A client-a "$URL"
check "default link serves a JPEG thumbnail" "$(ctype "$W/h")" image/jpeg
check "other client cannot reuse a one-time link" "$(code -A client-b "$URL")" 404
TOKEN=$(sed -E 's#.*/v1/files/([A-Za-z0-9_-]{43})/.*#\1#' <<<"$URL")
check "status needs the API key" "$(code "$BASE/v1/files/status/$TOKEN")" 401
check "status with the key" "$(curl -s -H "$AUTH" "$BASE/v1/files/status/$TOKEN" | grep -c '"claimed":true')" 1

URL=$(link '{"original":true,"one_time":false}')
curl -s -D "$W/h" -o "$W/orig" "$URL"
check "explicit original is image/png" "$(ctype "$W/h")" image/png
check "original is byte-identical" "$(cmp -s "$W/pic.png" "$W/orig" && echo same || echo different)" same
check "Range request returns 206" "$(code -r 0-9 "$URL")" 206
check "dwn=1 forces a download" "$(curl -s -D - -o /dev/null "$URL?dwn=1" | grep -ci '^content-disposition: attachment')" 1

check "bad link token is a plain 404" "$(code "$BASE/v1/files/not-a-token")" 404
check "revoke the link" "$(code -X DELETE -H "$AUTH" "$BASE/v1/files/revoke/$URL")" 204
check "revoked link is dead" "$(code "$URL")" 404
URL=$(link '{"original":true,"one_time":false}')
check "soft delete by your id" "$(code -X DELETE -H "$AUTH" "$BASE/v1/files/$ENC")" 204
check "links die with the file" "$(code "$URL")" 404
check "info after delete" "$(code -H "$AUTH" "$BASE/v1/files/info/$ID")" 404

if (( fails )); then echo "$fails check(s) FAILED"; exit 1; fi
echo "all checks passed"
