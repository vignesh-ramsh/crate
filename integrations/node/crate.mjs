// Minimal crate-vault client for Node 20+ (no dependencies; uses the built-in fetch).
// Run it on your SERVER: the API key must never reach a browser.
//
// Every `id` argument is the file id (a UUIDv4) or the id you gave at upload; it is percent-encoded
// for you, so ids with slashes, spaces or Unicode work.
import { createHash } from "node:crypto";
import { openAsBlob } from "node:fs";
import { basename } from "node:path";

export class CrateError extends Error {
  constructor(status, message, retryAfter) {
    super(`crate-vault ${status}: ${message}`);
    this.status = status;
    this.retryAfter = retryAfter;
  }
}

const enc = encodeURIComponent;
const TUS = { "Tus-Resumable": "1.0.0" };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export class CrateClient {
  constructor(baseUrl, apiKey) {
    this.base = baseUrl.replace(/\/+$/, "");
    this.headers = { Authorization: `Bearer ${apiKey}` };
  }

  async #raw(method, path, { json, form, headers = {}, body } = {}) {
    const init = { method, headers: { ...this.headers, ...headers } };
    if (json !== undefined) {
      init.body = JSON.stringify(json);
      init.headers["Content-Type"] = "application/json";
    }
    if (form) init.body = form;
    if (body !== undefined) init.body = body;
    return fetch(path.startsWith("http") ? path : this.base + path, init);
  }

  async #json(method, path, opts) {
    const r = await this.#raw(method, path, opts);
    if (r.status === 204) return null;
    const body = await r.json().catch(() => ({}));
    if (!r.ok) throw new CrateError(r.status, body.error ?? r.statusText, r.headers.get("retry-after"));
    return body;
  }

  /**
   * Resumable (chunked) upload, the default way to store a file. `file` is a path or a Blob.
   * Options: { id, private, filename, contentType, chunkSize, verifySha256, maxRetries }.
   * With `id`: an interrupted earlier attempt is continued; an identical finished one is returned;
   * different content under the same id rejects with status 409.
   */
  async upload(path, file, { id, private: isPrivate = true, filename, contentType, chunkSize = 8 << 20, verifySha256 = true, maxRetries = 5 } = {}) {
    const blob = typeof file === "string" ? await openAsBlob(file) : file;
    const name = filename ?? (typeof file === "string" ? basename(file) : "file");
    const md = { path, private: isPrivate ? "1" : "0", filename: name, filetype: contentType ?? blob.type ?? "" };
    if (id) md.id = id;
    let sha;
    if (verifySha256) {
      const h = createHash("sha256");
      for await (const part of blob.stream()) h.update(part);
      sha = md.sha256 = h.digest("hex");
    }
    const metadata = Object.entries(md).filter(([, v]) => v !== "").map(([k, v]) => `${k} ${Buffer.from(v).toString("base64")}`).join(",");

    const r = await this.#raw("POST", "/v1/files", { headers: { ...TUS, "Upload-Length": String(blob.size), "Upload-Metadata": metadata } });
    if (r.status === 409 && id) return this.#continue(id, blob, sha, chunkSize, maxRetries);
    const created = await r.json().catch(() => ({}));
    if (r.status !== 201) throw new CrateError(r.status, created.error ?? r.statusText, r.headers.get("retry-after"));
    if (blob.size === 0) return this.info(created.file_id);
    return this.#send(created.file_id, blob, 0, chunkSize, maxRetries);
  }

  async #continue(id, blob, sha, chunkSize, maxRetries) {
    const h = await this.#raw("HEAD", `/v1/files/upload/${enc(id)}`, { headers: TUS });
    if (h.status === 404) throw new CrateError(409, "a file with this id already exists");
    if (!h.ok) throw new CrateError(h.status, "cannot resume");
    const fileId = h.headers.get("crate-file-id");
    const offset = Number(h.headers.get("upload-offset"));
    const length = Number(h.headers.get("upload-length"));
    if (offset === length) {
      const existing = await this.info(fileId);
      if (sha && existing.sha256 === sha) return existing;
      throw new CrateError(409, "a file with this id already exists with different content");
    }
    if (length !== blob.size) throw new CrateError(409, "an unfinished upload with this id has a different size");
    return this.#send(fileId, blob, offset, chunkSize, maxRetries);
  }

  async #send(fileId, blob, offset, chunkSize, maxRetries) {
    const url = `/v1/files/upload/${fileId}`;
    let failures = 0;
    for (;;) {
      try {
        const r = await this.#raw("PATCH", url, {
          headers: { ...TUS, "Upload-Offset": String(offset), "Content-Type": "application/offset+octet-stream" },
          body: blob.slice(offset, offset + chunkSize),
        });
        if (r.status !== 204) {
          const body = await r.json().catch(() => ({}));
          if (r.status === 409 && /Upload-Offset mismatch/.test(body.error ?? "")) throw new TypeError("offset mismatch");
          throw new CrateError(r.status, body.error ?? r.statusText, r.headers.get("retry-after"));
        }
        offset = Number(r.headers.get("upload-offset"));
        failures = 0;
        if (r.headers.get("crate-file-id")) return this.info(fileId);
      } catch (e) {
        if (e instanceof CrateError || ++failures > maxRetries) throw e;
        await sleep(Math.min(2 ** failures * 1000, 15000));
        const h = await this.#raw("HEAD", url, { headers: TUS });   // ask where the server is
        if (!h.ok) throw new CrateError(h.status, "cannot resume");
        offset = Number(h.headers.get("upload-offset"));
        if (offset === blob.size && !h.headers.get("upload-expires")) return this.info(fileId);
      }
    }
  }

  /** One-request upload (not resumable): fine for small files. */
  async uploadMultipart(path, file, { id, private: isPrivate = true, filename } = {}) {
    const blob = typeof file === "string" ? await openAsBlob(file) : file;
    const form = new FormData();
    form.set("path", path);
    form.set("private", isPrivate ? "1" : "0");
    if (id) form.set("id", id);
    form.set("file", blob, filename ?? (typeof file === "string" ? basename(file) : "file"));
    return this.#json("POST", "/v1/files", { form });
  }

  info(id) { return this.#json("GET", `/v1/files/info/${enc(id)}`); }
  delete(id) { return this.#json("DELETE", `/v1/files/${enc(id)}`); }
  regenerateThumbnails(id) { return this.#json("POST", `/v1/files/thumbnails/${enc(id)}`); }

  /** One page of a folder: { path, folders: [{name, path}], files: [...], next_cursor }. */
  list(path = "", { private: isPrivate, limit, cursor, thumbs, size, ttlSecs } = {}) {
    const q = new URLSearchParams({ path });
    if (isPrivate !== undefined) q.set("private", isPrivate ? "1" : "0");
    if (limit) q.set("limit", String(limit));
    if (cursor) q.set("cursor", cursor);
    if (thumbs) q.set("thumbs", "true");
    if (size) q.set("size", size);
    if (ttlSecs) q.set("ttl_secs", String(ttlSecs));
    return this.#json("GET", `/v1/files/list?${q}`);
  }

  /** A URL for the file. Private files get a temporary link; a public file gets its permanent URL
   *  unless you pass ttlSecs or oneTime. Images/videos give a thumbnail unless { original: true }. */
  createLink(id, { ttlSecs, oneTime, original, size, disposition } = {}) {
    const json = {};
    if (ttlSecs !== undefined) json.ttl_secs = ttlSecs;
    if (oneTime !== undefined) json.one_time = oneTime;
    if (original) json.original = true;
    if (size) json.size = size;
    if (disposition) json.disposition = disposition;
    return this.#json("POST", `/v1/files/link/${enc(id)}`, { json });
  }

  revoke(tokenOrUrl) { return this.#json("DELETE", `/v1/files/revoke/${enc(tokenOrUrl)}`); }
  /** Look at a link without using it up. */
  status(tokenOrUrl) { return this.#json("GET", `/v1/files/status/${enc(tokenOrUrl)}`); }
}
