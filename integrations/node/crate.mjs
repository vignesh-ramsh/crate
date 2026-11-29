// Minimal crate-vault client for Node 20+ (no dependencies; uses built-in fetch).
// Run it on your SERVER: the API key must never reach a browser.
import { openAsBlob } from "node:fs";
import { basename } from "node:path";

export class CrateError extends Error {
  constructor(status, message, retryAfter) {
    super(`crate-vault ${status}: ${message}`);
    this.status = status;
    this.retryAfter = retryAfter;
  }
}

export class CrateClient {
  constructor(baseUrl, apiKey) {
    this.base = baseUrl.replace(/\/+$/, "");
    this.headers = { Authorization: `Bearer ${apiKey}` };
  }

  async #call(method, path, { json, form } = {}) {
    const init = { method, headers: { ...this.headers } };
    if (json !== undefined) {
      init.body = JSON.stringify(json);
      init.headers["Content-Type"] = "application/json";
    }
    if (form) init.body = form;
    const r = await fetch(this.base + path, init);
    if (r.status === 204) return null;
    const body = await r.json().catch(() => ({}));
    if (!r.ok) throw new CrateError(r.status, body.error ?? r.statusText, r.headers.get("retry-after"));
    return body;
  }

  /** file: a path (streamed from disk) or a Blob. */
  async upload(path, file, { private: isPrivate = true, filename } = {}) {
    const blob = typeof file === "string" ? await openAsBlob(file) : file;
    const form = new FormData();
    form.set("path", path);
    form.set("private", isPrivate ? "1" : "0");
    form.set("file", blob, filename ?? (typeof file === "string" ? basename(file) : "file"));
    return this.#call("POST", "/v1/files", { form });
  }

  get(id) { return this.#call("GET", `/v1/files/${id}`); }
  delete(id) { return this.#call("DELETE", `/v1/files/${id}`); }
  list(path, { private: isPrivate = true, recursive = false } = {}) {
    const q = new URLSearchParams({ path, private: isPrivate ? "1" : "0", recursive: String(recursive) });
    return this.#call("GET", `/v1/files?${q}`);
  }

  /** Images/videos give a thumbnail unless { original: true }. */
  createLink(id, { ttlSecs, oneTime, original, size, disposition } = {}) {
    const json = {};
    if (ttlSecs !== undefined) json.ttl_secs = ttlSecs;
    if (oneTime !== undefined) json.one_time = oneTime;
    if (original) json.variant = "original";
    if (size) json.size = size;
    if (disposition) json.disposition = disposition;
    return this.#call("POST", `/v1/files/${id}/links`, { json });
  }
}
