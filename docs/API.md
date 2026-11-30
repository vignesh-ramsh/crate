# crate-vault API reference

Every sample below is a **real request and response** captured from a running server by a script, not written by hand. Ids, tokens and timestamps differ on every run; the shapes do not.

* Base URL in the samples: `https://files.example.com` (your `public_base_url`).
* **Management API** (`/v1/...`): needs `Authorization: Bearer <api key>`. Call it from your backend only.
* **Delivery** (`/d/...`, `/p/...`): no key. `/d/` needs a temporary link, `/p/` only works for public files.
* Errors are JSON: `{"error": "message"}`. See [section 6](#6-errors).
* Shell samples assume `KEY` holds your API key and `API=https://files.example.com`.

## Index

| # | Method and path | Auth | Purpose |
|---|---|---|---|
| 1.1 | `POST /v1/files` | key | Upload a file (multipart) |
| 1.2 | `GET /v1/files/{id}` | key | Get a file's metadata |
| 1.3 | `GET /v1/files?path=…` | key | List a folder |
| 1.4 | `DELETE /v1/files/{id}` | key | Delete a file and its thumbnails |
| 1.5 | `POST /v1/files/{id}/thumbnails` | key | Re-render thumbnails |
| 2.1 | `POST /v1/files/{id}/links` | key | Create a temporary download link |
| 2.2 | `DELETE /v1/links/{token}` | key | Revoke a link |
| 3.1 | `GET /d/{token}[/{name}]` | link | Download through a temporary link |
| 3.2 | `HEAD /d/{token}` | link | Check a link without using it up |
| 3.3 | `GET /p/{id}[/{name}]` | none | Permanent URL of a public file |
| 4.1 | `OPTIONS /v1/uploads` | none | Resumable upload: discover capabilities |
| 4.2 | `POST /v1/uploads` | key | Resumable upload: create |
| 4.3 | `HEAD /v1/uploads/{id}` | key | Resumable upload: where do I resume? |
| 4.4 | `PATCH /v1/uploads/{id}` | key | Resumable upload: send a chunk |
| 4.5 | `DELETE /v1/uploads/{id}` | key | Resumable upload: abort |
| 5.1 | `GET /healthz` | none | Liveness (includes the link store) |

## 1. Files

### 1.1 `POST /v1/files`: upload

Multipart form with three fields:

| Field | Required | Meaning |
|---|---|---|
| `path` | yes | Folder, at most 3 levels, each `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Created if missing. |
| `private` | no | `1` (default) = private, `0` = public. |
| `file` | yes | The file. Streamed to disk; its type is detected from the content, not from what the client claims. |

The response contains the **file id**. Store it in your own database; it is the only thing you need.

#### Private document

**Use case:** Store a payslip that only authorised users may download.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -F path=hr/payslips/2026 -F private=1 \
  -F "file=@payslip-nov.pdf" $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 292

{
  "id": "48c5f641734547149554bf8d4755c034",
  "visibility": "private",
  "path": "hr/payslips/2026",
  "name": "payslip-nov.pdf",
  "content_type": "application/pdf",
  "size": 45,
  "sha256": "fe9a7d44f4318fec2635607dcacc6755fafe3b997406abe640db9cec5f28ab08",
  "created_at": 1796032402,
  "kind": "other",
  "thumbnail": "none"
}
```

`kind` is `other` (not an image or video), so `thumbnail` is `none` and links serve the original.

#### Private image (the client's wrong content type is ignored)

**Use case:** Store a photo. The server detects the real type from the bytes and starts a thumbnail in the background.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -F path=hr/photos/2026 -F private=1 \
  -F "file=@team.png;type=text/html" $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 281

{
  "id": "9fe5afc5dc8a4e7196fdfa09ffcae19b",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "team.png",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796032402,
  "kind": "image",
  "thumbnail": "pending"
}
```

`thumbnail` is `pending` here and becomes `ready` once the default size is rendered (usually well under a second).

#### Public file

**Use case:** Store a logo or product picture that anyone may view through a permanent URL.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -F path=site/assets -F private=0 \
  -F "file=@logo.png" $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 460

{
  "id": "8bb45c005c454fd58a1d1b9be8c8f31e",
  "visibility": "public",
  "path": "site/assets",
  "name": "logo.png",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796032402,
  "kind": "image",
  "thumbnail": "pending",
  "public_url": "https://files.example.com/p/8bb45c005c454fd58a1d1b9be8c8f31e/logo.png",
  "original_url": "https://files.example.com/p/8bb45c005c454fd58a1d1b9be8c8f31e/logo.png?original=1"
}
```

Public files add `public_url` (thumbnail for images/videos) and `original_url`. Both are permanent and cacheable; see [3.3](#33-get-pidname-public-files).

**Fields in every file object**

| Field | Meaning |
|---|---|
| `id` | 32-hex file id (UUIDv4 without hyphens). Also the stored file name. |
| `visibility` | `public` or `private` |
| `path` | The folder you chose |
| `name`, `content_type`, `size`, `sha256` | Original name (sanitised), detected type, bytes, SHA-256 of the content |
| `kind` | `image`, `video` or `other` (by content) |
| `thumbnail` | `none` (no thumbnails for this file), `pending`, `ready`, `failed` |
| `created_at` | Unix seconds |

#### Upload errors: path deeper than 3 levels

**Use case:** What a client sees when the folder rule is broken.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -F path=a/b/c/d -F file=@x.txt $API/v1/files
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 46

{
  "error": "'path' may have at most 3 segments"
}
```

### 1.2 `GET /v1/files/{id}`: metadata

#### Get one file

**Use case:** Check a file's size, type or thumbnail status before showing it.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/9fe5afc5dc8a4e7196fdfa09ffcae19b
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 279

{
  "id": "9fe5afc5dc8a4e7196fdfa09ffcae19b",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "team.png",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796032402,
  "kind": "image",
  "thumbnail": "ready"
}
```

#### Unknown id

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/00000000000000000000000000000000
```

Response:
```http
HTTP/1.1 404 Not Found
content-type: application/json
cache-control: no-store
content-length: 21

{
  "error": "not found"
}
```

### 1.3 `GET /v1/files?path=…`: list a folder

Query parameters: `path` (required), `private` (`1` default / `0`), `recursive` (`true`/`false`, default `false`), `limit` (1–10000, default 1000).

#### Direct children only (default)

**Use case:** Show the contents of one folder.

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files?path=hr/photos/2026&private=1"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 281

[
  {
    "id": "9fe5afc5dc8a4e7196fdfa09ffcae19b",
    "visibility": "private",
    "path": "hr/photos/2026",
    "name": "team.png",
    "content_type": "image/png",
    "size": 211,
    "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
    "created_at": 1796032402,
    "kind": "image",
    "thumbnail": "ready"
  }
]
```

#### Recursive

**Use case:** Everything below a folder, including sub-folders: `beach.png` lives in `hr/photos`, `team.png` in `hr/photos/2026`.

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files?path=hr/photos&private=1&recursive=true"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 559

[
  {
    "id": "9fe5afc5dc8a4e7196fdfa09ffcae19b",
    "visibility": "private",
    "path": "hr/photos/2026",
    "name": "team.png",
    "content_type": "image/png",
    "size": 211,
    "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
    "created_at": 1796032402,
    "kind": "image",
    "thumbnail": "ready"
  },
  {
    "id": "3de02522fa034ed79967433baaae0969",
    "visibility": "private",
    "path": "hr/photos",
    "name": "beach.png",
    "content_type": "image/png",
    "size": 211,
    "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
    "created_at": 1796032402,
    "kind": "image",
    "thumbnail": "pending"
  }
]
```

### 1.4 `DELETE /v1/files/{id}`

#### Delete

**Use case:** Remove a file when the record that owns it is deleted. The original and every thumbnail are removed, and all links to it stop working at once.

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/cdcc6f0ec8b0484ca6eade177f9c2f65
```

Response:
```http
HTTP/1.1 204 No Content
```

#### Deleting twice

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/cdcc6f0ec8b0484ca6eade177f9c2f65
```

Response:
```http
HTTP/1.1 404 Not Found
content-type: application/json
cache-control: no-store
content-length: 21

{
  "error": "not found"
}
```

### 1.5 `POST /v1/files/{id}/thumbnails`: re-render

#### Re-render

**Use case:** After changing thumbnail settings, or to retry a render that failed (`thumbnail: "failed"`). Deletes the existing thumbnails and renders the default size again.

Request:
```bash
curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/9fe5afc5dc8a4e7196fdfa09ffcae19b/thumbnails
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 279

{
  "id": "9fe5afc5dc8a4e7196fdfa09ffcae19b",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "team.png",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796032402,
  "kind": "image",
  "thumbnail": "ready"
}
```

#### File without thumbnails

Request:
```bash
curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/48c5f641734547149554bf8d4755c034/thumbnails
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 39

{
  "error": "this file has no thumbnails"
}
```

## 2. Temporary links

### 2.1 `POST /v1/files/{id}/links`

Body (JSON, every field optional; an empty body is fine):

| Field | Default | Meaning |
|---|---|---|
| `ttl_secs` | `link.default_ttl_secs` (300) | Lifetime of an unused link. Maximum `link.max_ttl_secs` (86400). |
| `one_time` | `link.one_time` (true) | `true` = single use (see below), `false` = reusable until it expires. Answered with `400` if the server forbids overrides (`link.allow_override = false`) and you ask for something other than its default. |
| `variant` | `thumbnail` for images/videos, otherwise `original` | `"original"` to get the real file. **Images and videos give a thumbnail unless you ask for the original.** |
| `size` | `thumbnail.default_size` (`md`) | Thumbnail size name (`sm`/`md`/`lg` by default). Only configured names are accepted. Not allowed with `original`. |
| `disposition` | `inline` for thumbnails, `attachment` for originals | Show in the browser or force a download. Only safe types (raster images, video, audio, PDF, plain text) are ever shown inline; everything else is forced to `attachment`. |

**One-time:** with `link.one_time_mode = "bound"` (default) the first client to open the link (IP + browser) owns it and may re-request it for resume until `resume_window_secs`; anyone else gets `404`. With `"strict"` the link dies after the first request. `HEAD` never uses a link up.

#### Document, 60 seconds

**Use case:** A "Download payslip" button: check permission in your app, then mint a link and redirect to it.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":60}' $API/v1/files/48c5f641734547149554bf8d4755c034/links
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 172

{
  "url": "https://files.example.com/d/72ZUkrytdtZGZijFmk6rSJjGGAK8LumWJ3igtC7Z9RU/payslip-nov.pdf",
  "expires_at": 1796032462,
  "ttl_secs": 60,
  "one_time": true,
  "variant": "original"
}
```

#### Image, no options: you get the THUMBNAIL

**Use case:** Show a preview or avatar. Cheap to serve and strips EXIF/GPS metadata.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{}' $API/v1/files/9fe5afc5dc8a4e7196fdfa09ffcae19b/links
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 179

{
  "url": "https://files.example.com/d/QKwVvAJ7mkQZ70oLLzj2__XLwFB1f3WnnAIiJCojDTs/team.png",
  "expires_at": 1796032702,
  "ttl_secs": 300,
  "one_time": true,
  "variant": "thumbnail",
  "size": "md"
}
```

#### Image, original, reusable for 10 minutes

**Use case:** A "Download original" button, or a full-size image that may be reloaded.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -d '{"variant":"original","one_time":false,"ttl_secs":600}' $API/v1/files/9fe5afc5dc8a4e7196fdfa09ffcae19b/links
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 167

{
  "url": "https://files.example.com/d/r_9_9GaD9siWTcJ0uNptU5KKP6e7xlOzh25UJ_yL_Zk/team.png",
  "expires_at": 1796033002,
  "ttl_secs": 600,
  "one_time": false,
  "variant": "original"
}
```

#### Other thumbnail size

**Use case:** A small icon in a list. Rendered on first request, then cached.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"size":"sm"}' $API/v1/files/9fe5afc5dc8a4e7196fdfa09ffcae19b/links
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 179

{
  "url": "https://files.example.com/d/uEyOcnUEe2CCc0nLkl4dj56gpyysZrYDem3aEMStpcI/team.png",
  "expires_at": 1796032702,
  "ttl_secs": 300,
  "one_time": true,
  "variant": "thumbnail",
  "size": "sm"
}
```

#### Errors: size that is not configured

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"size":"huge"}' $API/v1/files/9fe5afc5dc8a4e7196fdfa09ffcae19b/links
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 47

{
  "error": "unknown size, available: lg, md, sm"
}
```

#### Errors: thumbnail of a file that has none

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"variant":"thumbnail"}' $API/v1/files/48c5f641734547149554bf8d4755c034/links
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 61

{
  "error": "this file has no thumbnails; use variant=original"
}
```

#### Errors: TTL above the maximum

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":999999}' $API/v1/files/48c5f641734547149554bf8d4755c034/links
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 41

{
  "error": "ttl_secs must be in 1..=86400"
}
```

#### Asking to display an HTML file inline: refused

**Use case:** Security check. Uploaded HTML/SVG/XML is never rendered in the browser, even if a link asks for `inline`; it always downloads.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"disposition":"inline"}' $API/v1/files/28384b8b86d4445590c0c419119c1e40/links
curl -i <the returned url>
```

Response:
```http
HTTP/1.1 200 OK
content-type: text/html
content-disposition: attachment; filename="page.html"; filename*=UTF-8''page.html
x-accel-redirect: /_vault/private/uploads/28/28384b8b86d4445590c0c419119c1e40
cache-control: private, no-store
```

The response also carries `x-content-type-options: nosniff` and `content-security-policy: default-src 'none'; sandbox`.

### 2.2 `DELETE /v1/links/{token}`: revoke

#### Revoke

**Use case:** The user lost access, or you issued a link by mistake. The token is the part after `/d/` in the URL.

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/links/r_9_9GaD9siWTcJ0uNptU5KKP6e7xlOzh25UJ_yL_Zk
```

Response:
```http
HTTP/1.1 204 No Content
```

#### Revoking an unknown or already revoked link

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/links/r_9_9GaD9siWTcJ0uNptU5KKP6e7xlOzh25UJ_yL_Zk
```

Response:
```http
HTTP/1.1 404 Not Found
content-type: application/json
cache-control: no-store
content-length: 21

{
  "error": "not found"
}
```

## 3. Downloading (no API key)

### 3.1 `GET /d/{token}[/{name}]`: temporary link

Give this URL to the user. The trailing file name is cosmetic (so `wget`/`curl -O` save a sensible name) and ignored. **Every failure is the same `404`**: unknown, expired, already used, opened by a different client, or the file was deleted.

#### What the app returns to Nginx (production)

**Use case:** In production the app authorises the request and answers with an empty body and an `X-Accel-Redirect` header. **Nginx removes that header and sends the file itself** (sendfile, Range, resume).

Request:
```bash
curl -i https://files.example.com/d/72ZUkrytdtZGZijFmk6rSJjGGAK8LumWJ3igtC7Z9RU/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/pdf
content-disposition: attachment; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
x-accel-redirect: /_vault/private/hr/payslips/2026/48/48c5f641734547149554bf8d4755c034
cache-control: private, no-store
content-length: 0
```

This is the app's raw answer. A real client never sees `x-accel-redirect`.

#### What the client receives (file served)

**Use case:** The final response after Nginx (or, in development mode, the app itself) sends the bytes.

Request:
```bash
curl -i https://files.example.com/d/lO14SalSb7X-3WDe5WggraJ-HvEYOpQSt92cBtDMmeY/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/pdf
content-disposition: attachment; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
cache-control: private, no-store
content-length: 45
accept-ranges: bytes

<binary file content>
```

Captured in development (`direct`) mode. Behind Nginx the headers are the same plus the ones Nginx adds for static files, typically `etag` and `last-modified`.

#### Resume / partial download

**Use case:** Continue a broken download (`curl -C -`), or seek in a video. Works with any Range request.

Request:
```bash
curl -i -H "Range: bytes=0-7" https://files.example.com/d/lO14SalSb7X-3WDe5WggraJ-HvEYOpQSt92cBtDMmeY/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 206 Partial Content
content-type: application/pdf
content-disposition: attachment; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
cache-control: private, no-store
content-length: 8
content-range: bytes 0-7/45
accept-ranges: bytes

%PDF-1.7
```

#### One-time link opened by a second client

**Use case:** A forwarded link does not work for anyone but the first person who opened it.

Request:
```bash
curl -i https://files.example.com/d/IgNjiPqg0n-BsUpqLkvAthIvIEgnfQ1CtsBVaJ-h9mU/payslip-nov.pdf      # from a different IP / browser
```

Response:
```http
HTTP/1.1 404 Not Found
content-type: application/json
cache-control: no-store
content-length: 21

{
  "error": "not found"
}
```

### 3.2 `HEAD /d/{token}`

#### Check without using the link up

**Use case:** Link previews and virus scanners often send HEAD first. HEAD never consumes a one-time link.

Request:
```bash
curl -I https://files.example.com/d/WcWsKFm8dsMdbYcMdv2T5c-iAat0gi0y0QFveINL28M/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/pdf
content-disposition: attachment; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
cache-control: private, no-store
content-length: 45
accept-ranges: bytes
```

The real user's GET afterwards still works (`200`).

### 3.3 `GET /p/{id}[/{name}]`: public files

Permanent, cacheable URL for files uploaded with `private=0`. A private id returns `404`. Images/videos return a thumbnail by default.

| Query | Effect |
|---|---|
| *(none)* | Thumbnail (default size) for images/videos; the file itself for other types |
| `size=sm` | Another configured thumbnail size |
| `original=1` | The original file (add `inline=1` to display it in the browser) |

#### Public image: thumbnail by default

**Use case:** Product pictures on a website. Cached for an hour.

Request:
```bash
curl -i https://files.example.com/p/8bb45c005c454fd58a1d1b9be8c8f31e/logo.png
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/jpeg
content-disposition: inline; filename="logo_md.jpg"; filename*=UTF-8''logo_md.jpg
x-accel-redirect: /_vault/public/site/assets/8b/8bb45c005c454fd58a1d1b9be8c8f31e.md.jpg
cache-control: public, max-age=3600
content-length: 0
```

Shown with the app's raw answer (`x-accel-redirect`); Nginx turns it into the image bytes.

#### Public image: original

Request:
```bash
curl -i "https://files.example.com/p/8bb45c005c454fd58a1d1b9be8c8f31e/logo.png?original=1"
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/png
content-disposition: attachment; filename="logo.png"; filename*=UTF-8''logo.png
x-accel-redirect: /_vault/public/site/assets/8b/8bb45c005c454fd58a1d1b9be8c8f31e
cache-control: public, max-age=3600
content-length: 0
```

#### Private file on the public route

**Use case:** Private files look exactly like missing files.

Request:
```bash
curl -i https://files.example.com/p/9fe5afc5dc8a4e7196fdfa09ffcae19b
```

Response:
```http
HTTP/1.1 404 Not Found
content-type: application/json
cache-control: no-store
content-length: 21

{
  "error": "not found"
}
```

## 4. Resumable (chunked) uploads: tus 1.0

For large files or unreliable networks. This is the standard [tus](https://tus.io/protocols/resumable-upload) protocol, so Uppy, tus-js-client, tus-py-client and TUSKit work unchanged. Every request except `OPTIONS` needs `Tus-Resumable: 1.0.0` and your API key. When the last byte arrives, the file is verified and stored, and the response carries `Crate-File-Id`.

`Upload-Metadata` is a comma-separated list of `key base64(value)` pairs:

| Key | Required | Meaning |
|---|---|---|
| `path` | yes | Same rules as the multipart upload |
| `private` | no | `0` / `1` (default `1`) |
| `filename`, `filetype` | no | Original name and content type (the type is re-detected from the bytes for images/videos) |
| `sha256` | no | Hex SHA-256 of the whole file. If it does not match, the upload is discarded (`409`). |

### 4.1 `OPTIONS /v1/uploads`

**Use case:** A client asks what the server supports (no key needed).

Request:
```bash
curl -i -X OPTIONS $API/v1/uploads
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
tus-version: 1.0.0
tus-extension: creation,termination,expiration
tus-max-size: 10737418240
```

### 4.2 `POST /v1/uploads`: create

**Use case:** Start a 100 KB upload. The server answers with the upload URL.

Request:
```bash
curl -i -X POST -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \
  -H "Upload-Length: 102400" \
  -H "Upload-Metadata: path dmlkZW9zL3Jhdw==,private MQ==,filename Y2xpcC5iaW4=,filetype YXBwbGljYXRpb24vb2N0ZXQtc3RyZWFt,sha256 Mjc3ODNlODc5NjNhNGVmYjY4MjliNTMxYzliYTU3YjQ0ZjQ1Nzk3ZjY3NzBiZDYzN2ZiZjBkODA3Y2JkYmFlMA==" \
  $API/v1/uploads
```

Response:
```http
HTTP/1.1 201 Created
location: https://files.example.com/v1/uploads/f4dbf46617a042e8a14e37c3a9931644
content-length: 0
tus-resumable: 1.0.0
upload-offset: 0
upload-expires: Tue, 01 Dec 2026 09:53:22 GMT
```

Decoded metadata: `path=videos/raw`, `private=1`, `filename=clip.bin`, `filetype=application/octet-stream`, `sha256=<hash of the file>`.

### 4.3 `HEAD /v1/uploads/{id}`: where do I resume?

**Use case:** After a dropped connection, ask the server how much it already has, then continue from `Upload-Offset`.

Request:
```bash
curl -I -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API/v1/uploads/f4dbf46617a042e8a14e37c3a9931644
```

Response:
```http
HTTP/1.1 200 OK
cache-control: no-store
content-length: 0
tus-resumable: 1.0.0
upload-offset: 40000
upload-length: 102400
upload-expires: Tue, 01 Dec 2026 09:53:22 GMT
```

### 4.4 `PATCH /v1/uploads/{id}`: send a chunk

**Use case:** Send the first 40,000 bytes. Repeat with the new offset until done.

Request:
```bash
curl -i -X PATCH -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \
  -H "Upload-Offset: 0" -H "Content-Type: application/offset+octet-stream" \
  --data-binary @chunk1 $API/v1/uploads/f4dbf46617a042e8a14e37c3a9931644
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
upload-offset: 40000
upload-expires: Tue, 01 Dec 2026 09:53:22 GMT
```

#### Wrong offset

**Use case:** A chunk that does not start where the server expects is refused; use HEAD to resynchronise.

Request:
```bash
curl -i -X PATCH ... -H "Upload-Offset: 5" $API/v1/uploads/f4dbf46617a042e8a14e37c3a9931644
```

Response:
```http
HTTP/1.1 409 Conflict
content-type: application/json
cache-control: no-store
content-length: 54
tus-resumable: 1.0.0
tus-version: 1.0.0

{
  "error": "Upload-Offset mismatch, server is at 40000"
}
```

#### Final chunk

**Use case:** The upload completes; `Crate-File-Id` is the file id to store.

Request:
```bash
curl -i -X PATCH ... -H "Upload-Offset: 40000" --data-binary @chunk2 $API/v1/uploads/f4dbf46617a042e8a14e37c3a9931644
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
upload-offset: 102400
upload-expires: Tue, 01 Dec 2026 09:53:22 GMT
crate-file-id: 10ff1b0a70094bfdb8701111563939a2
```

#### The finished file

**Use case:** It is an ordinary file now.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/10ff1b0a70094bfdb8701111563939a2
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 292

{
  "id": "10ff1b0a70094bfdb8701111563939a2",
  "visibility": "private",
  "path": "videos/raw",
  "name": "clip.bin",
  "content_type": "application/octet-stream",
  "size": 102400,
  "sha256": "27783e87963a4efb6829b531c9ba57b44f45797f6770bd637fbf0d807cbdbae0",
  "created_at": 1796032402,
  "kind": "other",
  "thumbnail": "none"
}
```

### 4.5 `DELETE /v1/uploads/{id}`: abort

**Use case:** The user cancelled. Frees the partial file.

Request:
```bash
curl -i -X DELETE -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API/v1/uploads/71ba47a85f3f4dd892610efb2df6689b
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
```

#### Missing `Tus-Resumable` header

Request:
```bash
curl -i -X POST -H "Authorization: Bearer $KEY" -H "Upload-Length: 10" $API/v1/uploads
```

Response:
```http
HTTP/1.1 412 Precondition Failed
content-type: application/json
cache-control: no-store
content-length: 41
tus-resumable: 1.0.0
tus-version: 1.0.0

{
  "error": "Tus-Resumable: 1.0.0 required"
}
```

## 5. Health

### 5.1 `GET /healthz`

**Use case:** Liveness probe for monitoring; it also pings the link store. (The shipped Nginx config only lets `localhost` call this route.)

Request:
```bash
curl -i http://127.0.0.1:8088/healthz
```

Response:
```http
HTTP/1.1 200 OK
content-type: text/plain; charset=utf-8

ok
```

## 6. Errors

| Status | Meaning | Typical cause |
|---|---|---|
| 400 | Bad request | Invalid path/field, size not configured, thumbnail asked for a file that has none |
| 401 | Unauthorized | Missing or wrong API key (`Authorization: Bearer <key>`) |
| 403 | Forbidden | The client's IP is not in the allowlist for this API class |
| 404 | Not found | Unknown id/link, expired or used link, private file on `/p/` |
| 409 | Conflict | Thumbnail could not be made; tus offset mismatch; checksum mismatch |
| 413 | Payload too large | File above `upload.max_file_size`, or JSON body above 16 KB |
| 415 | Unsupported media type | tus `PATCH` without `Content-Type: application/offset+octet-stream` |
| 423 | Locked | Two requests are writing to the same tus upload |
| 429 | Too many requests | Per-IP rate limit; wait `Retry-After` seconds |
| 503 | Unavailable | Link store (Valkey/Redis) down, or too many unfinished uploads. Retry later. |
| 507 | Insufficient storage | Free disk would drop below `upload.min_free_bytes` |

Examples of the most common errors:

#### 401: no key

Request:
```bash
curl -i "$API/v1/files?path=x"
```

Response:
```http
HTTP/1.1 401 Unauthorized
content-type: application/json
cache-control: no-store
content-length: 24
www-authenticate: Bearer

{
  "error": "unauthorized"
}
```

#### 403: client not in `ip_allowlist.upload`

Request:
```bash
# server configured with  ip_allowlist.upload = ["10.0.0.0/8"]
curl -i -H "Authorization: Bearer $KEY" "$API/v1/files?path=x"   # from 203.0.113.9
```

Response:
```http
HTTP/1.1 403 Forbidden
content-type: application/json
cache-control: no-store
content-length: 21

{
  "error": "forbidden"
}
```

#### 429: rate limit

Request:
```bash
# server configured with  rate_limit.upload = { per_second = 0.1, burst = 1 }
curl -i -H "Authorization: Bearer $KEY" "$API/v1/files?path=x"   # second request
```

Response:
```http
HTTP/1.1 429 Too Many Requests
content-type: application/json
cache-control: no-store
content-length: 31
retry-after: 10

{
  "error": "rate limit exceeded"
}
```

#### 413: file too large

Request:
```bash
# server configured with  upload.max_file_size = 100
curl -i -H "Authorization: Bearer $KEY" -F path=x -F file=@big.bin $API/v1/files
```

Response:
```http
HTTP/1.1 413 Payload Too Large
content-type: application/json
cache-control: no-store
content-length: 34

{
  "error": "file exceeds 100 bytes"
}
```

#### 507: disk almost full

Request:
```bash
# server configured with  upload.min_free_bytes larger than the free space (e.g. 9000000000000000000)
curl -i -H "Authorization: Bearer $KEY" -F path=x -F file=@a.txt $API/v1/files
```

Response:
```http
HTTP/1.1 507 Insufficient Storage
content-type: application/json
cache-control: no-store
content-length: 38

{
  "error": "not enough free disk space"
}
```

#### 503: link store down

**Use case:** Downloads and link creation fail closed and recover by themselves when Valkey is back.

Request:
```bash
curl -i -H "Authorization: Bearer $KEY" -d '{}' $API/v1/files/7de3998af13643f09a62e2143f964957/links
```

Response:
```http
HTTP/1.1 503 Service Unavailable
content-type: application/json
cache-control: no-store
content-length: 34
retry-after: 5

{
  "error": "link store unavailable"
}
```

