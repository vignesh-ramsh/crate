"""Minimal Python client for crate-vault. Only dependency: ``requests``.

    from crate_client import CrateClient
    crate = CrateClient("https://files.example.com", api_key)

    f = crate.upload("hr/payslips/2026", "/tmp/slip.pdf", id="/private/files/slip.pdf")  # resumable
    f["file_id"], f["foreign_id"]                                   # ours, and the id you passed
    link = crate.create_link("/private/files/slip.pdf", ttl_secs=60)   # your id works everywhere
    link["url"]

Run this on your SERVER. The API key must never reach a browser or mobile app.

Every `id` argument accepts the file id (a UUIDv4) or the id you gave at upload; the client
percent-encodes it, so ids with slashes, spaces or Unicode are fine.
"""

from __future__ import annotations

import base64
import hashlib
import io
import mimetypes
import os
import time
from typing import BinaryIO, Iterator, Optional, Union
from urllib.parse import quote, urljoin, urlparse

import requests

FileLike = Union[str, os.PathLike, bytes, BinaryIO]
RETRY_STATUSES = (429, 503)
TUS = {"Tus-Resumable": "1.0.0"}


class CrateError(Exception):
    def __init__(self, status: int, message: str, retry_after: Optional[int] = None):
        super().__init__(f"crate-vault {status}: {message}")
        self.status = status
        self.message = message
        self.retry_after = retry_after


def _enc(value: str) -> str:
    """One whole id (or token, or URL) as a single URL path segment."""
    return quote(value, safe="")


class CrateClient:
    def __init__(self, base_url: str, api_key: str, timeout: float = 30.0, session: Optional[requests.Session] = None):
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout
        self.http = session or requests.Session()
        self.http.headers["Authorization"] = f"Bearer {api_key}"

    # ---- plumbing -------------------------------------------------------------------------

    def _request(self, method: str, path: str, *, retries: int = 0, **kw) -> requests.Response:
        """``retries`` applies only to 429/503, which are safe to repeat for idempotent calls."""
        url = path if path.startswith("http") else self.base_url + path
        for attempt in range(retries + 1):
            r = self.http.request(method, url, timeout=self.timeout, **kw)
            if r.status_code in RETRY_STATUSES and attempt < retries:
                time.sleep(min(int(r.headers.get("Retry-After", "1") or 1), 10))
                continue
            return r
        raise AssertionError("unreachable")

    @staticmethod
    def _check(r: requests.Response, ok=(200, 201, 204)) -> requests.Response:
        if r.status_code in ok:
            return r
        try:
            msg = r.json().get("error", r.text)
        except ValueError:
            msg = r.text[:200]
        ra = r.headers.get("Retry-After")
        raise CrateError(r.status_code, msg, int(ra) if ra and ra.isdigit() else None)

    @staticmethod
    def _open(file: FileLike, filename: Optional[str]):
        """Returns (file object, filename, size, should_close)."""
        if isinstance(file, (bytes, bytearray)):
            return io.BytesIO(file), filename or "file", len(file), True
        if isinstance(file, (str, os.PathLike)):
            fh = open(file, "rb")
            return fh, filename or os.path.basename(os.fspath(file)), os.fstat(fh.fileno()).st_size, True
        fh = file
        size = None
        try:
            pos = fh.tell()
            size = fh.seek(0, os.SEEK_END) - pos
            fh.seek(pos)
        except (OSError, AttributeError, ValueError):
            pass
        return fh, filename or os.path.basename(getattr(fh, "name", "") or "file"), size, False

    # ---- uploading ------------------------------------------------------------------------

    def upload(self, path: str, file: FileLike, *, id: Optional[str] = None, private: bool = True,
               filename: Optional[str] = None, content_type: Optional[str] = None,
               chunk_size: int = 8 * 1024 * 1024, verify_sha256: bool = True, max_retries: int = 5) -> dict:
        """Resumable (chunked) upload: the default way to store a file. Network errors are retried by
        asking the server where it stands, so only the missing part is sent again.

        ``id`` is your own id for the file (optional). If an earlier attempt with the same ``id`` was
        interrupted, it is **continued**; if that attempt already finished with identical content, the
        existing file is returned. Different content under an existing ``id`` raises ``CrateError(409)``.
        Needs a seekable file, a path, or bytes.
        """
        fh, name, size, close = self._open(file, filename)
        try:
            if size is None:
                raise ValueError("upload needs a seekable file, a path or bytes")
            base, sha = fh.tell(), None
            ctype = content_type or mimetypes.guess_type(name)[0] or "application/octet-stream"
            md = {"path": path, "private": "1" if private else "0", "filename": name, "filetype": ctype}
            if id:
                md["id"] = id
            if verify_sha256:
                h = hashlib.sha256()
                for block in iter(lambda: fh.read(1024 * 1024), b""):
                    h.update(block)
                fh.seek(base)
                sha = md["sha256"] = h.hexdigest()
            enc = ",".join(f"{k} {base64.b64encode(v.encode()).decode()}" for k, v in md.items())

            r = self._request("POST", "/v1/files", retries=2,
                              headers={**TUS, "Upload-Length": str(size), "Upload-Metadata": enc})
            if r.status_code == 409 and id:
                return self._continue_upload(id, fh, base, size, sha, chunk_size, max_retries)
            self._check(r, ok=(201,))
            file_id = r.json()["file_id"]
            if size == 0:                       # the server completes an empty upload at creation
                return self.info(file_id)
            return self._send_chunks(file_id, fh, base, 0, size, chunk_size, max_retries)
        finally:
            if close:
                fh.close()

    def _continue_upload(self, id, fh, base, size, sha, chunk_size, max_retries) -> dict:
        h = self.http.head(f"{self.base_url}/v1/files/upload/{_enc(id)}", headers=TUS, timeout=self.timeout)
        if h.status_code == 404:
            raise CrateError(409, "a file with this id already exists")   # finished (or deleted-and-reserved)
        self._check(h, ok=(200,))
        file_id, offset, length = h.headers["Crate-File-Id"], int(h.headers["Upload-Offset"]), int(h.headers["Upload-Length"])
        if offset == length:                       # the earlier attempt finished: same content?
            existing = self.info(file_id)
            if sha and existing["sha256"] == sha:
                return existing
            raise CrateError(409, "a file with this id already exists with different content")
        if length != size:
            raise CrateError(409, "an unfinished upload with this id has a different size")
        return self._send_chunks(file_id, fh, base, offset, size, chunk_size, max_retries)

    def _send_chunks(self, file_id: str, fh, base: int, offset: int, size: int, chunk_size: int, max_retries: int) -> dict:
        url, failures = f"{self.base_url}/v1/files/upload/{file_id}", 0
        done = False
        while not done:
            fh.seek(base + offset)
            try:
                r = self.http.patch(
                    url, data=fh.read(chunk_size), timeout=self.timeout * 4,
                    headers={**TUS, "Upload-Offset": str(offset), "Content-Type": "application/offset+octet-stream"})
                if r.status_code == 409 and "Upload-Offset mismatch" in r.text:
                    raise requests.ConnectionError("offset mismatch")       # out of sync: ask the server
                self._check(r, ok=(204,))
                offset, failures = int(r.headers["Upload-Offset"]), 0
                done = r.headers.get("Crate-File-Id") is not None
            except (requests.ConnectionError, requests.Timeout):
                failures += 1
                if failures > max_retries:
                    raise
                time.sleep(min(2 ** failures, 15))
                h = self.http.head(url, headers=TUS, timeout=self.timeout)
                self._check(h, ok=(200,))
                offset = int(h.headers["Upload-Offset"])
                done = offset == size and "Upload-Expires" not in h.headers   # finished
        return self.info(file_id)

    def upload_multipart(self, path: str, file: FileLike, *, id: Optional[str] = None, private: bool = True,
                         filename: Optional[str] = None, content_type: Optional[str] = None) -> dict:
        """One-request upload (not resumable). ``requests`` encodes the body in memory: for small files only."""
        fh, name, _, close = self._open(file, filename)
        try:
            ctype = content_type or mimetypes.guess_type(name)[0] or "application/octet-stream"
            data = {"path": path, "private": "1" if private else "0"}
            if id:
                data["id"] = id
            r = self._request("POST", "/v1/files", data=data, files={"file": (name, fh, ctype)})
        finally:
            if close:
                fh.close()
        return self._check(r).json()

    # ---- files ----------------------------------------------------------------------------

    def info(self, id: str) -> dict:
        return self._check(self._request("GET", f"/v1/files/info/{_enc(id)}", retries=2)).json()

    def list(self, path: str = "", *, private: Optional[bool] = None, limit: Optional[int] = None,
             cursor: Optional[str] = None, thumbs: bool = False, size: Optional[str] = None,
             ttl_secs: Optional[int] = None) -> dict:
        """One page of a folder: ``{"path", "folders": [{name, path}], "files": [...], "next_cursor"}``.
        Folders come first, then files, each sorted by name."""
        params: dict = {"path": path}
        if private is not None:
            params["private"] = "1" if private else "0"
        for k, v in (("limit", limit), ("cursor", cursor), ("size", size), ("ttl_secs", ttl_secs)):
            if v is not None:
                params[k] = v
        if thumbs:
            params["thumbs"] = "true"
        return self._check(self._request("GET", "/v1/files/list", retries=2, params=params)).json()

    def iter_files(self, path: str = "", **kw) -> Iterator[dict]:
        """Every file directly inside a folder, across pages."""
        cursor = None
        while True:
            page = self.list(path, cursor=cursor, **kw)
            yield from page["files"]
            cursor = page["next_cursor"]
            if not cursor:
                return

    def delete(self, id: str) -> None:
        """Soft delete: gone at once for everyone; the server removes the bytes after its retention period."""
        self._check(self._request("DELETE", f"/v1/files/{_enc(id)}", retries=2))

    def regenerate_thumbnails(self, id: str) -> dict:
        return self._check(self._request("POST", f"/v1/files/thumbnails/{_enc(id)}")).json()

    # ---- links ----------------------------------------------------------------------------

    def create_link(self, id: str, *, ttl_secs: Optional[int] = None, one_time: Optional[bool] = None,
                    original: bool = False, size: Optional[str] = None, disposition: Optional[str] = None) -> dict:
        """A URL for the file. Private files get a temporary link. A public file gets its permanent URL
        unless you pass ``ttl_secs`` or ``one_time`` (then it is temporary too). Images/videos give a
        thumbnail unless ``original=True``."""
        body: dict = {}
        if ttl_secs is not None:
            body["ttl_secs"] = ttl_secs
        if one_time is not None:
            body["one_time"] = one_time
        if original:
            body["original"] = True
        if size:
            body["size"] = size
        if disposition:
            body["disposition"] = disposition
        return self._check(self._request("POST", f"/v1/files/link/{_enc(id)}", retries=2, json=body)).json()

    def revoke(self, token_or_url: str) -> None:
        self._check(self._request("DELETE", f"/v1/files/revoke/{_enc(token_or_url)}"))

    def status(self, token_or_url: str) -> dict:
        """Look at a link without using it up: ``valid, permanent, one_time, claimed, expires_in_secs, ...``"""
        return self._check(self._request("GET", f"/v1/files/status/{_enc(token_or_url)}", retries=2)).json()
