# Integrating crate-vault with your applications

This guide shows how to connect an application to crate-vault: the general pattern that works for any
backend, ready-made clients (Python, Node, PHP), a step-by-step Frappe setup, and what an adapter for
another framework needs.

**What is tested and what is not**

| Piece | Status |
|---|---|
| HTTP API, links, thumbnails, resumable upload | Tested end to end (unit/HTTP tests, Nginx e2e, Docker stack) |
| Python client (`integrations/python`) | Tested against the live Docker stack, including an interrupted resumable upload |
| Node and PHP clients | Run against the live stack (upload, link, one-time rule, delete) |
| Frappe module (`integrations/frappe`) | My code is tested against a **stand-in** for the `frappe` module and the real server. It has **not** been run on a real Frappe bench. Treat it as a starting point and try it on staging first. |
| "Arc Framework" | I do not know this framework and have no documentation for it. See section 7. |

---

## 1. The model in one minute

```
 ┌────────┐  1. upload file          ┌────────────┐
 │ Your   │ ───────────────────────► │            │
 │ backend│ ◄─ file id + metadata ── │ crate-vault│
 │        │                          │            │
 │ (keeps │  3. user wants the file  │            │
 │ the id │  → check permission      │            │
 │ in its │  → mint a temporary link │            │
 │ own DB)│ ───────────────────────► │            │
 └───┬────┘ ◄──── url ────────────── └─────┬──────┘
     │ 4. redirect / return url            │
     ▼                                     │
 ┌────────┐  5. GET url (no API key)       ▼
 │ User's │ ◄──────────────────────── Nginx serves the bytes
 │ browser│
 └────────┘
```

* Your backend is the **only** thing that holds the API key and talks to the management API (`/v1/...`).
* You store the **file id** (32 hex characters) next to your own record. Never store the temporary URL.
* **Your** application decides who may see a file. crate-vault only hands out bytes to whoever holds a valid link.
* Users get a short-lived link only after your permission check, usually through a redirect endpoint in your backend.

### Rules that keep it secure

1. **Never put the API key in a browser, mobile app or public repository.** Anyone who has it can read every file.
2. **Mint links on demand**, at the moment of access, with a short TTL (1–5 minutes for downloads).
3. **Restrict the API by network**: set `ip_allowlist.upload` to your backend servers' addresses.
4. **One API key per integration**, so each can be revoked or rotated on its own.
5. **Serve files from a dedicated domain** (e.g. `files.example.com`).
6. **Delete the file in crate-vault when you delete your record**, otherwise it stays on disk.

---

## 2. API cheat sheet

The full reference, with a real request and response for every endpoint and error, is in [API.md](API.md).

All management calls need `Authorization: Bearer <api key>`. Errors are JSON: `{"error": "..."}`.

```bash
API=https://files.example.com; KEY=...

# Upload. path = at most 3 levels; private=1 (default) or 0 (public)
curl -H "Authorization: Bearer $KEY" -F path=hr/payslips/2026 -F private=1 -F file=@slip.pdf $API/v1/files
# -> {"id":"f74d…","visibility":"private","path":"hr/payslips/2026","name":"slip.pdf",
#     "content_type":"application/pdf","size":48213,"sha256":"…","kind":"other","thumbnail":"none"}

# Temporary link. Defaults: thumbnail for images/videos, original otherwise; ttl 300 s; one-time per server config
curl -H "Authorization: Bearer $KEY" -d '{"ttl_secs":120}' $API/v1/files/f74d…/links
# -> {"url":"https://files.example.com/d/<token>/slip.pdf","expires_at":…,"one_time":true,"variant":"original"}

# Explicit original of an image, reusable for 5 minutes
curl -H "Authorization: Bearer $KEY" -d '{"variant":"original","one_time":false}' $API/v1/files/f74d…/links

# Other thumbnail size (sm / md / lg by default)
curl -H "Authorization: Bearer $KEY" -d '{"size":"sm"}' $API/v1/files/f74d…/links

# Metadata, list a folder, delete, revoke a link, re-render thumbnails
curl -H "Authorization: Bearer $KEY" $API/v1/files/f74d…
curl -H "Authorization: Bearer $KEY" "$API/v1/files?path=hr/payslips/2026&private=1&recursive=false"
curl -H "Authorization: Bearer $KEY" -X DELETE $API/v1/files/f74d…
curl -H "Authorization: Bearer $KEY" -X DELETE $API/v1/links/<token>
curl -H "Authorization: Bearer $KEY" -X POST   $API/v1/files/f74d…/thumbnails
```

**Public files** (`private=0`) have a permanent URL, returned as `public_url` in the metadata:

* `…/p/<id>/<name>` serves the thumbnail for images/videos, `?size=sm` picks another size,
  `?original=1` serves the original.

**Large files:** use the resumable tus endpoint (`/v1/uploads`, tus 1.0, with the `Upload-Metadata` keys `path`,
`private`, `filename`, `filetype`, `sha256`). The Python client does this for you (`upload_resumable`); the Node and PHP
examples only do simple uploads.

A full list of endpoints is in [ARCHITECTURE.md](ARCHITECTURE.md#9-api-summary).

---

## 3. Choosing link settings

| Scenario | Settings |
|---|---|
| "Download" button for a private document | `one_time: true`, `ttl_secs: 60`, original. Mint in a redirect endpoint after the permission check. |
| Image shown in a page (avatar, gallery) | Thumbnail (the default). `one_time: false`, `ttl_secs` 300–900 so a page reload still works. |
| Same image in a long list | Public file with a permanent `/p/<id>` URL if it is not sensitive; otherwise mint links server-side when the list is rendered (there is no batch call, so make the calls in parallel). |
| Video playback | `one_time: false`, original, TTL longer than the video. Range requests (seeking) work. |
| Link in an email | `one_time: true`, the longest TTL you accept (up to `link.max_ttl_secs`). |
| Download manager / `curl -C -` resume | Keep the default `one_time_mode = "bound"`: the first client may resume for an hour. |

Remember that **images and videos give thumbnails unless you ask for the original**. For a "Download" button,
always request `original`.

With `one_time_mode = "bound"`, the first client to open the link owns it (same IP **and** browser
identifier). A link opened by a mail scanner or a link-preview bot first can therefore be "used up" for the
real user; HEAD requests do not count, but GET requests do. For email links consider `one_time: false`
with a short TTL.

---

## 4. Ready-made clients

All three expect `base_url` (your public URL, or an internal URL if your backend can reach crate-vault
directly) and the API key.

### Python (`integrations/python/crate_client.py`, needs `requests`)

```python
from crate_client import CrateClient, CrateError
crate = CrateClient("https://files.example.com", os.environ["CRATE_API_KEY"])

f = crate.upload("hr/payslips/2026", "/tmp/slip.pdf", private=True)        # small/medium files
f = crate.upload_resumable("videos/raw", "/data/clip.mov", private=True)   # large files: chunked, resumes after errors
link = crate.create_link(f["id"], ttl_secs=60, original=True)              # -> link["url"]
crate.delete(f["id"])
```

Run the live tests against your own install:

```bash
cd integrations/python
CRATE_URL=https://files.example.com CRATE_KEY=... python3 -m unittest -v test_crate_client
```

### Node 20+ (`integrations/node/crate.mjs`, no dependencies)

```js
import { CrateClient } from "./crate.mjs";
const crate = new CrateClient("https://files.example.com", process.env.CRATE_API_KEY);

const f = await crate.upload("hr/payslips/2026", "/tmp/slip.pdf");
const { url } = await crate.createLink(f.id, { ttlSecs: 60, original: true });
await crate.delete(f.id);
```

### PHP 8+ (`integrations/php/CrateClient.php`, needs curl)

```php
require 'CrateClient.php';
$crate = new CrateClient('https://files.example.com', getenv('CRATE_API_KEY'));

$f    = $crate->upload('hr/payslips/2026', '/tmp/slip.pdf');
$link = $crate->createLink($f['id'], ttlSecs: 60, original: true);   // $link['url']
$crate->delete($f['id']);
```

### Any other language

You need three HTTP calls: **upload** (multipart POST), **create link** (JSON POST) and **delete**. Use the
curl examples in section 2 as the contract. For files over ~100 MB, implement tus (or run the Python client
as a small helper) so that interrupted uploads resume.

---

## 5. Integration pattern: the "download gateway"

Add one endpoint to your application that checks permission and then redirects:

```
GET /files/<your-record-id>/download
  1. authenticate the user (your session / token)
  2. check the user may read this record        ← your rules
  3. look up the stored crate file id
  4. link = crate.create_link(file_id, ttl_secs=60, original=True)
  5. respond 302 Location: link.url
```

Python-style pseudocode (works in Flask, Django, FastAPI, Frappe, etc.):

```python
def download(request, record_id):
    record = Record.objects.get(id=record_id)
    if not request.user.can_read(record):
        raise PermissionDenied
    url = crate.create_link(record.crate_file_id, ttl_secs=60, original=True)["url"]
    return redirect(url)
```

And on upload:

```python
def save_attachment(record, uploaded_file):
    meta = crate.upload(f"myapp/{record.kind}", uploaded_file.path, private=True, filename=uploaded_file.name)
    record.crate_file_id = meta["id"]       # the only thing you keep
    record.save()
```

Notes:

* **Uploads from the browser** go through your backend. The API key cannot be given to a browser, and
  crate-vault does not (yet) issue pre-signed upload URLs. For big files, have your backend stream them on with the
  resumable client. If you need direct browser uploads, that is a feature to add; ask.
* **Retries:** 429 and 503 are safe to retry for reads and link creation (the Python client does this, honouring
  `Retry-After`; the Node and PHP examples do not, so add it). Uploads are not idempotent: if an upload times out, check with `list` before repeating, or use
  the resumable upload, which continues instead of restarting. The response contains a `sha256` you can compare.
* **Consistency:** write the file id to your database only after the upload succeeds. If your transaction
  rolls back after the upload, delete the orphan file (`crate.delete`), or run a periodic job comparing `list`
  results against your records.
* **Internal URLs:** if your backend can reach crate-vault directly (same network), you may use an internal
  `base_url` for the API. The links it returns always contain the public URL (`public_base_url`), which is
  what users need.

---

## 6. Frappe / ERPNext

The module in `integrations/frappe/crate_storage` does four things:

* when a **File** is created, queues a background job that copies it to crate-vault and stores the id in a new
  field `crate_file_id`;
* when a File is deleted, removes it from crate-vault;
* `crate_storage.api.download?file_name=<File name>`: checks Frappe permissions, then **redirects** to a fresh
  60-second link (the original file);
* `crate_storage.api.get_link`: returns a link as JSON, with `original=0` giving a thumbnail for images.

**What this does not do (yet):** Frappe's own screens still point at Frappe's local copy of an attachment
(`/files/...`, `/private/files/...`). This setup copies files to crate-vault and gives you permission-checked
downloads from it; it does not hide or delete the local copies. Replacing Frappe's own file serving is a
separate step that depends on your Frappe version, so try it on a staging copy before deciding.

### Steps

1. **Create or choose a custom app** (`bench new-app crate_storage`, or use an existing one). Copy these into
   the app's Python package folder (`apps/crate_storage/crate_storage/`):

   ```bash
   cp integrations/frappe/crate_storage/{common,events,api,install}.py apps/crate_storage/crate_storage/
   cp integrations/python/crate_client.py apps/crate_storage/crate_storage/
   ```

   Add `requests` to the app's `requirements.txt` if it is not already available in your bench.

2. **Add the hooks** from `integrations/frappe/hooks_snippet.py` to the app's `hooks.py`:

   ```python
   after_install = "crate_storage.install.after_install"
   doc_events = {"File": {"after_insert": "crate_storage.events.after_insert",
                          "on_trash": "crate_storage.events.on_trash"}}
   ```

3. **Install and configure** (the API key goes into the site config, which is not in git):

   ```bash
   bench --site yoursite install-app crate_storage       # also adds the Crate File ID field to File
   # (app already installed? run: bench --site yoursite execute crate_storage.install.after_install)
   bench --site yoursite set-config crate_url https://files.example.com
   bench --site yoursite set-config crate_api_key <your API key>
   bench restart
   ```

4. **Try it** on a staging site:
   * attach a file to any document; after the background worker has run, open the File record and check that
     **Crate File ID** is filled;
   * call the download endpoint with a logged-in session:
     `https://yoursite/api/method/crate_storage.api.download?file_name=<File name>` (you get a 302 to
     `files.example.com`);
   * log in as a user without access to the attached document: the call must be refused.

5. **Existing files:** run `bench --site yoursite execute crate_storage.events.backfill` repeatedly (each call
   queues 200 files and prints how many it queued) until it prints `0`. Local copies are not removed.

Where files go: `<site name>/<attached DocType>`, e.g. `erp.example.com/Salary-Slip`. Frappe's private/public
flag becomes crate-vault's `private` flag. In `site_config.json` you may also set `crate_large_file_bytes`
(default 50 MB): larger files use the resumable upload.

The glue uses these Frappe features: `doc_events`, `frappe.enqueue`, `File.get_full_path()`,
`Document.check_permission`, `frappe.whitelist`, and a `redirect` response type. They exist in current Frappe
versions, but I could not run them here: check them against your version.

### Using it from other Frappe code

```python
from crate_storage.common import client
link = client().create_link(file_doc.crate_file_id, ttl_secs=300, size="sm")   # thumbnail for a portal page
```

---

## 7. "Arc Framework" and other frameworks

I do not know the Arc Framework, and I do not want to guess its API. What I can give you is exactly what any
adapter needs, so that someone (or I, if you share Arc's docs or repository and its language) can write it in
an hour:

| Arc must... | By calling |
|---|---|
| Store a file when a record is saved | `POST /v1/files` (or tus for large files); keep the returned `id` on the record |
| Show or download a file | permission check in Arc, then `POST /v1/files/{id}/links`, then redirect to the `url` |
| Show an image preview | the same call without `variant`: images/videos return a thumbnail by default |
| Remove a file when its record is deleted | `DELETE /v1/files/{id}` |
| Move a file | not supported; upload the new one, then delete the old one |
| Keep the secret safe | read the API key from Arc's server-side secret/config store, never expose it to the client |

Where to hook it, in any framework:

1. the **file-field save** hook (upload, store the id);
2. the **file-field read/render** hook (mint a link when rendering);
3. the **record delete** hook (delete the file);
4. optionally a **background job** to copy existing files over and to remove orphans.

Send me: the language and version, how Arc models file or attachment fields, how it handles permissions, and
where its server-side settings live, and I will write and test an adapter the same way as the Python client.

---

## 8. Testing your integration

```bash
scripts/smoke-test.sh https://files.example.com <api key>    # server-side health of crate-vault itself
```

Then check, in your own application:

* [ ] a user with access can download; a user without access gets refused **before** any link is minted;
* [ ] the same link opened from another browser/IP gets 404 (when `one_time` is on);
* [ ] an image shows as a thumbnail by default, and "Download" gives the original;
* [ ] deleting the record removes the file (`GET /v1/files/{id}` returns 404);
* [ ] an upload of a file larger than your usual maximum is refused with a clear message (413 / `upload.max_file_size`);
* [ ] your code behaves when crate-vault returns 429 or 503 (retry, then show a friendly error);
* [ ] the API key is not in any log, response, or client-side bundle.
