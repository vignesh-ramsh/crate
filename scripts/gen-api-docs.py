#!/usr/bin/env python3
"""Regenerates docs/API.md from REAL responses: starts throwaway crate-vault servers (own temp dirs and
config), calls every endpoint, writes the results.

    cargo build && python3 scripts/gen-api-docs.py

Needs: a Valkey/Redis reachable at redis://127.0.0.1:6379 (only uses unique key prefixes, never flushes),
`valkey-server` or `redis-server` on PATH (a private throwaway instance on a free port is started and stopped
for the "link store down" example), and `requests`. CRATE_BIN overrides the binary (default: target/debug).
"""
import base64, hashlib, json, os, signal, socket, subprocess, tempfile, time
from urllib.parse import quote

import requests

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = os.environ.get("CRATE_BIN", f"{REPO}/target/debug/crate-vault")
KEY = "demo-key"
BASE = "https://files.example.com"
AUTH = {"Authorization": f"Bearer {KEY}"}
procs, tmpdirs = [], []


def start(port, extra_toml="", delivery="x-accel", redis_url="redis://127.0.0.1:6379/0"):
    d = tempfile.mkdtemp(); tmpdirs.append(d)
    cfg = f'''listen = "127.0.0.1:{port}"
storage_root = "{d}/vault"
public_base_url = "{BASE}"
delivery = "{delivery}"
api_key_hashes = ["{hashlib.sha256(KEY.encode()).hexdigest()}"]
redis_url = "{redis_url}"
redis_prefix = "apidoc:{port}:{os.getpid()}:"
{extra_toml}
'''
    open(f"{d}/c.toml", "w").write(cfg)
    env = dict(os.environ, RUST_BACKTRACE="0")
    p = subprocess.Popen([BIN, "serve", "-c", f"{d}/c.toml"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
    procs.append(p)
    for _ in range(60):
        try:
            requests.get(f"http://127.0.0.1:{port}/healthz", timeout=1); break
        except Exception:
            time.sleep(0.1)
    return f"http://127.0.0.1:{port}"


def free_port():
    with socket.socket() as sk:
        sk.bind(("127.0.0.1", 0))
        return sk.getsockname()[1]


def stop_all():
    for p in procs:
        p.send_signal(signal.SIGTERM)


# ---- rendering --------------------------------------------------------------------------------
OUT = []
def w(s=""): OUT.append(s)

SHOW = ["content-type", "content-disposition", "location", "x-accel-redirect", "cache-control", "content-length",
        "content-range", "accept-ranges", "retry-after", "www-authenticate", "tus-resumable", "tus-version",
        "tus-extension", "tus-max-size", "upload-offset", "upload-length", "upload-expires", "crate-file-id"]
REASON = {200: "OK", 201: "Created", 204: "No Content", 206: "Partial Content", 400: "Bad Request",
          401: "Unauthorized", 403: "Forbidden", 404: "Not Found", 405: "Method Not Allowed", 409: "Conflict",
          412: "Precondition Failed", 413: "Payload Too Large", 415: "Unsupported Media Type", 423: "Locked",
          429: "Too Many Requests", 503: "Service Unavailable", 507: "Insufficient Storage"}


def fmt_resp(r, headers=None, body_override=None):
    lines = [f"HTTP/1.1 {r.status_code} {REASON.get(r.status_code, '')}"]
    for h in (headers or SHOW):
        if h in r.headers:
            lines.append(f"{h}: {r.headers[h]}")
    ct = r.headers.get("content-type", "")
    if body_override is not None:
        body = body_override
    elif "json" in ct:
        body = json.dumps(r.json(), indent=2, ensure_ascii=False)
    elif not r.content:
        body = ""
    elif not ct.startswith("text/"):
        body = f"<{len(r.content)} bytes of {ct}>"
    else:
        body = r.text
    out = "\n".join(lines)
    return out + ("\n\n" + body if body else "")


def sample(title, usecase, request, resp_text, level=4, note=None):
    w(f"{'#' * level} {title}")
    w()
    if usecase:
        w(f"**Use case:** {usecase}")
        w()
    w("Request:")
    w(f"```bash\n{request.strip()}\n```")
    w()
    w("Response:")
    w(f"```http\n{resp_text.strip()}\n```")
    if note:
        w(); w(note)
    w()


def enc(v): return quote(v, safe="")
def rel(url): return url.replace(BASE, "")
def token(url): return url.split("/v1/files/")[1].split("/")[0]


PNG = base64.b64decode(open(f"{REPO}/scripts/smoke-test.sh").read().split("<<'B64'\n")[1].split("\nB64")[0])
PDF = b"%PDF-1.7\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"
IP = {"X-Real-IP": "203.0.113.7"}


def upload(base, path, private, name, data, ct, id=None):
    form = {"path": path, "private": private}
    if id is not None:
        form["id"] = id
    return requests.post(f"{base}/v1/files", headers={**AUTH, **IP}, data=form, files={"file": (name, data, ct)})


def tus_md(**kv):
    return ",".join(f"{k} {base64.b64encode(v.encode()).decode()}" for k, v in kv.items())


def main():
    quick = '[rate_limit]\nupload = { per_second = 1000.0, burst = 1000 }\ndownload = { per_second = 1000.0, burst = 1000 }\n'
    A = start(18095, quick)                                   # x-accel: what Nginx sees
    B = start(18096, quick, delivery="direct")                # direct: what a client receives
    C = start(18097, '[ip_allowlist]\nupload = ["10.0.0.0/8"]\n')
    D = start(18098, '[rate_limit]\nupload = { per_second = 0.1, burst = 1 }\n')
    E = start(18099, '[upload]\nmax_file_size = 100\n')
    F = start(18100, '[upload]\nmin_free_bytes = 9000000000000000000\n')
    vs = next((x for x in ("valkey-server", "redis-server") if subprocess.run(["which", x], capture_output=True).returncode == 0), None)
    G = priv = None
    if vs:  # private, throwaway link store so the "link store down" example never touches a real Valkey
        vport = free_port()
        priv = subprocess.Popen([vs, "--port", str(vport), "--save", "", "--appendonly", "no", "--bind", "127.0.0.1"],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        procs.append(priv)             # always stopped, even if the script fails half-way
        time.sleep(0.8)
        assert priv.poll() is None, f"could not start the private link store on port {vport}"
        G = start(18101, redis_url=f"redis://127.0.0.1:{vport}/0")

    # =========================== header =====================================================
    w("# crate-vault API reference")
    w()
    w("Every sample below is a **real request and response** captured from a running server by a script "
      "(`scripts/gen-api-docs.py`), not written by hand. File ids, tokens and timestamps differ on every run; "
      "the shapes do not.")
    w()
    w("* Base URL in the samples: `https://files.example.com` (your `public_base_url`). Shell samples assume `KEY` holds your API key and `API=https://files.example.com`.")
    w("* **Management endpoints** need `Authorization: Bearer <api key>`: call them from your backend only.")
    w("* **One endpoint serves files**: `GET /v1/files/{token | url | id}`. No key. It serves a *temporary link*, or a *public* file by its id. A private file can only be reached through a temporary link.")
    w("* Errors are JSON: `{\"error\": \"message\"}`. See [Errors](#errors).")
    w()
    w("## The id: one argument for everything")
    w()
    w("Every `{id}` in a path is **either** the file id we generate **or** your own id from upload. You never need to track both.")
    w()
    w("| When uploading, `id` is... | We store | In the response |")
    w("|---|---|---|")
    w("| not given | a generated file id (UUIDv4) | `file_id` = ours, `foreign_id` = `null` |")
    w("| a UUIDv4 (any case, with or without hyphens) | **that UUID as the file id** | `file_id` = yours (lower-case, no hyphens), `foreign_id` = `null` |")
    w("| anything else, e.g. Frappe's `/private/files/vp.jpeg` | your value as `foreign_id`, next to a generated file id | both `file_id` and `foreign_id` |")
    w()
    w("The response shape is the same in every case.")
    w()
    w("* **Slashes, spaces and Unicode are fine** in your id (max 512 bytes, no control characters, no leading/trailing spaces). It is matched exactly: case-sensitive, and `/a.png` is not `a.png`.")
    w("* **Always percent-encode the whole id** in a URL path (`/private/files/vp.jpeg` becomes `%2Fprivate%2Ffiles%2Fvp.jpeg`). Raw slashes work too, but proxies and HTTP libraries may rewrite `//` and `..`; encoding is robust. The shipped clients do it for you.")
    w("* An id may not **start with** one of the route words `info`, `list`, `link`, `revoke`, `status`, `thumbnails`, `upload` (those paths are other endpoints). `400` otherwise.")
    w("* **Unique across the whole vault.** An existing id (an active file, or an unfinished upload) is always `409`. A soft-deleted file releases your id at once; its file id stays reserved until the purge.")
    w()
    w("## Index")
    w()
    w("| Method and path | Auth | Purpose |")
    w("|---|---|---|")
    idx = [
        ("POST /v1/files", "key", "Upload a file: one request (multipart) or resumable (tus)"),
        ("OPTIONS /v1/files", "none", "Resumable upload: capabilities"),
        ("HEAD /v1/files/upload/{id}", "key", "Resumable upload: where do I resume?"),
        ("PATCH /v1/files/upload/{id}", "key", "Resumable upload: send a chunk"),
        ("DELETE /v1/files/upload/{id}", "key", "Resumable upload: abort"),
        ("GET /v1/files/info/{id}", "key", "Show a file's information"),
        ("GET /v1/files/list?path=", "key", "Browse a folder: sub-folders and files"),
        ("DELETE /v1/files/{id}", "key", "Soft-delete a file"),
        ("POST /v1/files/thumbnails/{id}", "key", "Regenerate thumbnails"),
        ("POST /v1/files/link/{id}", "key", "Create a temporary URL (or get a public file's permanent one)"),
        ("DELETE /v1/files/revoke/{token or url}", "key", "Revoke a temporary URL"),
        ("GET /v1/files/status/{token or url}", "key", "Check a URL without using it"),
        ("GET, HEAD /v1/files/{token or url or id}", "none", "Serve or download a file"),
        ("GET /healthz", "none", "Health"),
    ]
    for m, a, p in idx:
        w(f"| `{m}` | {a} | {p} |")
    w()

    # =========================== 1. upload ==================================================
    w("## 1. Upload: `POST /v1/files`")
    w()
    w("Two ways in, same result (a file object):")
    w()
    w("* **Resumable** (tus 1.0): the default for backends. Survives network errors, and can be resumed knowing only your own `id`. Standard clients (Uppy, tus-js-client, tus-py-client) work; the shipped Python, Node and PHP clients use it by default.")
    w("* **One request** (multipart): simplest, for curl and small files.")
    w()
    w("| Field | Required | Meaning |")
    w("|---|---|---|")
    w("| `path` | yes | Folder, at most 3 levels, each `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Created if missing. |")
    w("| `private` | no | `1` (default) = private, `0` = public. |")
    w("| `id` | no | Your own id (see above), or a UUIDv4 to use as the file id. |")
    w("| `file` | yes (multipart) | The file. Its type is detected from the content, not from what the client claims. |")
    w()
    w("The response is a **file object**:")
    w()
    w("| Field | Meaning |")
    w("|---|---|")
    w("| `file_id` | Our id (UUIDv4, 32 hex characters). Also the stored file name. |")
    w("| `foreign_id` | Your id, or `null` |")
    w("| `status` | `active`; `uploading` in the response that creates a resumable upload |")
    w("| `visibility`, `path`, `name`, `content_type`, `size`, `sha256`, `created_at` | what they say |")
    w("| `kind` | `image`, `video` or `other` (by content) |")
    w("| `thumbnail` | `none`, `pending`, `ready`, `failed` |")
    w("| `public_url`, `original_url` | Permanent URLs for public files (thumbnail / original), else `null`. They contain `file_id`, never your id. |")
    w()
    w("### 1.1 One request (multipart)")
    w()
    r = upload(A, "hr/payslips/2026", "1", "payslip-nov.pdf", PDF, "application/pdf")
    pdf = r.json()
    sample("Private document, no id", "Store a payslip; use the returned `file_id` later.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=hr/payslips/2026 -F private=1 \\\n  -F "file=@payslip-nov.pdf" $API/v1/files', fmt_resp(r))

    IMG_ID = "/private/files/vp.jpeg"
    r = upload(A, "hr/photos/2026", "1", "vp.jpeg", PNG, "text/html", id=IMG_ID)
    img = r.json()
    sample("Private image with your own id (a Frappe `file_url`)",
           "Keep Frappe's identifier next to ours: later, `info`, `link`, `delete`... all accept `/private/files/vp.jpeg`. "
           "The client's wrong content type (`text/html`) is ignored; the server detects the real type from the bytes.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=hr/photos/2026 -F private=1 -F id=/private/files/vp.jpeg \\\n  -F "file=@vp.jpeg;type=text/html" $API/v1/files',
           fmt_resp(r), note="`thumbnail` is `pending` and becomes `ready` once the default size is rendered (usually well under a second).")

    r = upload(A, "site/assets", "0", "logo.png", PNG, "image/png", id="brand/logo")
    pub = r.json()
    sample("Public file", "A logo or product picture that anyone may view through a permanent URL.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=site/assets -F private=0 -F id=brand/logo \\\n  -F "file=@logo.png" $API/v1/files',
           fmt_resp(r), note="Note that the permanent URLs use the file id, not `brand/logo`.")

    r = upload(A, "hr/contracts", "1", "c.pdf", PDF, "application/pdf", id="F74D3A8C-9E0B-4F6A-8D2C-1E5B7A9F0C3D")
    sample("A UUIDv4 as the id becomes the file id", "You already generate UUIDs: use them as the file id directly.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=hr/contracts -F id=F74D3A8C-9E0B-4F6A-8D2C-1E5B7A9F0C3D \\\n  -F "file=@c.pdf" $API/v1/files',
           fmt_resp(r), note="`foreign_id` is `null`: the UUID is the file id (normalised to lower-case without hyphens).")

    r = upload(A, "hr/photos/2026", "1", "again.jpeg", PNG, "image/jpeg", id=IMG_ID)
    sample("An id that already exists is always 409", "", 'curl -H "Authorization: Bearer $KEY" -F path=x -F id=/private/files/vp.jpeg -F file=@x.jpeg $API/v1/files', fmt_resp(r))
    r = upload(A, "hr", "1", "x.bin", b"x", "application/octet-stream", id="list/me")
    sample("An id that starts with a route word is refused", "", 'curl -H "Authorization: Bearer $KEY" -F path=hr -F id=list/me -F file=@x.bin $API/v1/files', fmt_resp(r))
    r = upload(A, "a/b/c/d", "1", "x.txt", b"x", "text/plain")
    sample("Path deeper than 3 levels", "", 'curl -H "Authorization: Bearer $KEY" -F path=a/b/c/d -F file=@x.txt $API/v1/files', fmt_resp(r))

    # ---- 1.2 resumable ----
    w("### 1.2 Resumable (tus)")
    w()
    w("The file id and your `id` are **reserved when the upload is created**, so a duplicate is refused at once, "
      "and the upload can be found again by your own `id` after a crash. The file stays invisible (not in `info`, "
      "`list`, or serving) until the last byte arrives.")
    w()
    w("`Upload-Metadata` is a comma-separated list of `key base64(value)` pairs: `path` (required), `private`, `id`, `filename`, `filetype`, and `sha256` (hex SHA-256 of the whole file: a mismatch discards the upload with `409`).")
    w()
    r = requests.options(f"{A}/v1/files")
    sample("Capabilities: `OPTIONS /v1/files`", "A client asks what the server supports (no key needed).",
           'curl -i -X OPTIONS $API/v1/files', fmt_resp(r, body_override=""))

    data = bytes(range(256)) * 400                                       # 102,400 bytes
    TUS_ID = "/private/files/big-export.bin"
    md = tus_md(path="payroll/exports", private="1", id=TUS_ID, filename="big-export.bin", sha256=hashlib.sha256(data).hexdigest())
    TUS = {**AUTH, "Tus-Resumable": "1.0.0"}
    r = requests.post(f"{A}/v1/files", headers={**TUS, "Upload-Length": str(len(data)), "Upload-Metadata": md})
    created = r.json()
    fid = created["file_id"]
    sample("Create: `POST /v1/files` with the tus headers", "Start a 100 KB upload under your own id. The response is the (still unfinished) file object.",
           f'curl -i -X POST -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \\\n  -H "Upload-Length: {len(data)}" \\\n  -H "Upload-Metadata: {md}" \\\n  $API/v1/files',
           fmt_resp(r), note="Decoded metadata: `path=payroll/exports`, `private=1`, `id=/private/files/big-export.bin`, `filename`, `sha256=<hash of the file>`.")

    r = requests.post(f"{A}/v1/files", headers={**TUS, "Upload-Length": "10", "Upload-Metadata": tus_md(path="x", id=TUS_ID)})
    sample("Create again with the same id: 409", "", 'curl -i -X POST ... -H "Upload-Metadata: ...id <base64 of /private/files/big-export.bin>" $API/v1/files', fmt_resp(r))

    r = requests.patch(f"{A}/v1/files/upload/{enc(TUS_ID)}", data=data[:40000],
                       headers={**TUS, "Upload-Offset": "0", "Content-Type": "application/offset+octet-stream"})
    sample("Send a chunk: `PATCH /v1/files/upload/{id}`", "Send the first 40,000 bytes. `{id}` is your own id or the file id. Repeat with the new offset until done.",
           f'curl -i -X PATCH -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \\\n  -H "Upload-Offset: 0" -H "Content-Type: application/offset+octet-stream" \\\n  --data-binary @chunk1 $API/v1/files/upload/{enc(TUS_ID)}',
           fmt_resp(r, body_override=""))
    r = requests.head(f"{A}/v1/files/upload/{enc(TUS_ID)}", headers=TUS)
    sample("Where do I resume? `HEAD /v1/files/upload/{id}`", "After a crash a client that knows only its own id asks how much the server has, then continues from `Upload-Offset`.",
           f'curl -I -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API/v1/files/upload/{enc(TUS_ID)}', fmt_resp(r, body_override=""))
    r = requests.get(f"{A}/v1/files/info/{enc(TUS_ID)}", headers=AUTH)
    sample("Unfinished uploads are not files", "", f'curl -H "Authorization: Bearer $KEY" $API/v1/files/info/{enc(TUS_ID)}', fmt_resp(r))
    r = requests.patch(f"{A}/v1/files/upload/{enc(TUS_ID)}", data=data[5:10],
                       headers={**TUS, "Upload-Offset": "5", "Content-Type": "application/offset+octet-stream"})
    sample("Wrong offset: 409", "A chunk that does not start where the server expects is refused; ask with HEAD to resynchronise.",
           f'curl -i -X PATCH ... -H "Upload-Offset: 5" $API/v1/files/upload/{enc(TUS_ID)}', fmt_resp(r))
    r = requests.patch(f"{A}/v1/files/upload/{enc(TUS_ID)}", data=data[40000:],
                       headers={**TUS, "Upload-Offset": "40000", "Content-Type": "application/offset+octet-stream"})
    sample("Final chunk", "The upload completes; `Crate-File-Id` is the file id.",
           f'curl -i -X PATCH ... -H "Upload-Offset: 40000" --data-binary @chunk2 $API/v1/files/upload/{enc(TUS_ID)}', fmt_resp(r, body_override=""))
    r = requests.get(f"{A}/v1/files/info/{enc(TUS_ID)}", headers=AUTH)
    sample("It is an ordinary file now", "", f'curl -H "Authorization: Bearer $KEY" $API/v1/files/info/{enc(TUS_ID)}', fmt_resp(r))

    r = requests.post(f"{A}/v1/files", headers={**TUS, "Upload-Length": "1000", "Upload-Metadata": tus_md(path="tmp", id="abort-me")})
    r = requests.delete(f"{A}/v1/files/upload/abort-me", headers=TUS)
    sample("Abort: `DELETE /v1/files/upload/{id}`", "The user cancelled. The partial file is removed and both ids are free again. (`DELETE /v1/files/{id}` on an unfinished upload does the same.)",
           'curl -i -X DELETE -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API/v1/files/upload/abort-me', fmt_resp(r, body_override=""))
    r = requests.head(f"{A}/v1/files/upload/{enc(TUS_ID)}", headers=AUTH)
    assert r.status_code == 412, r.status_code
    sample("Missing `Tus-Resumable` header", "Every tus call after creation must carry it. (On `POST /v1/files` its presence is what selects the resumable protocol; without it the request is read as multipart.)",
           f'curl -I -H "Authorization: Bearer $KEY" $API/v1/files/upload/{enc(TUS_ID)}', fmt_resp(r, body_override=""))

    # =========================== 2. info ====================================================
    w("## 2. Info: `GET /v1/files/info/{id}`")
    w()
    r = requests.get(f"{A}/v1/files/info/{enc(IMG_ID)}", headers=AUTH)
    sample("By your own id", "Check a file's size, type or thumbnail status before showing it.",
           f'curl -H "Authorization: Bearer $KEY" $API/v1/files/info/{enc(IMG_ID)}', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/info/{img['file_id']}", headers=AUTH)
    sample("By the file id", "The same file. Raw slashes also work: `$API/v1/files/info//private/files/vp.jpeg`.", f'curl -H "Authorization: Bearer $KEY" $API/v1/files/info/{img["file_id"]}', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/info/nobody-has-this-id", headers=AUTH)
    sample("Unknown id", "Also what you get for soft-deleted files and unfinished uploads.", 'curl -H "Authorization: Bearer $KEY" $API/v1/files/info/nobody-has-this-id', fmt_resp(r))

    # =========================== 3. list ====================================================
    w("## 3. Browse: `GET /v1/files/list?path=`")
    w()
    w("The **sub-folders and files directly inside** a folder, for a file-manager UI: folders first, then files, each sorted by name. "
      "`path` may be `payroll` or `/payroll`; empty or `/` is the top level. Folders are derived from the files in them (an empty folder is not shown).")
    w()
    w("| Query | Meaning |")
    w("|---|---|")
    w("| `path` | Folder to browse. |")
    w("| `private` | `0` or `1` to look at one tree only. Absent = both trees merged (each file says which it is in `visibility`). |")
    w("| `limit`, `cursor` | Page size (default 200, max 1000); pass `next_cursor` back as `cursor`. |")
    w("| `thumbs=true` | Add `thumbnail_url` to images/videos that already have a thumbnail: a reusable link valid for `ttl_secs` (default 300), size `size` (default `md`). A listing never starts a render. |")
    w()
    for pth, pr, name, data_, ct, i in [("payroll/payslips", "1", "jan.pdf", PDF, "application/pdf", None),
                                        ("payroll/employee-pics", "0", "vp.png", PNG, "image/png", "/files/employee-pics/vp.png"),
                                        ("payroll", "1", "readme.txt", b"hi", "text/plain", None)]:
        upload(A, pth, pr, name, data_, ct, id=i)
    r = requests.get(f"{A}/v1/files/list", headers=AUTH)
    sample("Top level", "The root of the file manager.", 'curl -H "Authorization: Bearer $KEY" $API/v1/files/list', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/list", headers=AUTH, params={"path": "/payroll"})
    sample("A folder: sub-folders and files", "Show `payslips`, `employee-pics` and the file `readme.txt`.",
           'curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=/payroll"', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/list", headers=AUTH, params={"path": "payroll", "private": "0"})
    sample("Only the public tree", "", 'curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll&private=0"', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/list", headers=AUTH, params={"path": "payroll", "limit": "1"})
    page1 = r.json()
    sample("Paging", "One entry per page; pass `next_cursor` back as `cursor` until it is `null`.",
           'curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll&limit=1"', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/list", headers=AUTH, params={"path": "payroll", "limit": "1", "cursor": page1["next_cursor"]})
    sample("Next page", "", f'curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll&limit=1&cursor={page1["next_cursor"]}"', fmt_resp(r))
    pic = requests.get(f"{A}/v1/files/list", headers=AUTH, params={"path": "payroll/employee-pics"}).json()["files"][0]
    requests.post(f"{A}/v1/files/link/{pic['file_id']}", headers=AUTH, json={"ttl_secs": 60, "one_time": False})  # renders the thumbnail
    r = requests.get(f"{A}/v1/files/list", headers=AUTH, params={"path": "payroll/employee-pics", "thumbs": "true", "ttl_secs": "120"})
    sample("With thumbnail links", "Show a grid of previews: each image carries a ready-to-use, reusable thumbnail URL.",
           'curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll/employee-pics&thumbs=true&ttl_secs=120"', fmt_resp(r))

    # =========================== 4. delete ==================================================
    w("## 4. Delete: `DELETE /v1/files/{id}`")
    w()
    w("A **soft delete**. The file is gone at once for everyone (info, list, links, public URLs, thumbnails all answer 404), "
      "but its bytes and metadata are kept for `purge.retention_days` (default 30). A background job then removes them for good; "
      "there is no API for that. Your own `id` can be used again immediately.")
    w()
    tmp = upload(A, "tmp", "1", "old.png", PNG, "image/png", id="/files/old.png").json()
    r = requests.delete(f"{A}/v1/files/{enc('/files/old.png')}", headers=AUTH)
    sample("Delete by your own id", "Remove a file when the record that owns it is deleted.",
           f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/{enc("/files/old.png")}', fmt_resp(r))
    r = requests.delete(f"{A}/v1/files/{enc('/files/old.png')}", headers=AUTH)
    sample("Deleting twice", "", f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/{enc("/files/old.png")}', fmt_resp(r))
    r = upload(A, "tmp", "1", "new.png", PNG, "image/png", id="/files/old.png")
    sample("The id is free again", "Replace a document: delete it, upload the new version under the same id.",
           'curl -H "Authorization: Bearer $KEY" -F path=tmp -F id=/files/old.png -F file=@new.png $API/v1/files', fmt_resp(r, body_override=json.dumps({k: r.json()[k] for k in ("file_id", "foreign_id", "status")}, indent=2) + "\n(shortened)"))

    # =========================== 5. thumbnails ==============================================
    w("## 5. Regenerate thumbnails: `POST /v1/files/thumbnails/{id}`")
    w()
    r = requests.post(f"{A}/v1/files/thumbnails/{enc(IMG_ID)}", headers=AUTH)
    sample("Re-render", "After changing thumbnail settings, or to retry a render that failed (`thumbnail: \"failed\"`). Deletes the existing thumbnails and renders the default size again.",
           f'curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/thumbnails/{enc(IMG_ID)}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/thumbnails/{pdf['file_id']}", headers=AUTH)
    sample("A file without thumbnails", "", f'curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/thumbnails/{pdf["file_id"]}', fmt_resp(r))

    # =========================== 6. link ====================================================
    w("## 6. Create a URL: `POST /v1/files/link/{id}`")
    w()
    w("Body (JSON, every field optional; an empty body is fine):")
    w()
    w("| Field | Default | Meaning |")
    w("|---|---|---|")
    w("| `ttl_secs` | `link.default_ttl_secs` (300) | Lifetime of an unused link, at most `link.max_ttl_secs` (86400). |")
    w("| `one_time` | `link.one_time` (true) | `true` = single use, `false` = reusable until it expires. `400` if the server forbids overrides (`link.allow_override = false`) and you ask for something else. |")
    w("| `original` | `false` | `true` = the real file. **Images and videos give a thumbnail unless you ask for the original.** |")
    w("| `size` | `thumbnail.default_size` (`md`) | Thumbnail size (`sm`/`md`/`lg` by default). Only configured names. Not with `original`. |")
    w("| `disposition` | none | `inline` or `attachment`. Without it, safe types (raster images, video, audio, PDF, plain text) are shown in the browser; everything else downloads. HTML, SVG and XML always download. |")
    w()
    w("**Private files** always get a temporary link. **Public files** get their **permanent URL** (`permanent: true`) "
      "unless the body contains `ttl_secs` or `one_time` (either key, any value): then they get a temporary link too.")
    w()
    w("**One-time:** with `link.one_time_mode = \"bound\"` (default) the first client to open the link (IP + browser) owns it and may re-request it "
      "(Range, resume) until it expires; anyone else gets `404`. With `\"strict\"` it dies after the first request. `HEAD` and `status` never use a link up. "
      "The thumbnail-or-original choice is fixed here: whoever holds the URL cannot change it.")
    w()
    r = requests.post(f"{A}/v1/files/link/{pdf['file_id']}", headers=AUTH, json={"ttl_secs": 60})
    pdf_link = r.json()
    sample("Document, 60 seconds", "A \"Download payslip\" button: check permission in your app, then create a link and redirect to it.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"ttl_secs":60}}\' $API/v1/files/link/{pdf["file_id"]}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{enc(IMG_ID)}", headers=AUTH, json={})
    sample("Image by your own id, no options: you get the THUMBNAIL", "Show a preview. Cheap to serve; strips EXIF/GPS metadata.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{}}\' $API/v1/files/link/{enc(IMG_ID)}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{enc(IMG_ID)}", headers=AUTH, json={"original": True, "one_time": False, "ttl_secs": 600})
    orig_link = r.json()
    sample("Image, original, reusable for 10 minutes", "A \"Download original\" button, or a full-size image that may be reloaded.",
           f'curl -H "Authorization: Bearer $KEY" \\\n  -d \'{{"original":true,"one_time":false,"ttl_secs":600}}\' $API/v1/files/link/{enc(IMG_ID)}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{enc(IMG_ID)}", headers=AUTH, json={"size": "sm"})
    sample("Other thumbnail size", "A small icon in a list. Rendered on first use, then cached.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"size":"sm"}}\' $API/v1/files/link/{enc(IMG_ID)}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{pub['file_id']}", headers=AUTH, json={})
    sample("Public file, no ttl/one_time: the permanent URL", "Put it in a web page. No expiry, cannot be revoked (delete the file to remove it).",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{}}\' $API/v1/files/link/{enc("brand/logo")}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{pub['file_id']}", headers=AUTH, json={"original": True})
    sample("Public file, original: still permanent", "", f'curl -H "Authorization: Bearer $KEY" -d \'{{"original":true}}\' $API/v1/files/link/{enc("brand/logo")}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{pub['file_id']}", headers=AUTH, json={"ttl_secs": 120})
    sample("Public file with a ttl: a temporary link", "You asked for an expiring link, so you get one.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"ttl_secs":120}}\' $API/v1/files/link/{enc("brand/logo")}', fmt_resp(r))
    html = upload(A, "uploads", "1", "page.html", b"<script>alert(1)</script>", "text/html").json()
    lh = requests.post(f"{A}/v1/files/link/{html['file_id']}", headers=AUTH, json={"disposition": "inline"}).json()
    r = requests.get(A + rel(lh["url"]), headers=IP)
    sample("Asking to display an HTML file inline: refused", "Security check. Uploaded HTML/SVG/XML is never rendered in the browser, even if asked.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"disposition":"inline"}}\' $API/v1/files/link/{html["file_id"]}\ncurl -i <the returned url>',
           fmt_resp(r, headers=["content-type", "content-disposition", "x-accel-redirect", "cache-control"]),
           note="The response also carries `x-content-type-options: nosniff` and `content-security-policy: default-src 'none'; sandbox`.")
    for body, title in [({"size": "huge"}, "Errors: size that is not configured"), ({"ttl_secs": 999999}, "Errors: TTL above the maximum")]:
        r = requests.post(f"{A}/v1/files/link/{img['file_id']}", headers=AUTH, json=body)
        sample(title, "", f'curl -H "Authorization: Bearer $KEY" -d \'{json.dumps(body)}\' $API/v1/files/link/{img["file_id"]}', fmt_resp(r))
    r = requests.post(f"{A}/v1/files/link/{pdf['file_id']}", headers=AUTH, json={"size": "sm"})
    sample("Errors: thumbnail of a file that has none", "", f'curl -H "Authorization: Bearer $KEY" -d \'{{"size":"sm"}}\' $API/v1/files/link/{pdf["file_id"]}', fmt_resp(r))

    # =========================== 7. revoke ==================================================
    w("## 7. Revoke: `DELETE /v1/files/revoke/{token or url}`")
    w()
    w("Pass the token (the part after `/v1/files/` in the URL) or the whole URL, percent-encoded.")
    w()
    r = requests.delete(f"{A}/v1/files/revoke/{token(orig_link['url'])}", headers=AUTH)
    sample("Revoke by token", "The user lost access, or you issued a link by mistake.",
           f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/revoke/{token(orig_link["url"])}', fmt_resp(r))
    l2 = requests.post(f"{A}/v1/files/link/{pdf['file_id']}", headers=AUTH, json={"one_time": False}).json()
    r = requests.delete(f"{A}/v1/files/revoke/{enc(l2['url'])}", headers=AUTH)
    sample("Revoke by URL", "", f'curl -X DELETE -H "Authorization: Bearer $KEY" "$API/v1/files/revoke/{enc(l2["url"])}"', fmt_resp(r))
    r = requests.delete(f"{A}/v1/files/revoke/{token(orig_link['url'])}", headers=AUTH)
    sample("Already revoked or unknown", "", f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/revoke/{token(orig_link["url"])}', fmt_resp(r))
    r = requests.delete(f"{A}/v1/files/revoke/{enc(pub['public_url'])}", headers=AUTH)
    sample("A permanent public URL cannot be revoked", "Delete the file instead.", f'curl -X DELETE -H "Authorization: Bearer $KEY" "$API/v1/files/revoke/{enc(pub["public_url"])}"', fmt_resp(r))

    # =========================== 8. serve ===================================================
    w("## 8. Serve: `GET /v1/files/{token or url or id}`")
    w()
    w("The one endpoint that sends file bytes. **No API key.** Give the user the URL from `link`.")
    w()
    w("* **A temporary link** (`/v1/files/<token>/<name>`): the rendition (thumbnail or original) was fixed when it was created. The trailing `/<name>` is cosmetic.")
    w("* **A public file's id** (file id or your own id): a thumbnail for images/videos by default; `?original=true` for the original, `?size=sm` for another size.")
    w("* **A private file's id: always a generic `404`**, with or without an API key. Private files are only reachable through temporary links.")
    w("* `?dwn=true` (or `1`) forces a download (`Content-Disposition: attachment`). Without it, safe types are shown in the browser; HTML/SVG/XML always download.")
    w("* Every failure is the same `404`: unknown, expired, already used, opened by a different client, revoked, deleted, private.")
    w()
    r = requests.get(A + rel(pdf_link["url"]), headers={**IP, "User-Agent": "browser-1"})
    sample("What the app returns to Nginx (production)",
           "In production the app authorises the request and answers with an empty body and an `X-Accel-Redirect` header. "
           "**Nginx removes that header and sends the file itself** (sendfile, Range, resume).",
           f'curl -i {pdf_link["url"]}', fmt_resp(r), note="This is the app's raw answer. A real client never sees `x-accel-redirect`.")

    pb = upload(B, "hr/payslips/2026", "1", "payslip-nov.pdf", PDF, "application/pdf").json()
    lb = requests.post(f"{B}/v1/files/link/{pb['file_id']}", headers=AUTH, json={"one_time": False}).json()
    urlb = B + rel(lb["url"])
    r = requests.get(urlb, headers={"User-Agent": "browser-1"})
    sample("What the client receives", "The final response after Nginx (or, in development mode, the app itself) sends the bytes.",
           f'curl -i {lb["url"]}', fmt_resp(r, body_override="<binary file content>"),
           note="Captured in development (`direct`) mode. Behind Nginx the headers are the same plus the ones Nginx adds for static files, typically `etag` and `last-modified`.")
    r = requests.get(urlb, headers={"User-Agent": "browser-1", "Range": "bytes=0-7"})
    sample("Resume / partial download", "Continue a broken download (`curl -C -`), or seek in a video.",
           f'curl -i -H "Range: bytes=0-7" {lb["url"]}', fmt_resp(r, body_override=r.text))
    r = requests.get(urlb + "?dwn=true", headers={"User-Agent": "browser-1"})
    sample("Force a download: `?dwn=true`", "A \"Download\" button next to a PDF that would otherwise open in the browser.",
           f'curl -i "{lb["url"]}?dwn=true"', fmt_resp(r, body_override="<binary file content>"))
    lb1 = requests.post(f"{B}/v1/files/link/{pb['file_id']}", headers=AUTH, json={"one_time": True}).json()
    u1 = B + rel(lb1["url"])
    requests.get(u1, headers={"X-Real-IP": "203.0.113.7", "User-Agent": "browser-1"})
    r = requests.get(u1, headers={"X-Real-IP": "198.51.100.9", "User-Agent": "someone-else"})
    sample("One-time link opened by a second client", "A forwarded link does not work for anyone but the first person who opened it.",
           f'curl -i {lb1["url"]}      # from a different IP / browser', fmt_resp(r))
    lh = requests.post(f"{B}/v1/files/link/{pb['file_id']}", headers=AUTH, json={"one_time": True}).json()
    r = requests.head(B + rel(lh["url"]), headers={"User-Agent": "scanner"})
    sample("`HEAD`: check without using the link up", "Link previews and virus scanners often send HEAD first.",
           f'curl -I {lh["url"]}', fmt_resp(r, body_override=""))

    sample_title = "Public file by its file id: thumbnail by default"
    r = requests.get(f"{A}/v1/files/{pub['file_id']}/logo.png", headers=IP)
    sample(sample_title, "Product pictures on a website. Cached for an hour.",
           f'curl -i {pub["public_url"]}', fmt_resp(r), note="The app's raw answer (`x-accel-redirect`); Nginx turns it into the image bytes.")
    r = requests.get(f"{A}/v1/files/{enc('brand/logo')}", headers=IP)
    sample("Public file by your own id", "Same file, addressed the way your system knows it.", f'curl -i $API/v1/files/{enc("brand/logo")}', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/{pub['file_id']}?original=true", headers=IP)
    sample("Public file: the original", "", f'curl -i "{pub["original_url"]}"', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/{pub['file_id']}?size=sm", headers=IP)
    sample("Public file: another thumbnail size", "", f'curl -i "$API/v1/files/{pub["file_id"]}?size=sm"', fmt_resp(r))
    tok_thumb = requests.post(f"{A}/v1/files/link/{enc(IMG_ID)}", headers=AUTH, json={"one_time": False}).json()
    r = requests.get(A + rel(tok_thumb["url"]) + "?original=true&size=lg", headers=IP)
    sample("`original=true` on a temporary thumbnail link is ignored", "The rendition was fixed when the link was created; the holder of the URL cannot upgrade it.",
           f'curl -i "{tok_thumb["url"]}?original=true"', fmt_resp(r), note="Still the `md` thumbnail.")
    r = requests.get(f"{A}/v1/files/{img['file_id']}", headers=IP)
    sample("A private file by its id: always the generic 404", "Private files are only reachable through temporary links.",
           f'curl -i $API/v1/files/{img["file_id"]}', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/{img['file_id']}", headers=AUTH)
    sample("...even with the API key", "", f'curl -i -H "Authorization: Bearer $KEY" $API/v1/files/{img["file_id"]}', fmt_resp(r))

    # =========================== 9. status ==================================================
    w("## 9. Status: `GET /v1/files/status/{token or url}`")
    w()
    w("Look at a URL **without using it up**. Needs the API key (`401` without it). Unknown, expired, revoked and deleted-file links answer `404`.")
    w()
    st_link = requests.post(f"{A}/v1/files/link/{enc(IMG_ID)}", headers=AUTH, json={"ttl_secs": 300}).json()
    r = requests.get(f"{A}/v1/files/status/{token(st_link['url'])}", headers=AUTH)
    sample("A fresh one-time link", "Before sending a link to a user, check it is still valid; or show \"expires in...\" in your UI.",
           f'curl -H "Authorization: Bearer $KEY" $API/v1/files/status/{token(st_link["url"])}', fmt_resp(r))
    requests.get(A + rel(st_link["url"]), headers={**IP, "User-Agent": "browser-1"})
    r = requests.get(f"{A}/v1/files/status/{enc(st_link['url'])}", headers=AUTH)
    sample("After a client opened it, by URL", "`claimed: true`: only that client can use it again, until it expires.",
           f'curl -H "Authorization: Bearer $KEY" "$API/v1/files/status/{enc(st_link["url"])}"', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/status/{pub['file_id']}", headers=AUTH)
    sample("A public file", "Permanent: nothing to expire.", f'curl -H "Authorization: Bearer $KEY" $API/v1/files/status/{pub["file_id"]}', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/status/{token(st_link['url'])}")
    sample("Without the API key", "", f'curl -i $API/v1/files/status/{token(st_link["url"])}', fmt_resp(r))
    r = requests.get(f"{A}/v1/files/status/not-a-link", headers=AUTH)
    sample("Unknown link", "", 'curl -H "Authorization: Bearer $KEY" $API/v1/files/status/not-a-link', fmt_resp(r))

    # =========================== 10. health =================================================
    w("## 10. Health: `GET /healthz`")
    w()
    r = requests.get(f"{A}/healthz")
    sample("Health", "Liveness probe for monitoring; it also pings the link store. (The shipped Nginx config only lets `localhost` call this route.)",
           'curl -i http://127.0.0.1:8088/healthz', fmt_resp(r, headers=["content-type"], body_override=r.text))

    # =========================== errors =====================================================
    w("## Errors")
    w()
    w("| Status | Meaning | Typical cause |")
    w("|---|---|---|")
    w("| 400 | Bad request | Invalid path/id/field, size not configured, thumbnail asked for a file that has none, permanent URL given to `revoke` |")
    w("| 401 | Unauthorized | Missing or wrong API key (`Authorization: Bearer <key>`) on a management endpoint |")
    w("| 403 | Forbidden | The client's IP is not in the allowlist for this class of endpoint |")
    w("| 404 | Not found | Unknown, deleted, unfinished or private id; unknown, expired, used, revoked or foreign link |")
    w("| 405 | Method not allowed | e.g. `GET /v1/files/revoke/...` with a valid key |")
    w("| 409 | Conflict | The id already exists; thumbnail could not be made; tus offset or checksum mismatch |")
    w("| 412 | Precondition failed | A resumable-upload `HEAD`/`PATCH`/`DELETE` without `Tus-Resumable: 1.0.0` |")
    w("| 413 | Payload too large | File above `upload.max_file_size`, or JSON body above 16 KB |")
    w("| 415 | Unsupported media type | tus `PATCH` without `Content-Type: application/offset+octet-stream` |")
    w("| 423 | Locked | Two requests are writing to the same resumable upload |")
    w("| 429 | Too many requests | Per-IP rate limit; wait `Retry-After` seconds |")
    w("| 503 | Unavailable | Link store (Valkey/Redis) down, or too many unfinished uploads. Retry later. |")
    w("| 507 | Insufficient storage | Free disk would drop below `upload.min_free_bytes` |")
    w()
    w("Management endpoints check, in this order: IP allowlist (`403`), rate limit (`429`), API key (`401`). "
      "Serving checks the download allowlist and rate limit only.")
    w()
    w("Examples of the most common errors:")
    w()
    r = requests.get(f"{A}/v1/files/list", params={"path": "x"})
    sample("401: no key", "", 'curl -i "$API/v1/files/list?path=x"', fmt_resp(r))
    r = requests.get(f"{C}/v1/files/list", params={"path": "x"}, headers={**AUTH, "X-Real-IP": "203.0.113.9"})
    sample("403: client not in `ip_allowlist.upload`", "", '# server configured with  ip_allowlist.upload = ["10.0.0.0/8"]\ncurl -i -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=x"   # from 203.0.113.9', fmt_resp(r))
    requests.get(f"{D}/v1/files/list", params={"path": "x"}, headers={**AUTH, "X-Real-IP": "203.0.113.9"})
    r = requests.get(f"{D}/v1/files/list", params={"path": "x"}, headers={**AUTH, "X-Real-IP": "203.0.113.9"})
    sample("429: rate limit", "", '# server configured with  rate_limit.upload = { per_second = 0.1, burst = 1 }\ncurl -i -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=x"   # second request', fmt_resp(r))
    r = upload(E, "x", "1", "big.bin", b"x" * 500, "application/octet-stream")
    sample("413: file too large", "", '# server configured with  upload.max_file_size = 100\ncurl -i -H "Authorization: Bearer $KEY" -F path=x -F file=@big.bin $API/v1/files', fmt_resp(r))
    r = upload(F, "x", "1", "a.txt", b"x", "text/plain")
    sample("507: disk almost full", "", '# server configured with  upload.min_free_bytes larger than the free space (e.g. 9000000000000000000)\ncurl -i -H "Authorization: Bearer $KEY" -F path=x -F file=@a.txt $API/v1/files', fmt_resp(r))
    if G:
        fg = upload(G, "x", "1", "a.pdf", PDF, "application/pdf").json()
        priv.terminate(); priv.wait(); time.sleep(0.5)
        r = requests.post(f"{G}/v1/files/link/{fg['file_id']}", headers=AUTH, json={})
        assert r.status_code == 503, f"expected 503 with the link store down, got {r.status_code}"
        sample("503: link store down", "Links fail closed and recover by themselves when Valkey is back.",
               f'curl -i -H "Authorization: Bearer $KEY" -d \'{{}}\' $API/v1/files/link/{fg["file_id"]}', fmt_resp(r))

    open(f"{REPO}/docs/API.md", "w").write("\n".join(OUT) + "\n")
    stop_all()


try:
    main()
finally:
    stop_all()
    for d in tmpdirs:
        subprocess.run(["rm", "-rf", d])
