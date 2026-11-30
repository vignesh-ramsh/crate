# Integrating crate-vault with your applications

This guide shows how to connect an application to crate-vault: the general pattern that works for any
backend, the ready-made clients (Python, Node, PHP), a step-by-step Frappe setup, and what an adapter for
another framework needs. Every endpoint with real sample requests and responses is in [API.md](API.md).

**What is tested and what is not**

| Piece | Status |
|---|---|
| HTTP API, ids, links, thumbnails, resumable upload, soft delete and purge | Tested end to end: unit and HTTP tests, a script that runs the real binary behind real Nginx (61 checks), and the Docker stack |
| Python, Node and PHP clients | Run against the live server, directly and through the Docker stack's Nginx: upload (including an interrupted one), own ids, links, status, revoke, browsing, soft delete |
| Frappe module (`integrations/frappe`) | My code is tested against a **stand-in** for the `frappe` module and the real server. It has **not** been run on a real Frappe bench. Treat it as a starting point and try it on staging first. |
| "Arc Framework" | I do not know this framework and have no documentation for it. See section 7. |

---

## 1. The model in one minute

```
 ┌────────┐  1. upload (your id: "/private/files/vp.pdf")  ┌────────────┐
 │ Your   │ ─────────────────────────────────────────────► │            │
 │ backend│ ◄────── file_id + foreign_id (= your id) ───── │ crate-vault│
 │        │                                                │            │
 │ (knows │  3. user wants the file                        │            │
 │ its own│  → check permission                            │            │
 │ id)    │  → POST /v1/files/link/<your id>               │            │
 │        │ ─────────────────────────────────────────────► │            │
 └───┬────┘ ◄───────────── url ─────────────────────────── └─────┬──────┘
     │ 4. redirect / return the url                              │
     ▼                                                           │
 ┌────────┐  5. GET url (no API key)                             ▼
 │ User's │ ◄───────────────────────────────────── Nginx sends the bytes
 │ browser│
 └────────┘
```

* Your backend is the **only** thing that holds the API key and calls the management endpoints.
* **You do not have to store our ids.** Pass your own id at upload (Frappe's `file_url`, a database key, a path)
  and use it in every later call. We return our `file_id` too if you prefer it.
* **Your** application decides who may see a file. crate-vault hands out bytes to whoever holds a valid link
  (or, for public files, the URL).
* **Private files are never reachable by id.** Only temporary links serve them. Public files are served by id.
* Users get a short-lived link only after your permission check, usually through a redirect endpoint in your backend.

### Rules that keep it secure

1. **Never put the API key in a browser, mobile app or public repository.** Anyone who has it can read every file.
2. **Create links on demand**, at the moment of access, with a short TTL (1–5 minutes for downloads).
3. **Restrict the API by network**: set `ip_allowlist.upload` to your backend servers' addresses.
4. **One API key per integration**, so each can be revoked or rotated on its own.
5. **Serve files from a dedicated domain** (e.g. `files.example.com`).
6. **Delete the file in crate-vault when you delete your record.** Deletion is soft: the file is gone at once and
   the server removes the bytes after its retention period (`purge.retention_days`, default 30).
7. **Percent-encode ids in URLs.** The clients do it for you.

---

## 2. Ids, in short

| You upload with `id` | `file_id` in the response | `foreign_id` in the response |
|---|---|---|
| nothing | generated | `null` |
| a UUIDv4 | **that UUID** | `null` |
| `/private/files/vp.jpeg` (anything else) | generated | `/private/files/vp.jpeg` |

* The id is **unique across the vault**: uploading an id that exists is always `409`. After you delete a file,
  its id is free again immediately.
* Every `{id}` argument accepts either of the two ids. Public URLs contain the `file_id`, never your id.
* Details and rules (length, characters, route words): [API.md](API.md#the-id-one-argument-for-everything).

---

## 3. Choosing link settings

| Scenario | Request to `POST /v1/files/link/{id}` |
|---|---|
| "Download" button for a private document | `{"ttl_secs": 60, "original": true}`; create it in a redirect endpoint after the permission check. Add `?dwn=true` to the URL to force a download. |
| Image shown in a page (avatar, gallery) | `{"one_time": false, "ttl_secs": 600}` (a thumbnail, the default for images). Reusable, so a page reload works. |
| Same image in a long list | `GET /v1/files/list?path=...&thumbs=true` returns a reusable `thumbnail_url` for every image on the page (one call). Or make the file public and use its permanent URL. |
| A public image on a web page | `{}`: a public file returns its permanent URL (`permanent: true`). |
| Video playback | `{"original": true, "one_time": false, "ttl_secs": 7200}`. Range requests (seeking) work. |
| Link in an email | `{"one_time": true, "ttl_secs": 86400, "original": true}` (up to `link.max_ttl_secs`). |
| Download manager / `curl -C -` resume | Keep the default `one_time_mode = "bound"`: the first client may resume until the link expires. |

**Images and videos give a thumbnail unless you ask for the original** (`original: true`): for a "Download"
button always ask for it.

**Public files:** a link request without `ttl_secs` and `one_time` returns the permanent URL; with either key you
get a temporary link instead. A permanent URL cannot be revoked.

With `one_time_mode = "bound"`, the first client to open the link owns it (same IP **and** browser identifier).
A link opened first by a mail scanner or link-preview bot can therefore be "used up" for the real user. `HEAD`
requests and the `status` endpoint do not count, but `GET` does. For email links consider `one_time: false`
with a short TTL.

---

## 4. Ready-made clients

All three take `base_url` (your public URL, or an internal URL if your backend can reach crate-vault directly)
and the API key. They percent-encode ids for you and upload **resumably by default**: the file is sent in chunks,
and after a network error the client asks the server where it stands and sends only what is missing.

With an `id`, a restarted job simply calls `upload` again: an interrupted upload is **continued**, an upload that
already finished with identical content returns the existing file, and different content under that id
raises a `409` error.

### Python (`integrations/python/crate_client.py`, needs `requests`)

```python
from crate_client import CrateClient, CrateError
crate = CrateClient("https://files.example.com", os.environ["CRATE_API_KEY"])

f = crate.upload("hr/payslips/2026", "/tmp/slip.pdf", id="/private/files/slip.pdf")   # resumable
f["file_id"], f["foreign_id"]                                      # ours, and yours

link = crate.create_link("/private/files/slip.pdf", ttl_secs=60, original=True)       # your id works
link["url"]
crate.status(link["url"])                                          # without using it up
crate.revoke(link["url"])

page = crate.list("hr")                                            # {"folders": [...], "files": [...], "next_cursor"}
for file in crate.iter_files("hr/payslips/2026"): ...
crate.delete("/private/files/slip.pdf")                            # soft delete
```

Small files can use `crate.upload_multipart(...)` (one request, not resumable).

### Node 20+ (`integrations/node/crate.mjs`, no dependencies)

```js
import { CrateClient } from "./crate.mjs";
const crate = new CrateClient("https://files.example.com", process.env.CRATE_API_KEY);

const f = await crate.upload("hr/payslips/2026", "/tmp/slip.pdf", { id: "/private/files/slip.pdf" });
const { url } = await crate.createLink("/private/files/slip.pdf", { ttlSecs: 60, original: true });
await crate.delete("/private/files/slip.pdf");
```

### PHP 8+ (`integrations/php/CrateClient.php`, needs curl)

```php
require 'CrateClient.php';
$crate = new CrateClient('https://files.example.com', getenv('CRATE_API_KEY'));

$f    = $crate->upload('hr/payslips/2026', '/tmp/slip.pdf', id: '/private/files/slip.pdf');
$link = $crate->createLink('/private/files/slip.pdf', ttlSecs: 60, original: true);   // $link['url']
$crate->delete('/private/files/slip.pdf');
```

The Node and PHP examples do not retry on `429`/`503` (the Python client does, honouring `Retry-After`); add that
if your traffic can hit the rate limit.

Run the live tests against your own install (use a server in `delivery = "direct"` mode, or behind Nginx, whose
`public_base_url` equals the URL you test, and avoid running several suites within the same few seconds: they
share one IP address and the per-IP rate limit):

```bash
cd integrations/python && CRATE_URL=https://files.example.com CRATE_KEY=... python3 -m unittest -v test_crate_client
cd integrations/node   && CRATE_URL=... CRATE_KEY=... node test.mjs
cd integrations/php    && CRATE_URL=... CRATE_KEY=... php test.php
```

### Any other language

You need these HTTP calls (curl versions in [API.md](API.md)): **upload** (resumable tus `POST /v1/files` +
`PATCH /v1/files/upload/{id}`, or multipart for small files), **link** (`POST /v1/files/link/{id}`) and **delete**
(`DELETE /v1/files/{id}`). Implement resumable upload (tus) for large files, so interrupted uploads continue.
Any [tus client library](https://tus.io/implementations) works against `POST /v1/files`.

---

## 5. Integration pattern: the "download gateway"

Add one endpoint to your application that checks permission and then redirects:

```
GET /files/<your-record-id>/download
  1. authenticate the user (your session / token)
  2. check the user may read this record        ← your rules
  3. look up the id you stored (your own id, or ours)
  4. link = crate.create_link(id, ttl_secs=60, original=True)
  5. respond 302 Location: link.url
```

```python
def download(request, record_id):
    record = Record.objects.get(id=record_id)
    if not request.user.can_read(record):
        raise PermissionDenied
    url = crate.create_link(record.file_key, ttl_secs=60, original=True)["url"]
    return redirect(url)
```

And on upload:

```python
def save_attachment(record, uploaded_file):
    # your own, stable key; resumable; safe to call again after a crash
    meta = crate.upload(f"myapp/{record.kind}", uploaded_file.path, id=f"myapp:{record.pk}:{uploaded_file.name}",
                        private=True, filename=uploaded_file.name)
    record.file_key = meta["foreign_id"]
    record.save()
```

Notes:

* **Replacing a file:** upload a new file under the same id after deleting the old one (the id is free
  immediately), or use a new id (e.g. with a version) and delete the old file.
* **Uploads from the browser** go through your backend. The API key cannot be given to a browser, and
  crate-vault does not (yet) issue pre-signed upload URLs. For big files, have your backend stream them on with a
  resumable client. If you need direct browser uploads, that is a feature to add.
* **Retries:** `429`/`503` are safe to retry for reads and link creation. For uploads, use your own `id`: a retry
  continues or returns the existing file instead of creating a duplicate.
* **Consistency:** call `upload` before you write the record, or both in one job. If your database write fails after
  the upload, delete the file (`delete(id)`), or reconcile with `list`.
* **Browsing UI:** `GET /v1/files/list?path=...` gives you folders and files for a file-manager screen; add
  `thumbs=true` for image previews.
* **Internal URLs:** if your backend can reach crate-vault directly, use an internal `base_url` for API calls. The
  URLs it returns always contain the public URL (`public_base_url`), which is what users need.

---

## 6. Frappe / ERPNext

The module in `integrations/frappe/crate_storage` does four things:

* when a **File** is created, queues a background job that **uploads it resumably**, using Frappe's own
  identifier (`file_url`, e.g. `/private/files/vp.jpeg`) as the id, and stores our `file_id` in a new field
  `crate_file_id`;
* when a File is deleted, soft-deletes it in crate-vault (unless another File document still uses the same stored
  file; Frappe stores identical content once and several File documents may share one `file_url`);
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
flag becomes crate-vault's `private` flag. Because `file_url` is the id, you can also address a file straight
from Frappe code without the custom field:

```python
from crate_storage.common import client
link = client().create_link(file_doc.file_url, ttl_secs=300, size="sm")    # thumbnail for a portal page
```

If Frappe changes a File's `file_url` (for example when a private file is made public), the stored id no longer
matches it; the `crate_file_id` field stays correct, so prefer it for lookups.

The glue uses these Frappe features: `doc_events`, `frappe.enqueue`, `File.get_full_path()`,
`Document.check_permission`, `frappe.whitelist`, and a `redirect` response type. They exist in current Frappe
versions, but I could not run them here: check them against your version.

---

## 7. "Arc Framework" and other frameworks

I do not know the Arc Framework, and I do not want to guess its API. What I can give you is exactly what any
adapter needs, so that someone (or I, if you share Arc's docs or repository and its language) can write it in
an hour:

| Arc must... | By calling |
|---|---|
| Store a file when a record is saved | `POST /v1/files` (resumable), with `id` = a stable key you can rebuild later |
| Show or download a file | permission check in Arc, then `POST /v1/files/link/{id}`, then redirect to the `url` |
| Show an image preview | the same call without `original`: images/videos return a thumbnail by default |
| Browse folders in a UI | `GET /v1/files/list?path=...` |
| Remove a file when its record is deleted | `DELETE /v1/files/{id}` |
| Replace a file | delete it, upload the new one under the same id |
| Keep the secret safe | read the API key from Arc's server-side secret/config store, never expose it to the client |

Where to hook it, in any framework:

1. the **file-field save** hook (upload with a stable id);
2. the **file-field read/render** hook (create a link when rendering);
3. the **record delete** hook (delete the file);
4. optionally a **background job** to copy existing files over.

Send me: the language and version, how Arc models file or attachment fields, how it handles permissions, and
where its server-side settings live, and I will write and test an adapter the same way as the Python client.

---

## 8. Testing your integration

```bash
scripts/smoke-test.sh https://files.example.com <api key>    # server-side health of crate-vault itself
```

Then check, in your own application:

* [ ] a user with access can download; a user without access gets refused **before** any link is created;
* [ ] the same link opened from another browser/IP gets 404 (when `one_time` is on);
* [ ] an image shows as a thumbnail by default, and "Download" gives the original;
* [ ] uploading the same id twice does not create a duplicate (409, or the existing file when you used `upload`);
* [ ] deleting the record removes the file (`GET /v1/files/info/{id}` returns 404);
* [ ] an upload of a file larger than your usual maximum is refused with a clear message (413 / `upload.max_file_size`);
* [ ] your code behaves when crate-vault returns 429 or 503 (retry, then show a friendly error);
* [ ] the API key is not in any log, response, or client-side bundle.
