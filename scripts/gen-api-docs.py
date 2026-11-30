#!/usr/bin/env python3
"""Regenerates docs/API.md from REAL responses: starts throwaway crate-vault servers (own temp dirs and
config), calls every endpoint, writes the results.

    cargo build && python3 scripts/gen-api-docs.py

Needs: a Valkey/Redis reachable at redis://127.0.0.1:6379 (only uses unique key prefixes, never flushes),
`valkey-server` or `redis-server` on PATH (a private throwaway instance on port 16379 is started and stopped
for the "link store down" example), and `requests`. CRATE_BIN overrides the binary (default: target/debug).
"""
import base64, json, os, re, signal, subprocess, sys, tempfile, time, hashlib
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


def stop_all():
    for p in procs:
        p.send_signal(signal.SIGTERM)


# ---- rendering --------------------------------------------------------------------------------
OUT = []
def w(s=""): OUT.append(s)

SHOW = ["content-type", "content-disposition", "location", "x-accel-redirect", "cache-control", "content-length",
        "content-range", "accept-ranges", "retry-after", "www-authenticate", "tus-resumable", "tus-version",
        "tus-extension", "tus-max-size", "upload-offset", "upload-length", "upload-expires", "crate-file-id"]

def fmt_resp(r, headers=None, body_override=None, trim_binary=True):
    reason = {200: "OK", 201: "Created", 204: "No Content", 206: "Partial Content", 400: "Bad Request",
              401: "Unauthorized", 403: "Forbidden", 404: "Not Found", 409: "Conflict", 412: "Precondition Failed",
              413: "Payload Too Large", 415: "Unsupported Media Type", 423: "Locked", 429: "Too Many Requests",
              503: "Service Unavailable", 507: "Insufficient Storage"}.get(r.status_code, "")
    lines = [f"HTTP/1.1 {r.status_code} {reason}"]
    for h in (headers or SHOW):
        if h in r.headers:
            lines.append(f"{h}: {r.headers[h]}")
    ct = r.headers.get("content-type", "")
    if body_override is not None:
        body = body_override
    elif "json" in ct:
        body = json.dumps(r.json(), indent=2)
    elif not r.content:
        body = ""
    elif trim_binary and not ct.startswith("text/"):
        body = f"<{len(r.content)} bytes of {ct}>"
    else:
        body = r.text
    out = "\n".join(lines)
    if body:
        out += "\n\n" + body
    return out


def sample(title, usecase, request, resp_text, level=3, note=None, req_lang="bash", resp_lang="http"):
    w(f"{'#' * level} {title}")
    w()
    if usecase:
        w(f"**Use case:** {usecase}")
        w()
    w("Request:")
    w(f"```{req_lang}\n{request.strip()}\n```")
    w()
    w("Response:")
    w(f"```{resp_lang}\n{resp_text.strip()}\n```")
    if note:
        w(); w(note)
    w()


def rel(url): return url.replace(BASE, "")


# ---- sample data ------------------------------------------------------------------------------
PNG = base64.b64decode(open(f"{REPO}/scripts/smoke-test.sh").read().split("<<'B64'\n")[1].split("\nB64")[0])
PDF = b"%PDF-1.7\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n"


def upload(base, path, private, name, data, ct, ip="203.0.113.7"):
    return requests.post(f"{base}/v1/files", headers={**AUTH, "X-Real-IP": ip},
                         data={"path": path, "private": private}, files={"file": (name, data, ct)})


def main():
    A = start(18095)                                   # x-accel (what Nginx sees)
    B = start(18096, delivery="direct")                # direct (what a client sees without Nginx)
    C = start(18097, '[ip_allowlist]\nupload = ["10.0.0.0/8"]\n')
    D = start(18098, '[rate_limit]\nupload = { per_second = 0.1, burst = 1 }\n')
    E = start(18099, '[upload]\nmax_file_size = 100\n')
    F = start(18100, '[upload]\nmin_free_bytes = 9000000000000000000\n')
    # Private, throwaway link store so the "link store down" example never touches a real Valkey.
    vs = next((x for x in ("valkey-server", "redis-server") if subprocess.run(["which", x], capture_output=True).returncode == 0), None)
    G = None
    if vs:
        priv = subprocess.Popen([vs, "--port", "16379", "--save", "", "--appendonly", "no", "--bind", "127.0.0.1"],
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        time.sleep(0.8)
        G = start(18101, redis_url="redis://127.0.0.1:16379/0")

    # =========================== document header ============================================
    w("# crate-vault API reference")
    w()
    w("Every sample below is a **real request and response** captured from a running server by a script, "
      "not written by hand. Ids, tokens and timestamps differ on every run; the shapes do not.")
    w()
    w("* Base URL in the samples: `https://files.example.com` (your `public_base_url`).")
    w("* **Management API** (`/v1/...`): needs `Authorization: Bearer <api key>`. Call it from your backend only.")
    w("* **Delivery** (`/d/...`, `/p/...`): no key. `/d/` needs a temporary link, `/p/` only works for public files.")
    w("* Errors are JSON: `{\"error\": \"message\"}`. See [section 6](#6-errors).")
    w("* Shell samples assume `KEY` holds your API key and `API=https://files.example.com`.")
    w()
    w("## Index")
    w()
    w("| # | Method and path | Auth | Purpose |")
    w("|---|---|---|---|")
    idx = [
        ("1.1", "POST /v1/files", "key", "Upload a file (multipart)"),
        ("1.2", "GET /v1/files/{id}", "key", "Get a file's metadata"),
        ("1.3", "GET /v1/files?path=…", "key", "List a folder"),
        ("1.4", "DELETE /v1/files/{id}", "key", "Delete a file and its thumbnails"),
        ("1.5", "POST /v1/files/{id}/thumbnails", "key", "Re-render thumbnails"),
        ("2.1", "POST /v1/files/{id}/links", "key", "Create a temporary download link"),
        ("2.2", "DELETE /v1/links/{token}", "key", "Revoke a link"),
        ("3.1", "GET /d/{token}[/{name}]", "link", "Download through a temporary link"),
        ("3.2", "HEAD /d/{token}", "link", "Check a link without using it up"),
        ("3.3", "GET /p/{id}[/{name}]", "none", "Permanent URL of a public file"),
        ("4.1", "OPTIONS /v1/uploads", "none", "Resumable upload: discover capabilities"),
        ("4.2", "POST /v1/uploads", "key", "Resumable upload: create"),
        ("4.3", "HEAD /v1/uploads/{id}", "key", "Resumable upload: where do I resume?"),
        ("4.4", "PATCH /v1/uploads/{id}", "key", "Resumable upload: send a chunk"),
        ("4.5", "DELETE /v1/uploads/{id}", "key", "Resumable upload: abort"),
        ("5.1", "GET /healthz", "none", "Liveness (includes the link store)"),
    ]
    for r in idx:
        w(f"| {r[0]} | `{r[1]}` | {r[2]} | {r[3]} |")
    w()

    # =========================== 1. FILES ===================================================
    w("## 1. Files")
    w()
    w("### 1.1 `POST /v1/files`: upload")
    w()
    w("Multipart form with three fields:")
    w()
    w("| Field | Required | Meaning |")
    w("|---|---|---|")
    w("| `path` | yes | Folder, at most 3 levels, each `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Created if missing. |")
    w("| `private` | no | `1` (default) = private, `0` = public. |")
    w("| `file` | yes | The file. Streamed to disk; its type is detected from the content, not from what the client claims. |")
    w()
    w("The response contains the **file id**. Store it in your own database; it is the only thing you need.")
    w()

    r = upload(A, "hr/payslips/2026", "1", "payslip-nov.pdf", PDF, "application/pdf")
    pdf = r.json()
    sample("Private document", "Store a payslip that only authorised users may download.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=hr/payslips/2026 -F private=1 \\\n  -F "file=@payslip-nov.pdf" $API/v1/files',
           fmt_resp(r), level=4,
           note="`kind` is `other` (not an image or video), so `thumbnail` is `none` and links serve the original.")

    r = upload(A, "hr/photos/2026", "1", "team.png", PNG, "text/html")   # client lies about the type
    img = r.json()
    sample("Private image (the client's wrong content type is ignored)",
           "Store a photo. The server detects the real type from the bytes and starts a thumbnail in the background.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=hr/photos/2026 -F private=1 \\\n  -F "file=@team.png;type=text/html" $API/v1/files',
           fmt_resp(r), level=4,
           note="`thumbnail` is `pending` here and becomes `ready` once the default size is rendered (usually well under a second).")

    r = upload(A, "site/assets", "0", "logo.png", PNG, "image/png")
    pub = r.json()
    sample("Public file",
           "Store a logo or product picture that anyone may view through a permanent URL.",
           'curl -H "Authorization: Bearer $KEY" \\\n  -F path=site/assets -F private=0 \\\n  -F "file=@logo.png" $API/v1/files',
           fmt_resp(r), level=4,
           note="Public files add `public_url` (thumbnail for images/videos) and `original_url`. "
                "Both are permanent and cacheable; see [3.3](#33-get-pidname-public-files).")
    w("**Fields in every file object**")
    w()
    w("| Field | Meaning |")
    w("|---|---|")
    w("| `id` | 32-hex file id (UUIDv4 without hyphens). Also the stored file name. |")
    w("| `visibility` | `public` or `private` |")
    w("| `path` | The folder you chose |")
    w("| `name`, `content_type`, `size`, `sha256` | Original name (sanitised), detected type, bytes, SHA-256 of the content |")
    w("| `kind` | `image`, `video` or `other` (by content) |")
    w("| `thumbnail` | `none` (no thumbnails for this file), `pending`, `ready`, `failed` |")
    w("| `created_at` | Unix seconds |")
    w()

    # validation errors on upload
    r = upload(A, "a/b/c/d", "1", "x.txt", b"x", "text/plain")
    sample("Upload errors: path deeper than 3 levels", "What a client sees when the folder rule is broken.",
           'curl -H "Authorization: Bearer $KEY" -F path=a/b/c/d -F file=@x.txt $API/v1/files', fmt_resp(r), level=4)

    w("### 1.2 `GET /v1/files/{id}`: metadata")
    w()
    r = requests.get(f"{A}/v1/files/{img['id']}", headers=AUTH)
    sample("Get one file", "Check a file's size, type or thumbnail status before showing it.",
           f'curl -H "Authorization: Bearer $KEY" $API/v1/files/{img["id"]}', fmt_resp(r), level=4)
    r = requests.get(f"{A}/v1/files/{'0'*32}", headers=AUTH)
    sample("Unknown id", "", f'curl -H "Authorization: Bearer $KEY" $API/v1/files/{"0"*32}', fmt_resp(r), level=4)

    w("### 1.3 `GET /v1/files?path=…`: list a folder")
    w()
    w("Query parameters: `path` (required), `private` (`1` default / `0`), `recursive` (`true`/`false`, default `false`), "
      "`limit` (1–10000, default 1000).")
    w()
    upload(A, "hr/photos", "1", "beach.png", PNG, "image/png")
    r = requests.get(f"{A}/v1/files", headers=AUTH, params={"path": "hr/photos/2026", "private": "1"})
    sample("Direct children only (default)", "Show the contents of one folder.",
           'curl -H "Authorization: Bearer $KEY" "$API/v1/files?path=hr/photos/2026&private=1"', fmt_resp(r), level=4)
    r = requests.get(f"{A}/v1/files", headers=AUTH, params={"path": "hr/photos", "private": "1", "recursive": "true"})
    assert len(r.json()) == 2, r.text
    sample("Recursive", "Everything below a folder, including sub-folders: `beach.png` lives in `hr/photos`, `team.png` in `hr/photos/2026`.",
           'curl -H "Authorization: Bearer $KEY" "$API/v1/files?path=hr/photos&private=1&recursive=true"',
           fmt_resp(r), level=4)

    w("### 1.4 `DELETE /v1/files/{id}`")
    w()
    tmp = upload(A, "tmp", "1", "old.png", PNG, "image/png").json()
    r = requests.delete(f"{A}/v1/files/{tmp['id']}", headers=AUTH)
    sample("Delete", "Remove a file when the record that owns it is deleted. The original and every thumbnail are removed, "
           "and all links to it stop working at once.",
           f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/{tmp["id"]}', fmt_resp(r), level=4)
    r = requests.delete(f"{A}/v1/files/{tmp['id']}", headers=AUTH)
    sample("Deleting twice", "", f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/{tmp["id"]}', fmt_resp(r), level=4)

    w("### 1.5 `POST /v1/files/{id}/thumbnails`: re-render")
    w()
    r = requests.post(f"{A}/v1/files/{img['id']}/thumbnails", headers=AUTH)
    sample("Re-render", "After changing thumbnail settings, or to retry a render that failed (`thumbnail: \"failed\"`). "
           "Deletes the existing thumbnails and renders the default size again.",
           f'curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/{img["id"]}/thumbnails', fmt_resp(r), level=4)
    r = requests.post(f"{A}/v1/files/{pdf['id']}/thumbnails", headers=AUTH)
    sample("File without thumbnails", "", f'curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/{pdf["id"]}/thumbnails', fmt_resp(r), level=4)

    # =========================== 2. LINKS ===================================================
    w("## 2. Temporary links")
    w()
    w("### 2.1 `POST /v1/files/{id}/links`")
    w()
    w("Body (JSON, every field optional; an empty body is fine):")
    w()
    w("| Field | Default | Meaning |")
    w("|---|---|---|")
    w("| `ttl_secs` | `link.default_ttl_secs` (300) | Lifetime of an unused link. Maximum `link.max_ttl_secs` (86400). |")
    w("| `one_time` | `link.one_time` (true) | `true` = single use (see below), `false` = reusable until it expires. Answered with `400` if the server forbids overrides (`link.allow_override = false`) and you ask for something other than its default. |")
    w("| `variant` | `thumbnail` for images/videos, otherwise `original` | `\"original\"` to get the real file. **Images and videos give a thumbnail unless you ask for the original.** |")
    w("| `size` | `thumbnail.default_size` (`md`) | Thumbnail size name (`sm`/`md`/`lg` by default). Only configured names are accepted. Not allowed with `original`. |")
    w("| `disposition` | `inline` for thumbnails, `attachment` for originals | Show in the browser or force a download. Only safe types (raster images, video, audio, PDF, plain text) are ever shown inline; everything else is forced to `attachment`. |")
    w()
    w("**One-time:** with `link.one_time_mode = \"bound\"` (default) the first client to open the link (IP + browser) "
      "owns it and may re-request it for resume until `resume_window_secs`; anyone else gets `404`. "
      "With `\"strict\"` the link dies after the first request. `HEAD` never uses a link up.")
    w()
    r = requests.post(f"{A}/v1/files/{pdf['id']}/links", headers=AUTH, json={"ttl_secs": 60})
    pdf_link = r.json()
    sample("Document, 60 seconds", "A \"Download payslip\" button: check permission in your app, then mint a link and redirect to it.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"ttl_secs":60}}\' $API/v1/files/{pdf["id"]}/links',
           fmt_resp(r), level=4)

    r = requests.post(f"{A}/v1/files/{img['id']}/links", headers=AUTH, json={})
    sample("Image, no options: you get the THUMBNAIL", "Show a preview or avatar. Cheap to serve and strips EXIF/GPS metadata.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{}}\' $API/v1/files/{img["id"]}/links', fmt_resp(r), level=4)

    r = requests.post(f"{A}/v1/files/{img['id']}/links", headers=AUTH, json={"variant": "original", "one_time": False, "ttl_secs": 600})
    orig_link = r.json()
    sample("Image, original, reusable for 10 minutes", "A \"Download original\" button, or a full-size image that may be reloaded.",
           f'curl -H "Authorization: Bearer $KEY" \\\n  -d \'{{"variant":"original","one_time":false,"ttl_secs":600}}\' $API/v1/files/{img["id"]}/links',
           fmt_resp(r), level=4)

    r = requests.post(f"{A}/v1/files/{img['id']}/links", headers=AUTH, json={"size": "sm"})
    sample("Other thumbnail size", "A small icon in a list. Rendered on first request, then cached.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"size":"sm"}}\' $API/v1/files/{img["id"]}/links', fmt_resp(r), level=4)

    r = requests.post(f"{A}/v1/files/{img['id']}/links", headers=AUTH, json={"size": "huge"})
    sample("Errors: size that is not configured", "", f'curl -H "Authorization: Bearer $KEY" -d \'{{"size":"huge"}}\' $API/v1/files/{img["id"]}/links', fmt_resp(r), level=4)
    r = requests.post(f"{A}/v1/files/{pdf['id']}/links", headers=AUTH, json={"variant": "thumbnail"})
    sample("Errors: thumbnail of a file that has none", "", f'curl -H "Authorization: Bearer $KEY" -d \'{{"variant":"thumbnail"}}\' $API/v1/files/{pdf["id"]}/links', fmt_resp(r), level=4)
    r = requests.post(f"{A}/v1/files/{pdf['id']}/links", headers=AUTH, json={"ttl_secs": 999999})
    sample("Errors: TTL above the maximum", "", f'curl -H "Authorization: Bearer $KEY" -d \'{{"ttl_secs":999999}}\' $API/v1/files/{pdf["id"]}/links', fmt_resp(r), level=4)

    html = upload(A, "uploads", "1", "page.html", b"<script>alert(1)</script>", "text/html").json()
    lh2 = requests.post(f"{A}/v1/files/{html['id']}/links", headers=AUTH, json={"disposition": "inline"}).json()
    r = requests.get(A + rel(lh2["url"]), headers={"X-Real-IP": "203.0.113.7"})
    sample("Asking to display an HTML file inline: refused", "Security check. Uploaded HTML/SVG/XML is never rendered in the browser, even if a link asks for `inline`; it always downloads.",
           f'curl -H "Authorization: Bearer $KEY" -d \'{{"disposition":"inline"}}\' $API/v1/files/{html["id"]}/links\ncurl -i <the returned url>',
           fmt_resp(r, headers=["content-type", "content-disposition", "x-accel-redirect", "cache-control"]), level=4,
           note="The response also carries `x-content-type-options: nosniff` and `content-security-policy: default-src 'none'; sandbox`.")

    w("### 2.2 `DELETE /v1/links/{token}`: revoke")
    w()
    tok = lambda u: u.split("/d/")[1].split("/")[0]
    r = requests.delete(f"{A}/v1/links/{tok(orig_link['url'])}", headers=AUTH)
    sample("Revoke", "The user lost access, or you issued a link by mistake. The token is the part after `/d/` in the URL.",
           f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/links/{tok(orig_link["url"])}', fmt_resp(r), level=4)
    r = requests.delete(f"{A}/v1/links/{tok(orig_link['url'])}", headers=AUTH)
    sample("Revoking an unknown or already revoked link", "", f'curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/links/{tok(orig_link["url"])}', fmt_resp(r), level=4)

    # =========================== 3. DELIVERY ================================================
    w("## 3. Downloading (no API key)")
    w()
    w("### 3.1 `GET /d/{token}[/{name}]`: temporary link")
    w()
    w("Give this URL to the user. The trailing file name is cosmetic (so `wget`/`curl -O` save a sensible name) and ignored. "
      "**Every failure is the same `404`**: unknown, expired, already used, opened by a different client, or the file was deleted.")
    w()
    r = requests.get(rel(pdf_link["url"]).join([A, ""]), headers={"X-Real-IP": "203.0.113.7", "User-Agent": "browser-1"})
    sample("What the app returns to Nginx (production)",
           "In production the app authorises the request and answers with an empty body and an `X-Accel-Redirect` header. "
           "**Nginx removes that header and sends the file itself** (sendfile, Range, resume).",
           f'curl -i {pdf_link["url"]}', fmt_resp(r), level=4,
           note="This is the app's raw answer. A real client never sees `x-accel-redirect`.")

    # direct view
    pb = upload(B, "hr/payslips/2026", "1", "payslip-nov.pdf", PDF, "application/pdf").json()
    lb = requests.post(f"{B}/v1/files/{pb['id']}/links", headers=AUTH, json={"one_time": False}).json()
    urlb = B + rel(lb["url"])
    r = requests.get(urlb, headers={"User-Agent": "browser-1"})
    sample("What the client receives (file served)", "The final response after Nginx (or, in development mode, the app itself) sends the bytes.",
           f'curl -i {lb["url"]}', fmt_resp(r, trim_binary=False, body_override="<binary file content>"), level=4,
           note="Captured in development (`direct`) mode. Behind Nginx the headers are the same plus the ones Nginx adds for static files, typically `etag` and `last-modified`.")
    r = requests.get(urlb, headers={"User-Agent": "browser-1", "Range": "bytes=0-7"})
    sample("Resume / partial download", "Continue a broken download (`curl -C -`), or seek in a video. Works with any Range request.",
           f'curl -i -H "Range: bytes=0-7" {lb["url"]}', fmt_resp(r, body_override=r.text), level=4)

    # one-time semantics on B (bound)
    lb1 = requests.post(f"{B}/v1/files/{pb['id']}/links", headers=AUTH, json={"one_time": True}).json()
    u1 = B + rel(lb1["url"])
    requests.get(u1, headers={"X-Real-IP": "203.0.113.7", "User-Agent": "browser-1"})
    r = requests.get(u1, headers={"X-Real-IP": "198.51.100.9", "User-Agent": "someone-else"})
    sample("One-time link opened by a second client", "A forwarded link does not work for anyone but the first person who opened it.",
           f'curl -i {lb1["url"]}      # from a different IP / browser', fmt_resp(r), level=4)

    w("### 3.2 `HEAD /d/{token}`")
    w()
    lh = requests.post(f"{B}/v1/files/{pb['id']}/links", headers=AUTH, json={"one_time": True}).json()
    uh = B + rel(lh["url"])
    r = requests.head(uh, headers={"User-Agent": "scanner"})
    sample("Check without using the link up", "Link previews and virus scanners often send HEAD first. HEAD never consumes a one-time link.",
           f'curl -I {lh["url"]}', fmt_resp(r, body_override=""), level=4)
    r = requests.get(uh, headers={"User-Agent": "real-user"})
    w(f"The real user's GET afterwards still works (`{r.status_code}`).")
    w()

    w("### 3.3 `GET /p/{id}[/{name}]`: public files")
    w()
    w("Permanent, cacheable URL for files uploaded with `private=0`. A private id returns `404`. "
      "Images/videos return a thumbnail by default.")
    w()
    w("| Query | Effect |")
    w("|---|---|")
    w("| *(none)* | Thumbnail (default size) for images/videos; the file itself for other types |")
    w("| `size=sm` | Another configured thumbnail size |")
    w("| `original=1` | The original file (add `inline=1` to display it in the browser) |")
    w()
    pu = pub["id"]
    r = requests.get(f"{A}/p/{pu}/logo.png", headers={"X-Real-IP": "203.0.113.7"})
    sample("Public image: thumbnail by default", "Product pictures on a website. Cached for an hour.",
           f'curl -i {pub["public_url"]}', fmt_resp(r), level=4,
           note="Shown with the app's raw answer (`x-accel-redirect`); Nginx turns it into the image bytes.")
    r = requests.get(f"{A}/p/{pu}/logo.png?original=1", headers={"X-Real-IP": "203.0.113.7"})
    sample("Public image: original", "", f'curl -i "{pub["original_url"]}"', fmt_resp(r), level=4)
    r = requests.get(f"{A}/p/{img['id']}", headers={"X-Real-IP": "203.0.113.7"})
    sample("Private file on the public route", "Private files look exactly like missing files.", f'curl -i {BASE}/p/{img["id"]}', fmt_resp(r), level=4)

    # =========================== 4. TUS ====================================================
    w("## 4. Resumable (chunked) uploads: tus 1.0")
    w()
    w("For large files or unreliable networks. This is the standard [tus](https://tus.io/protocols/resumable-upload) "
      "protocol, so Uppy, tus-js-client, tus-py-client and TUSKit work unchanged. Every request except `OPTIONS` "
      "needs `Tus-Resumable: 1.0.0` and your API key. When the last byte arrives, the file is verified and stored, "
      "and the response carries `Crate-File-Id`.")
    w()
    w("`Upload-Metadata` is a comma-separated list of `key base64(value)` pairs:")
    w()
    w("| Key | Required | Meaning |")
    w("|---|---|---|")
    w("| `path` | yes | Same rules as the multipart upload |")
    w("| `private` | no | `0` / `1` (default `1`) |")
    w("| `filename`, `filetype` | no | Original name and content type (the type is re-detected from the bytes for images/videos) |")
    w("| `sha256` | no | Hex SHA-256 of the whole file. If it does not match, the upload is discarded (`409`). |")
    w()
    r = requests.options(f"{A}/v1/uploads")
    sample("4.1 `OPTIONS /v1/uploads`", "A client asks what the server supports (no key needed).",
           'curl -i -X OPTIONS $API/v1/uploads', fmt_resp(r, body_override=""), level=3)

    data = bytes(range(256)) * 400                                       # 102,400 bytes
    md = ",".join(f"{k} {base64.b64encode(v.encode()).decode()}" for k, v in
                  {"path": "videos/raw", "private": "1", "filename": "clip.bin", "filetype": "application/octet-stream",
                   "sha256": hashlib.sha256(data).hexdigest()}.items())
    TUS = {**AUTH, "Tus-Resumable": "1.0.0"}
    r = requests.post(f"{A}/v1/uploads", headers={**TUS, "Upload-Length": str(len(data)), "Upload-Metadata": md})
    loc = r.headers["location"]; up = "/v1/uploads/" + loc.rsplit("/", 1)[1]
    sample("4.2 `POST /v1/uploads`: create", "Start a 100 KB upload. The server answers with the upload URL.",
           f'curl -i -X POST -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \\\n  -H "Upload-Length: {len(data)}" \\\n  -H "Upload-Metadata: {md}" \\\n  $API/v1/uploads',
           fmt_resp(r, body_override=""), level=3,
           note="Decoded metadata: `path=videos/raw`, `private=1`, `filename=clip.bin`, `filetype=application/octet-stream`, `sha256=<hash of the file>`.")

    def patch(off, chunk):
        return requests.patch(A + up, data=chunk, headers={**TUS, "Upload-Offset": str(off), "Content-Type": "application/offset+octet-stream"})
    r = patch(0, data[:40000])
    mark = len(OUT)
    sample("4.4 `PATCH /v1/uploads/{id}`: send a chunk", "Send the first 40,000 bytes. Repeat with the new offset until done.",
           f'curl -i -X PATCH -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \\\n  -H "Upload-Offset: 0" -H "Content-Type: application/offset+octet-stream" \\\n  --data-binary @chunk1 $API{up}',
           fmt_resp(r, body_override=""), level=3)
    parked = OUT[mark:]; del OUT[mark:]
    r = requests.head(A + up, headers=TUS)
    sample("4.3 `HEAD /v1/uploads/{id}`: where do I resume?", "After a dropped connection, ask the server how much it already has, then continue from `Upload-Offset`.",
           f'curl -I -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API{up}', fmt_resp(r, body_override=""), level=3)
    OUT.extend(parked)
    r = patch(5, data[5:10])
    sample("Wrong offset", "A chunk that does not start where the server expects is refused; use HEAD to resynchronise.",
           f'curl -i -X PATCH ... -H "Upload-Offset: 5" $API{up}', fmt_resp(r), level=4)
    r = patch(40000, data[40000:])
    sample("Final chunk", "The upload completes; `Crate-File-Id` is the file id to store.",
           f'curl -i -X PATCH ... -H "Upload-Offset: 40000" --data-binary @chunk2 $API{up}', fmt_resp(r, body_override=""), level=4)
    fid = r.headers["crate-file-id"]
    r = requests.get(f"{A}/v1/files/{fid}", headers=AUTH)
    sample("The finished file", "It is an ordinary file now.", f'curl -H "Authorization: Bearer $KEY" $API/v1/files/{fid}', fmt_resp(r), level=4)

    r = requests.post(f"{A}/v1/uploads", headers={**TUS, "Upload-Length": "1000", "Upload-Metadata": f"path {base64.b64encode(b'tmp').decode()}"})
    up2 = "/v1/uploads/" + r.headers["location"].rsplit("/", 1)[1]
    r = requests.delete(A + up2, headers=TUS)
    sample("4.5 `DELETE /v1/uploads/{id}`: abort", "The user cancelled. Frees the partial file.",
           f'curl -i -X DELETE -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API{up2}', fmt_resp(r, body_override=""), level=3)
    r = requests.post(f"{A}/v1/uploads", headers={**AUTH, "Upload-Length": "10"})
    sample("Missing `Tus-Resumable` header", "", 'curl -i -X POST -H "Authorization: Bearer $KEY" -H "Upload-Length: 10" $API/v1/uploads', fmt_resp(r), level=4)

    # =========================== 5. HEALTH =================================================
    w("## 5. Health")
    w()
    r = requests.get(f"{A}/healthz")
    sample("5.1 `GET /healthz`", "Liveness probe for monitoring; it also pings the link store. "
           "(The shipped Nginx config only lets `localhost` call this route.)", f'curl -i http://127.0.0.1:8088/healthz', fmt_resp(r, headers=["content-type"], body_override=r.text), level=3)

    # =========================== 6. ERRORS =================================================
    w("## 6. Errors")
    w()
    w("| Status | Meaning | Typical cause |")
    w("|---|---|---|")
    w("| 400 | Bad request | Invalid path/field, size not configured, thumbnail asked for a file that has none |")
    w("| 401 | Unauthorized | Missing or wrong API key (`Authorization: Bearer <key>`) |")
    w("| 403 | Forbidden | The client's IP is not in the allowlist for this API class |")
    w("| 404 | Not found | Unknown id/link, expired or used link, private file on `/p/` |")
    w("| 409 | Conflict | Thumbnail could not be made; tus offset mismatch; checksum mismatch |")
    w("| 413 | Payload too large | File above `upload.max_file_size`, or JSON body above 16 KB |")
    w("| 415 | Unsupported media type | tus `PATCH` without `Content-Type: application/offset+octet-stream` |")
    w("| 423 | Locked | Two requests are writing to the same tus upload |")
    w("| 429 | Too many requests | Per-IP rate limit; wait `Retry-After` seconds |")
    w("| 503 | Unavailable | Link store (Valkey/Redis) down, or too many unfinished uploads. Retry later. |")
    w("| 507 | Insufficient storage | Free disk would drop below `upload.min_free_bytes` |")
    w()
    w("Examples of the most common errors:")
    w()
    r = requests.get(f"{A}/v1/files", params={"path": "x"})
    sample("401: no key", "", 'curl -i "$API/v1/files?path=x"', fmt_resp(r), level=4)
    r = requests.get(f"{C}/v1/files", params={"path": "x"}, headers={**AUTH, "X-Real-IP": "203.0.113.9"})
    sample("403: client not in `ip_allowlist.upload`", "", '# server configured with  ip_allowlist.upload = ["10.0.0.0/8"]\ncurl -i -H "Authorization: Bearer $KEY" "$API/v1/files?path=x"   # from 203.0.113.9', fmt_resp(r), level=4)
    requests.get(f"{D}/v1/files", params={"path": "x"}, headers={**AUTH, "X-Real-IP": "203.0.113.9"})
    r = requests.get(f"{D}/v1/files", params={"path": "x"}, headers={**AUTH, "X-Real-IP": "203.0.113.9"})
    sample("429: rate limit", "", '# server configured with  rate_limit.upload = { per_second = 0.1, burst = 1 }\ncurl -i -H "Authorization: Bearer $KEY" "$API/v1/files?path=x"   # second request', fmt_resp(r), level=4)
    r = upload(E, "x", "1", "big.bin", b"x" * 500, "application/octet-stream")
    sample("413: file too large", "", '# server configured with  upload.max_file_size = 100\ncurl -i -H "Authorization: Bearer $KEY" -F path=x -F file=@big.bin $API/v1/files', fmt_resp(r), level=4)
    r = upload(F, "x", "1", "a.txt", b"x", "text/plain")
    sample("507: disk almost full", "", '# server configured with  upload.min_free_bytes larger than the free space (e.g. 9000000000000000000)\ncurl -i -H "Authorization: Bearer $KEY" -F path=x -F file=@a.txt $API/v1/files', fmt_resp(r), level=4)

    if G:
        fg = upload(G, "x", "1", "a.pdf", PDF, "application/pdf").json()
        priv.terminate(); priv.wait(); time.sleep(0.5)
        r = requests.post(f"{G}/v1/files/{fg['id']}/links", headers=AUTH, json={})
        sample("503: link store down", "Downloads and link creation fail closed and recover by themselves when Valkey is back.",
               f'curl -i -H "Authorization: Bearer $KEY" -d \'{{}}\' $API/v1/files/{fg["id"]}/links', fmt_resp(r), level=4)

    open(f"{REPO}/docs/API.md", "w").write("\n".join(OUT) + "\n")
    stop_all()


try:
    main()
finally:
    stop_all()
    for d in tmpdirs:
        subprocess.run(["rm", "-rf", d])
