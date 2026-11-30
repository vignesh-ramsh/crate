# crate-vault API reference

Every sample below is a **real request and response** captured from a running server by a script (`scripts/gen-api-docs.py`), not written by hand. File ids, tokens and timestamps differ on every run; the shapes do not.

* Base URL in the samples: `https://files.example.com` (your `public_base_url`). Shell samples assume `KEY` holds your API key and `API=https://files.example.com`.
* **Management endpoints** need `Authorization: Bearer <api key>`: call them from your backend only.
* **One endpoint serves files**: `GET /v1/files/{token | url | id}`. No key. It serves a *temporary link*, or a *public* file by its id. A private file can only be reached through a temporary link.
* Errors are JSON: `{"error": "message"}`. See [Errors](#errors).

## The id: one argument for everything

Every `{id}` in a path is **either** the file id we generate **or** your own id from upload. You never need to track both.

| When uploading, `id` is... | We store | In the response |
|---|---|---|
| not given | a generated file id (UUIDv4) | `file_id` = ours, `foreign_id` = `null` |
| a UUIDv4 (any case, with or without hyphens) | **that UUID as the file id** | `file_id` = yours (lower-case, no hyphens), `foreign_id` = `null` |
| anything else, e.g. Frappe's `/private/files/vp.jpeg` | your value as `foreign_id`, next to a generated file id | both `file_id` and `foreign_id` |

The response shape is the same in every case.

* **Slashes, spaces and Unicode are fine** in your id (max 512 bytes, no control characters, no leading/trailing spaces). It is matched exactly: case-sensitive, and `/a.png` is not `a.png`.
* **Always percent-encode the whole id** in a URL path (`/private/files/vp.jpeg` becomes `%2Fprivate%2Ffiles%2Fvp.jpeg`). Raw slashes work too, but proxies and HTTP libraries may rewrite `//` and `..`; encoding is robust. The shipped clients do it for you.
* An id may not **start with** one of the route words `info`, `list`, `link`, `revoke`, `status`, `thumbnails`, `upload` (those paths are other endpoints). `400` otherwise.
* **Unique across the whole vault.** An existing id (an active file, or an unfinished upload) is always `409`. A soft-deleted file releases your id at once; its file id stays reserved until the purge.

## Index

| Method and path | Auth | Purpose |
|---|---|---|
| `POST /v1/files` | key | Upload a file: one request (multipart) or resumable (tus) |
| `OPTIONS /v1/files` | none | Resumable upload: capabilities |
| `HEAD /v1/files/upload/{id}` | key | Resumable upload: where do I resume? |
| `PATCH /v1/files/upload/{id}` | key | Resumable upload: send a chunk |
| `DELETE /v1/files/upload/{id}` | key | Resumable upload: abort |
| `GET /v1/files/info/{id}` | key | Show a file's information |
| `GET /v1/files/list?path=` | key | Browse a folder: sub-folders and files |
| `DELETE /v1/files/{id}` | key | Soft-delete a file |
| `POST /v1/files/thumbnails/{id}` | key | Regenerate thumbnails |
| `POST /v1/files/link/{id}` | key | Create a temporary URL (or get a public file's permanent one) |
| `DELETE /v1/files/revoke/{token or url}` | key | Revoke a temporary URL |
| `GET /v1/files/status/{token or url}` | key | Check a URL without using it |
| `GET, HEAD /v1/files/{token or url or id}` | none | Serve or download a file |
| `GET /healthz` | none | Health |

## 1. Upload: `POST /v1/files`

Two ways in, same result (a file object):

* **Resumable** (tus 1.0): the default for backends. Survives network errors, and can be resumed knowing only your own `id`. Standard clients (Uppy, tus-js-client, tus-py-client) work; the shipped Python, Node and PHP clients use it by default.
* **One request** (multipart): simplest, for curl and small files.

| Field | Required | Meaning |
|---|---|---|
| `path` | yes | Folder, at most 3 levels, each `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`. Created if missing. |
| `private` | no | `1` (default) = private, `0` = public. |
| `id` | no | Your own id (see above), or a UUIDv4 to use as the file id. |
| `file` | yes (multipart) | The file. Its type is detected from the content, not from what the client claims. |

The response is a **file object**:

| Field | Meaning |
|---|---|
| `file_id` | Our id (UUIDv4, 32 hex characters). Also the stored file name. |
| `foreign_id` | Your id, or `null` |
| `status` | `active`; `uploading` in the response that creates a resumable upload |
| `visibility`, `path`, `name`, `content_type`, `size`, `sha256`, `created_at` | what they say |
| `kind` | `image`, `video` or `other` (by content) |
| `thumbnail` | `none`, `pending`, `ready`, `failed` |
| `public_url`, `original_url` | Permanent URLs for public files (thumbnail / original), else `null`. They contain `file_id`, never your id. |

### 1.1 One request (multipart)

#### Private document, no id

**Use case:** Store a payslip; use the returned `file_id` later.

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
content-length: 371

{
  "file_id": "04e26eb4203f41cf9e26b88469b6973c",
  "foreign_id": null,
  "status": "active",
  "visibility": "private",
  "path": "hr/payslips/2026",
  "name": "payslip-nov.pdf",
  "content_type": "application/pdf",
  "size": 45,
  "sha256": "fe9a7d44f4318fec2635607dcacc6755fafe3b997406abe640db9cec5f28ab08",
  "created_at": 1796043789,
  "kind": "other",
  "thumbnail": "none",
  "public_url": null,
  "original_url": null
}
```

#### Private image with your own id (a Frappe `file_url`)

**Use case:** Keep Frappe's identifier next to ours: later, `info`, `link`, `delete`... all accept `/private/files/vp.jpeg`. The client's wrong content type (`text/html`) is ignored; the server detects the real type from the bytes.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -F path=hr/photos/2026 -F private=1 -F id=/private/files/vp.jpeg \
  -F "file=@vp.jpeg;type=text/html" $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 379

{
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg",
  "status": "active",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "vp.jpeg",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796043789,
  "kind": "image",
  "thumbnail": "pending",
  "public_url": null,
  "original_url": null
}
```

`thumbnail` is `pending` and becomes `ready` once the default size is rendered (usually well under a second).

#### Public file

**Use case:** A logo or product picture that anyone may view through a permanent URL.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -F path=site/assets -F private=0 -F id=brand/logo \
  -F "file=@logo.png" $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 526

{
  "file_id": "c53ee08cccb149d989d37e662acf6cc9",
  "foreign_id": "brand/logo",
  "status": "active",
  "visibility": "public",
  "path": "site/assets",
  "name": "logo.png",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796043789,
  "kind": "image",
  "thumbnail": "pending",
  "public_url": "https://files.example.com/v1/files/c53ee08cccb149d989d37e662acf6cc9/logo.png",
  "original_url": "https://files.example.com/v1/files/c53ee08cccb149d989d37e662acf6cc9/logo.png?original=true"
}
```

Note that the permanent URLs use the file id, not `brand/logo`.

#### A UUIDv4 as the id becomes the file id

**Use case:** You already generate UUIDs: use them as the file id directly.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -F path=hr/contracts -F id=F74D3A8C-9E0B-4F6A-8D2C-1E5B7A9F0C3D \
  -F "file=@c.pdf" $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 357

{
  "file_id": "f74d3a8c9e0b4f6a8d2c1e5b7a9f0c3d",
  "foreign_id": null,
  "status": "active",
  "visibility": "private",
  "path": "hr/contracts",
  "name": "c.pdf",
  "content_type": "application/pdf",
  "size": 45,
  "sha256": "fe9a7d44f4318fec2635607dcacc6755fafe3b997406abe640db9cec5f28ab08",
  "created_at": 1796043789,
  "kind": "other",
  "thumbnail": "none",
  "public_url": null,
  "original_url": null
}
```

`foreign_id` is `null`: the UUID is the file id (normalised to lower-case without hyphens).

#### An id that already exists is always 409

Request:
```bash
curl -H "Authorization: Bearer $KEY" -F path=x -F id=/private/files/vp.jpeg -F file=@x.jpeg $API/v1/files
```

Response:
```http
HTTP/1.1 409 Conflict
content-type: application/json
cache-control: no-store
content-length: 46

{
  "error": "a file with this id already exists"
}
```

#### An id that starts with a route word is refused

Request:
```bash
curl -H "Authorization: Bearer $KEY" -F path=hr -F id=list/me -F file=@x.bin $API/v1/files
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 116

{
  "error": "'id' must not start with the reserved word 'list' (info, list, link, revoke, status, thumbnails, upload)"
}
```

#### Path deeper than 3 levels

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

### 1.2 Resumable (tus)

The file id and your `id` are **reserved when the upload is created**, so a duplicate is refused at once, and the upload can be found again by your own `id` after a crash. The file stays invisible (not in `info`, `list`, or serving) until the last byte arrives.

`Upload-Metadata` is a comma-separated list of `key base64(value)` pairs: `path` (required), `private`, `id`, `filename`, `filetype`, and `sha256` (hex SHA-256 of the whole file: a mismatch discards the upload with `409`).

#### Capabilities: `OPTIONS /v1/files`

**Use case:** A client asks what the server supports (no key needed).

Request:
```bash
curl -i -X OPTIONS $API/v1/files
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
tus-version: 1.0.0
tus-extension: creation,termination,expiration
tus-max-size: 10737418240
```

#### Create: `POST /v1/files` with the tus headers

**Use case:** Start a 100 KB upload under your own id. The response is the (still unfinished) file object.

Request:
```bash
curl -i -X POST -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \
  -H "Upload-Length: 102400" \
  -H "Upload-Metadata: path cGF5cm9sbC9leHBvcnRz,private MQ==,id L3ByaXZhdGUvZmlsZXMvYmlnLWV4cG9ydC5iaW4=,filename YmlnLWV4cG9ydC5iaW4=,sha256 Mjc3ODNlODc5NjNhNGVmYjY4MjliNTMxYzliYTU3YjQ0ZjQ1Nzk3ZjY3NzBiZDYzN2ZiZjBkODA3Y2JkYmFlMA==" \
  $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
location: https://files.example.com/v1/files/upload/89029664e91341ee82ba57b1715c2aaa
content-length: 388
tus-resumable: 1.0.0
upload-offset: 0
upload-expires: Tue, 01 Dec 2026 13:03:09 GMT
crate-file-id: 89029664e91341ee82ba57b1715c2aaa

{
  "file_id": "89029664e91341ee82ba57b1715c2aaa",
  "foreign_id": "/private/files/big-export.bin",
  "status": "uploading",
  "visibility": "private",
  "path": "payroll/exports",
  "name": "big-export.bin",
  "content_type": "",
  "size": 102400,
  "sha256": "27783e87963a4efb6829b531c9ba57b44f45797f6770bd637fbf0d807cbdbae0",
  "created_at": 1796043789,
  "kind": "other",
  "thumbnail": "none",
  "public_url": null,
  "original_url": null
}
```

Decoded metadata: `path=payroll/exports`, `private=1`, `id=/private/files/big-export.bin`, `filename`, `sha256=<hash of the file>`.

#### Create again with the same id: 409

Request:
```bash
curl -i -X POST ... -H "Upload-Metadata: ...id <base64 of /private/files/big-export.bin>" $API/v1/files
```

Response:
```http
HTTP/1.1 409 Conflict
content-type: application/json
cache-control: no-store
content-length: 46
tus-resumable: 1.0.0
tus-version: 1.0.0

{
  "error": "a file with this id already exists"
}
```

#### Send a chunk: `PATCH /v1/files/upload/{id}`

**Use case:** Send the first 40,000 bytes. `{id}` is your own id or the file id. Repeat with the new offset until done.

Request:
```bash
curl -i -X PATCH -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" \
  -H "Upload-Offset: 0" -H "Content-Type: application/offset+octet-stream" \
  --data-binary @chunk1 $API/v1/files/upload/%2Fprivate%2Ffiles%2Fbig-export.bin
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
upload-offset: 40000
upload-expires: Tue, 01 Dec 2026 13:03:09 GMT
```

#### Where do I resume? `HEAD /v1/files/upload/{id}`

**Use case:** After a crash a client that knows only its own id asks how much the server has, then continues from `Upload-Offset`.

Request:
```bash
curl -I -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API/v1/files/upload/%2Fprivate%2Ffiles%2Fbig-export.bin
```

Response:
```http
HTTP/1.1 200 OK
cache-control: no-store
content-length: 0
tus-resumable: 1.0.0
upload-offset: 40000
upload-length: 102400
upload-expires: Tue, 01 Dec 2026 13:03:09 GMT
crate-file-id: 89029664e91341ee82ba57b1715c2aaa
```

#### Unfinished uploads are not files

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/info/%2Fprivate%2Ffiles%2Fbig-export.bin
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

#### Wrong offset: 409

**Use case:** A chunk that does not start where the server expects is refused; ask with HEAD to resynchronise.

Request:
```bash
curl -i -X PATCH ... -H "Upload-Offset: 5" $API/v1/files/upload/%2Fprivate%2Ffiles%2Fbig-export.bin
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

**Use case:** The upload completes; `Crate-File-Id` is the file id.

Request:
```bash
curl -i -X PATCH ... -H "Upload-Offset: 40000" --data-binary @chunk2 $API/v1/files/upload/%2Fprivate%2Ffiles%2Fbig-export.bin
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
upload-offset: 102400
upload-expires: Tue, 01 Dec 2026 13:03:09 GMT
crate-file-id: 89029664e91341ee82ba57b1715c2aaa
```

#### It is an ordinary file now

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/info/%2Fprivate%2Ffiles%2Fbig-export.bin
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 409

{
  "file_id": "89029664e91341ee82ba57b1715c2aaa",
  "foreign_id": "/private/files/big-export.bin",
  "status": "active",
  "visibility": "private",
  "path": "payroll/exports",
  "name": "big-export.bin",
  "content_type": "application/octet-stream",
  "size": 102400,
  "sha256": "27783e87963a4efb6829b531c9ba57b44f45797f6770bd637fbf0d807cbdbae0",
  "created_at": 1796043789,
  "kind": "other",
  "thumbnail": "none",
  "public_url": null,
  "original_url": null
}
```

#### Abort: `DELETE /v1/files/upload/{id}`

**Use case:** The user cancelled. The partial file is removed and both ids are free again. (`DELETE /v1/files/{id}` on an unfinished upload does the same.)

Request:
```bash
curl -i -X DELETE -H "Authorization: Bearer $KEY" -H "Tus-Resumable: 1.0.0" $API/v1/files/upload/abort-me
```

Response:
```http
HTTP/1.1 204 No Content
tus-resumable: 1.0.0
```

#### Missing `Tus-Resumable` header

**Use case:** Every tus call after creation must carry it. (On `POST /v1/files` its presence is what selects the resumable protocol; without it the request is read as multipart.)

Request:
```bash
curl -I -H "Authorization: Bearer $KEY" $API/v1/files/upload/%2Fprivate%2Ffiles%2Fbig-export.bin
```

Response:
```http
HTTP/1.1 412 Precondition Failed
content-type: application/json
cache-control: no-store
content-length: 41
tus-resumable: 1.0.0
tus-version: 1.0.0
```

## 2. Info: `GET /v1/files/info/{id}`

#### By your own id

**Use case:** Check a file's size, type or thumbnail status before showing it.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/info/%2Fprivate%2Ffiles%2Fvp.jpeg
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 377

{
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg",
  "status": "active",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "vp.jpeg",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796043789,
  "kind": "image",
  "thumbnail": "ready",
  "public_url": null,
  "original_url": null
}
```

#### By the file id

**Use case:** The same file. Raw slashes also work: `$API/v1/files/info//private/files/vp.jpeg`.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/info/71633a5f04f34b62a99541ed971d7769
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 377

{
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg",
  "status": "active",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "vp.jpeg",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796043789,
  "kind": "image",
  "thumbnail": "ready",
  "public_url": null,
  "original_url": null
}
```

#### Unknown id

**Use case:** Also what you get for soft-deleted files and unfinished uploads.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/info/nobody-has-this-id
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

## 3. Browse: `GET /v1/files/list?path=`

The **sub-folders and files directly inside** a folder, for a file-manager UI: folders first, then files, each sorted by name. `path` may be `payroll` or `/payroll`; empty or `/` is the top level. Folders are derived from the files in them (an empty folder is not shown).

| Query | Meaning |
|---|---|
| `path` | Folder to browse. |
| `private` | `0` or `1` to look at one tree only. Absent = both trees merged (each file says which it is in `visibility`). |
| `limit`, `cursor` | Page size (default 200, max 1000); pass `next_cursor` back as `cursor`. |
| `thumbs=true` | Add `thumbnail_url` to images/videos that already have a thumbnail: a reusable link valid for `ttl_secs` (default 300), size `size` (default `md`). A listing never starts a render. |

#### Top level

**Use case:** The root of the file manager.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/list
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 145

{
  "path": "",
  "folders": [
    {
      "name": "hr",
      "path": "hr"
    },
    {
      "name": "payroll",
      "path": "payroll"
    },
    {
      "name": "site",
      "path": "site"
    }
  ],
  "files": [],
  "next_cursor": null
}
```

#### A folder: sub-folders and files

**Use case:** Show `payslips`, `employee-pics` and the file `readme.txt`.

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=/payroll"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 557

{
  "path": "payroll",
  "folders": [
    {
      "name": "employee-pics",
      "path": "payroll/employee-pics"
    },
    {
      "name": "exports",
      "path": "payroll/exports"
    },
    {
      "name": "payslips",
      "path": "payroll/payslips"
    }
  ],
  "files": [
    {
      "file_id": "c7869d4375304b82b94b034ffd3f341d",
      "foreign_id": null,
      "status": "active",
      "visibility": "private",
      "path": "payroll",
      "name": "readme.txt",
      "content_type": "text/plain",
      "size": 2,
      "sha256": "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4",
      "created_at": 1796043789,
      "kind": "other",
      "thumbnail": "none",
      "public_url": null,
      "original_url": null
    }
  ],
  "next_cursor": null
}
```

#### Only the public tree

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll&private=0"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 116

{
  "path": "payroll",
  "folders": [
    {
      "name": "employee-pics",
      "path": "payroll/employee-pics"
    }
  ],
  "files": [],
  "next_cursor": null
}
```

#### Paging

**Use case:** One entry per page; pass `next_cursor` back as `cursor` until it is `null`.

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll&limit=1"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 133

{
  "path": "payroll",
  "folders": [
    {
      "name": "employee-pics",
      "path": "payroll/employee-pics"
    }
  ],
  "files": [],
  "next_cursor": "ZGVtcGxveWVlLXBpY3M"
}
```

#### Next page

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll&limit=1&cursor=ZGVtcGxveWVlLXBpY3M"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 113

{
  "path": "payroll",
  "folders": [
    {
      "name": "exports",
      "path": "payroll/exports"
    }
  ],
  "files": [],
  "next_cursor": "ZGV4cG9ydHM"
}
```

#### With thumbnail links

**Use case:** Show a grid of previews: each image carries a ready-to-use, reusable thumbnail URL.

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=payroll/employee-pics&thumbs=true&ttl_secs=120"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 724

{
  "path": "payroll/employee-pics",
  "folders": [],
  "files": [
    {
      "file_id": "a7130506a7054249a9b7d1c20aae614b",
      "foreign_id": "/files/employee-pics/vp.png",
      "status": "active",
      "visibility": "public",
      "path": "payroll/employee-pics",
      "name": "vp.png",
      "content_type": "image/png",
      "size": 211,
      "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
      "created_at": 1796043789,
      "kind": "image",
      "thumbnail": "ready",
      "public_url": "https://files.example.com/v1/files/a7130506a7054249a9b7d1c20aae614b/vp.png",
      "original_url": "https://files.example.com/v1/files/a7130506a7054249a9b7d1c20aae614b/vp.png?original=true",
      "thumbnail_url": "https://files.example.com/v1/files/4FyIWpdFoX2cD0-g2jcMw73h43BspVRp0C5o4Fxt7ps/vp.png"
    }
  ],
  "next_cursor": null
}
```

## 4. Delete: `DELETE /v1/files/{id}`

A **soft delete**. The file is gone at once for everyone (info, list, links, public URLs, thumbnails all answer 404), but its bytes and metadata are kept for `purge.retention_days` (default 30). A background job then removes them for good; there is no API for that. Your own `id` can be used again immediately.

#### Delete by your own id

**Use case:** Remove a file when the record that owns it is deleted.

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/%2Ffiles%2Fold.png
```

Response:
```http
HTTP/1.1 204 No Content
```

#### Deleting twice

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/%2Ffiles%2Fold.png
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

#### The id is free again

**Use case:** Replace a document: delete it, upload the new version under the same id.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -F path=tmp -F id=/files/old.png -F file=@new.png $API/v1/files
```

Response:
```http
HTTP/1.1 201 Created
content-type: application/json
content-length: 360

{
  "file_id": "6d40c0ade4604680afe5696ef2a5602b",
  "foreign_id": "/files/old.png",
  "status": "active"
}
(shortened)
```

## 5. Regenerate thumbnails: `POST /v1/files/thumbnails/{id}`

#### Re-render

**Use case:** After changing thumbnail settings, or to retry a render that failed (`thumbnail: "failed"`). Deletes the existing thumbnails and renders the default size again.

Request:
```bash
curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/thumbnails/%2Fprivate%2Ffiles%2Fvp.jpeg
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 377

{
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg",
  "status": "active",
  "visibility": "private",
  "path": "hr/photos/2026",
  "name": "vp.jpeg",
  "content_type": "image/png",
  "size": 211,
  "sha256": "f439311045a88ddb608f7279abee7a30867e654d2d59d4055ebf33110208543a",
  "created_at": 1796043789,
  "kind": "image",
  "thumbnail": "ready",
  "public_url": null,
  "original_url": null
}
```

#### A file without thumbnails

Request:
```bash
curl -X POST -H "Authorization: Bearer $KEY" $API/v1/files/thumbnails/04e26eb4203f41cf9e26b88469b6973c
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

## 6. Create a URL: `POST /v1/files/link/{id}`

Body (JSON, every field optional; an empty body is fine):

| Field | Default | Meaning |
|---|---|---|
| `ttl_secs` | `link.default_ttl_secs` (300) | Lifetime of an unused link, at most `link.max_ttl_secs` (86400). |
| `one_time` | `link.one_time` (true) | `true` = single use, `false` = reusable until it expires. `400` if the server forbids overrides (`link.allow_override = false`) and you ask for something else. |
| `original` | `false` | `true` = the real file. **Images and videos give a thumbnail unless you ask for the original.** |
| `size` | `thumbnail.default_size` (`md`) | Thumbnail size (`sm`/`md`/`lg` by default). Only configured names. Not with `original`. |
| `disposition` | none | `inline` or `attachment`. Without it, safe types (raster images, video, audio, PDF, plain text) are shown in the browser; everything else downloads. HTML, SVG and XML always download. |

**Private files** always get a temporary link. **Public files** get their **permanent URL** (`permanent: true`) unless the body contains `ttl_secs` or `one_time` (either key, any value): then they get a temporary link too.

**One-time:** with `link.one_time_mode = "bound"` (default) the first client to open the link (IP + browser) owns it and may re-request it (Range, resume) until it expires; anyone else gets `404`. With `"strict"` it dies after the first request. `HEAD` and `status` never use a link up. The thumbnail-or-original choice is fixed here: whoever holds the URL cannot change it.

#### Document, 60 seconds

**Use case:** A "Download payslip" button: check permission in your app, then create a link and redirect to it.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":60}' $API/v1/files/link/04e26eb4203f41cf9e26b88469b6973c
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 272

{
  "url": "https://files.example.com/v1/files/oijmOUkVAn8lw-k3r1r6YHvr_3WdWqrZuUDAKeYuB5U/payslip-nov.pdf",
  "permanent": false,
  "expires_at": 1796043849,
  "ttl_secs": 60,
  "one_time": true,
  "variant": "original",
  "size": null,
  "file_id": "04e26eb4203f41cf9e26b88469b6973c",
  "foreign_id": null
}
```

#### Image by your own id, no options: you get the THUMBNAIL

**Use case:** Show a preview. Cheap to serve; strips EXIF/GPS metadata.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{}' $API/v1/files/link/%2Fprivate%2Ffiles%2Fvp.jpeg
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 286

{
  "url": "https://files.example.com/v1/files/Qo_XYQUAOL5to7Yc5KVoKwxyRk1DbPhVZtczkMZm3UY/vp.jpeg",
  "permanent": false,
  "expires_at": 1796044089,
  "ttl_secs": 300,
  "one_time": true,
  "variant": "thumbnail",
  "size": "md",
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg"
}
```

#### Image, original, reusable for 10 minutes

**Use case:** A "Download original" button, or a full-size image that may be reloaded.

Request:
```bash
curl -H "Authorization: Bearer $KEY" \
  -d '{"original":true,"one_time":false,"ttl_secs":600}' $API/v1/files/link/%2Fprivate%2Ffiles%2Fvp.jpeg
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 286

{
  "url": "https://files.example.com/v1/files/Q3k9RMDEqL8ukbQ73xec-GzsVyv0KnjHw72EAHmfZh8/vp.jpeg",
  "permanent": false,
  "expires_at": 1796044389,
  "ttl_secs": 600,
  "one_time": false,
  "variant": "original",
  "size": null,
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg"
}
```

#### Other thumbnail size

**Use case:** A small icon in a list. Rendered on first use, then cached.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"size":"sm"}' $API/v1/files/link/%2Fprivate%2Ffiles%2Fvp.jpeg
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 286

{
  "url": "https://files.example.com/v1/files/t_loAvhlKVrQqQX3DB_z1cTd2QoMUcH2Y6gBdEa_qKI/vp.jpeg",
  "permanent": false,
  "expires_at": 1796044089,
  "ttl_secs": 300,
  "one_time": true,
  "variant": "thumbnail",
  "size": "sm",
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg"
}
```

#### Public file, no ttl/one_time: the permanent URL

**Use case:** Put it in a web page. No expiry, cannot be revoked (delete the file to remove it).

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{}' $API/v1/files/link/brand%2Flogo
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 259

{
  "url": "https://files.example.com/v1/files/c53ee08cccb149d989d37e662acf6cc9/logo.png",
  "permanent": true,
  "expires_at": null,
  "ttl_secs": null,
  "one_time": false,
  "variant": "thumbnail",
  "size": "md",
  "file_id": "c53ee08cccb149d989d37e662acf6cc9",
  "foreign_id": "brand/logo"
}
```

#### Public file, original: still permanent

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"original":true}' $API/v1/files/link/brand%2Flogo
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 272

{
  "url": "https://files.example.com/v1/files/c53ee08cccb149d989d37e662acf6cc9/logo.png?original=true",
  "permanent": true,
  "expires_at": null,
  "ttl_secs": null,
  "one_time": false,
  "variant": "original",
  "size": null,
  "file_id": "c53ee08cccb149d989d37e662acf6cc9",
  "foreign_id": "brand/logo"
}
```

#### Public file with a ttl: a temporary link

**Use case:** You asked for an expiring link, so you get one.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":120}' $API/v1/files/link/brand%2Flogo
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 275

{
  "url": "https://files.example.com/v1/files/hhkqO5fis_bAlmAUnhqkCITGU9jeb_1JjrqSrKfIixA/logo.png",
  "permanent": false,
  "expires_at": 1796043909,
  "ttl_secs": 120,
  "one_time": true,
  "variant": "thumbnail",
  "size": "md",
  "file_id": "c53ee08cccb149d989d37e662acf6cc9",
  "foreign_id": "brand/logo"
}
```

#### Asking to display an HTML file inline: refused

**Use case:** Security check. Uploaded HTML/SVG/XML is never rendered in the browser, even if asked.

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"disposition":"inline"}' $API/v1/files/link/4763c64deeb64f5d94a75522f8af495b
curl -i <the returned url>
```

Response:
```http
HTTP/1.1 200 OK
content-type: text/html
content-disposition: attachment; filename="page.html"; filename*=UTF-8''page.html
x-accel-redirect: /_vault/private/uploads/47/4763c64deeb64f5d94a75522f8af495b
cache-control: private, no-store
```

The response also carries `x-content-type-options: nosniff` and `content-security-policy: default-src 'none'; sandbox`.

#### Errors: size that is not configured

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"size": "huge"}' $API/v1/files/link/71633a5f04f34b62a99541ed971d7769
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

#### Errors: TTL above the maximum

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs": 999999}' $API/v1/files/link/71633a5f04f34b62a99541ed971d7769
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

#### Errors: thumbnail of a file that has none

Request:
```bash
curl -H "Authorization: Bearer $KEY" -d '{"size":"sm"}' $API/v1/files/link/04e26eb4203f41cf9e26b88469b6973c
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 63

{
  "error": "this file has no thumbnails; use \"original\": true"
}
```

## 7. Revoke: `DELETE /v1/files/revoke/{token or url}`

Pass the token (the part after `/v1/files/` in the URL) or the whole URL, percent-encoded.

#### Revoke by token

**Use case:** The user lost access, or you issued a link by mistake.

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/revoke/Q3k9RMDEqL8ukbQ73xec-GzsVyv0KnjHw72EAHmfZh8
```

Response:
```http
HTTP/1.1 204 No Content
```

#### Revoke by URL

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" "$API/v1/files/revoke/https%3A%2F%2Ffiles.example.com%2Fv1%2Ffiles%2FCKftCw9PGiAchPSLKUaeQQUuIbsCsyQ1tXAD1h7yPis%2Fpayslip-nov.pdf"
```

Response:
```http
HTTP/1.1 204 No Content
```

#### Already revoked or unknown

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" $API/v1/files/revoke/Q3k9RMDEqL8ukbQ73xec-GzsVyv0KnjHw72EAHmfZh8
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

#### A permanent public URL cannot be revoked

**Use case:** Delete the file instead.

Request:
```bash
curl -X DELETE -H "Authorization: Bearer $KEY" "$API/v1/files/revoke/https%3A%2F%2Ffiles.example.com%2Fv1%2Ffiles%2Fc53ee08cccb149d989d37e662acf6cc9%2Flogo.png"
```

Response:
```http
HTTP/1.1 400 Bad Request
content-type: application/json
cache-control: no-store
content-length: 77

{
  "error": "a permanent public URL cannot be revoked; delete the file instead"
}
```

## 8. Serve: `GET /v1/files/{token or url or id}`

The one endpoint that sends file bytes. **No API key.** Give the user the URL from `link`.

* **A temporary link** (`/v1/files/<token>/<name>`): the rendition (thumbnail or original) was fixed when it was created. The trailing `/<name>` is cosmetic.
* **A public file's id** (file id or your own id): a thumbnail for images/videos by default; `?original=true` for the original, `?size=sm` for another size.
* **A private file's id: always a generic `404`**, with or without an API key. Private files are only reachable through temporary links.
* `?dwn=true` (or `1`) forces a download (`Content-Disposition: attachment`). Without it, safe types are shown in the browser; HTML/SVG/XML always download.
* Every failure is the same `404`: unknown, expired, already used, opened by a different client, revoked, deleted, private.

#### What the app returns to Nginx (production)

**Use case:** In production the app authorises the request and answers with an empty body and an `X-Accel-Redirect` header. **Nginx removes that header and sends the file itself** (sendfile, Range, resume).

Request:
```bash
curl -i https://files.example.com/v1/files/oijmOUkVAn8lw-k3r1r6YHvr_3WdWqrZuUDAKeYuB5U/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/pdf
content-disposition: inline; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
x-accel-redirect: /_vault/private/hr/payslips/2026/04/04e26eb4203f41cf9e26b88469b6973c
cache-control: private, no-store
content-length: 0
```

This is the app's raw answer. A real client never sees `x-accel-redirect`.

#### What the client receives

**Use case:** The final response after Nginx (or, in development mode, the app itself) sends the bytes.

Request:
```bash
curl -i https://files.example.com/v1/files/DJcAUmVk5K0dv_qZVpBUMWS6knzv6nF3obxUxLAJFwk/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/pdf
content-disposition: inline; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
cache-control: private, no-store
content-length: 45
accept-ranges: bytes

<binary file content>
```

Captured in development (`direct`) mode. Behind Nginx the headers are the same plus the ones Nginx adds for static files, typically `etag` and `last-modified`.

#### Resume / partial download

**Use case:** Continue a broken download (`curl -C -`), or seek in a video.

Request:
```bash
curl -i -H "Range: bytes=0-7" https://files.example.com/v1/files/DJcAUmVk5K0dv_qZVpBUMWS6knzv6nF3obxUxLAJFwk/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 206 Partial Content
content-type: application/pdf
content-disposition: inline; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
cache-control: private, no-store
content-length: 8
content-range: bytes 0-7/45
accept-ranges: bytes

%PDF-1.7
```

#### Force a download: `?dwn=true`

**Use case:** A "Download" button next to a PDF that would otherwise open in the browser.

Request:
```bash
curl -i "https://files.example.com/v1/files/DJcAUmVk5K0dv_qZVpBUMWS6knzv6nF3obxUxLAJFwk/payslip-nov.pdf?dwn=true"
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

#### One-time link opened by a second client

**Use case:** A forwarded link does not work for anyone but the first person who opened it.

Request:
```bash
curl -i https://files.example.com/v1/files/s2GNrxt6pKKIXPH7dIvkIzZfVE7R5eaySLyAyCpoFAQ/payslip-nov.pdf      # from a different IP / browser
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

#### `HEAD`: check without using the link up

**Use case:** Link previews and virus scanners often send HEAD first.

Request:
```bash
curl -I https://files.example.com/v1/files/gVIV61BH5arXKBdPSiwmQ0fixqQlRYYTMohKX4KMDXk/payslip-nov.pdf
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/pdf
content-disposition: inline; filename="payslip-nov.pdf"; filename*=UTF-8''payslip-nov.pdf
cache-control: private, no-store
content-length: 45
accept-ranges: bytes
```

#### Public file by its file id: thumbnail by default

**Use case:** Product pictures on a website. Cached for an hour.

Request:
```bash
curl -i https://files.example.com/v1/files/c53ee08cccb149d989d37e662acf6cc9/logo.png
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/jpeg
content-disposition: inline; filename="logo_md.jpg"; filename*=UTF-8''logo_md.jpg
x-accel-redirect: /_vault/public/site/assets/c5/c53ee08cccb149d989d37e662acf6cc9.md.jpg
cache-control: public, max-age=3600
content-length: 0
```

The app's raw answer (`x-accel-redirect`); Nginx turns it into the image bytes.

#### Public file by your own id

**Use case:** Same file, addressed the way your system knows it.

Request:
```bash
curl -i $API/v1/files/brand%2Flogo
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/jpeg
content-disposition: inline; filename="logo_md.jpg"; filename*=UTF-8''logo_md.jpg
x-accel-redirect: /_vault/public/site/assets/c5/c53ee08cccb149d989d37e662acf6cc9.md.jpg
cache-control: public, max-age=3600
content-length: 0
```

#### Public file: the original

Request:
```bash
curl -i "https://files.example.com/v1/files/c53ee08cccb149d989d37e662acf6cc9/logo.png?original=true"
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/png
content-disposition: inline; filename="logo.png"; filename*=UTF-8''logo.png
x-accel-redirect: /_vault/public/site/assets/c5/c53ee08cccb149d989d37e662acf6cc9
cache-control: public, max-age=3600
content-length: 0
```

#### Public file: another thumbnail size

Request:
```bash
curl -i "$API/v1/files/c53ee08cccb149d989d37e662acf6cc9?size=sm"
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/jpeg
content-disposition: inline; filename="logo_sm.jpg"; filename*=UTF-8''logo_sm.jpg
x-accel-redirect: /_vault/public/site/assets/c5/c53ee08cccb149d989d37e662acf6cc9.sm.jpg
cache-control: public, max-age=3600
content-length: 0
```

#### `original=true` on a temporary thumbnail link is ignored

**Use case:** The rendition was fixed when the link was created; the holder of the URL cannot upgrade it.

Request:
```bash
curl -i "https://files.example.com/v1/files/hbw5sC_qNqmP8UyWaG0ThxeZ3XlUhKPIx7VlzCksufw/vp.jpeg?original=true"
```

Response:
```http
HTTP/1.1 200 OK
content-type: image/jpeg
content-disposition: inline; filename="vp_md.jpg"; filename*=UTF-8''vp_md.jpg
x-accel-redirect: /_vault/private/hr/photos/2026/71/71633a5f04f34b62a99541ed971d7769.md.jpg
cache-control: private, no-store
content-length: 0
```

Still the `md` thumbnail.

#### A private file by its id: always the generic 404

**Use case:** Private files are only reachable through temporary links.

Request:
```bash
curl -i $API/v1/files/71633a5f04f34b62a99541ed971d7769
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

#### ...even with the API key

Request:
```bash
curl -i -H "Authorization: Bearer $KEY" $API/v1/files/71633a5f04f34b62a99541ed971d7769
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

## 9. Status: `GET /v1/files/status/{token or url}`

Look at a URL **without using it up**. Needs the API key (`401` without it). Unknown, expired, revoked and deleted-file links answer `404`.

#### A fresh one-time link

**Use case:** Before sending a link to a user, check it is still valid; or show "expires in..." in your UI.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/status/5GEX0qliTopRULR0GHLPPayUMZ4bEt917X5w-ymO1J0
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 246

{
  "valid": true,
  "permanent": false,
  "one_time": true,
  "claimed": false,
  "variant": "thumbnail",
  "size": "md",
  "disposition": null,
  "expires_at": 1796044089,
  "expires_in_secs": 300,
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg"
}
```

#### After a client opened it, by URL

**Use case:** `claimed: true`: only that client can use it again, until it expires.

Request:
```bash
curl -H "Authorization: Bearer $KEY" "$API/v1/files/status/https%3A%2F%2Ffiles.example.com%2Fv1%2Ffiles%2F5GEX0qliTopRULR0GHLPPayUMZ4bEt917X5w-ymO1J0%2Fvp.jpeg"
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 246

{
  "valid": true,
  "permanent": false,
  "one_time": true,
  "claimed": true,
  "variant": "thumbnail",
  "size": "md",
  "disposition": null,
  "expires_at": 1796047389,
  "expires_in_secs": 3600,
  "file_id": "71633a5f04f34b62a99541ed971d7769",
  "foreign_id": "/private/files/vp.jpeg"
}
```

#### A public file

**Use case:** Permanent: nothing to expire.

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/status/c53ee08cccb149d989d37e662acf6cc9
```

Response:
```http
HTTP/1.1 200 OK
content-type: application/json
content-length: 229

{
  "valid": true,
  "permanent": true,
  "one_time": false,
  "claimed": false,
  "variant": "thumbnail",
  "size": "md",
  "disposition": null,
  "expires_at": null,
  "expires_in_secs": null,
  "file_id": "c53ee08cccb149d989d37e662acf6cc9",
  "foreign_id": "brand/logo"
}
```

#### Without the API key

Request:
```bash
curl -i $API/v1/files/status/5GEX0qliTopRULR0GHLPPayUMZ4bEt917X5w-ymO1J0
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

#### Unknown link

Request:
```bash
curl -H "Authorization: Bearer $KEY" $API/v1/files/status/not-a-link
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

## 10. Health: `GET /healthz`

#### Health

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

## Errors

| Status | Meaning | Typical cause |
|---|---|---|
| 400 | Bad request | Invalid path/id/field, size not configured, thumbnail asked for a file that has none, permanent URL given to `revoke` |
| 401 | Unauthorized | Missing or wrong API key (`Authorization: Bearer <key>`) on a management endpoint |
| 403 | Forbidden | The client's IP is not in the allowlist for this class of endpoint |
| 404 | Not found | Unknown, deleted, unfinished or private id; unknown, expired, used, revoked or foreign link |
| 405 | Method not allowed | e.g. `GET /v1/files/revoke/...` with a valid key |
| 409 | Conflict | The id already exists; thumbnail could not be made; tus offset or checksum mismatch |
| 412 | Precondition failed | A resumable-upload `HEAD`/`PATCH`/`DELETE` without `Tus-Resumable: 1.0.0` |
| 413 | Payload too large | File above `upload.max_file_size`, or JSON body above 16 KB |
| 415 | Unsupported media type | tus `PATCH` without `Content-Type: application/offset+octet-stream` |
| 423 | Locked | Two requests are writing to the same resumable upload |
| 429 | Too many requests | Per-IP rate limit; wait `Retry-After` seconds |
| 503 | Unavailable | Link store (Valkey/Redis) down, or too many unfinished uploads. Retry later. |
| 507 | Insufficient storage | Free disk would drop below `upload.min_free_bytes` |

Management endpoints check, in this order: IP allowlist (`403`), rate limit (`429`), API key (`401`). Serving checks the download allowlist and rate limit only.

Examples of the most common errors:

#### 401: no key

Request:
```bash
curl -i "$API/v1/files/list?path=x"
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
curl -i -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=x"   # from 203.0.113.9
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
curl -i -H "Authorization: Bearer $KEY" "$API/v1/files/list?path=x"   # second request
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

**Use case:** Links fail closed and recover by themselves when Valkey is back.

Request:
```bash
curl -i -H "Authorization: Bearer $KEY" -d '{}' $API/v1/files/link/69ec5637ec264b66afc9fee4f2611efd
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

