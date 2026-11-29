"""Minimal Python client for crate-vault. Only dependency: ``requests``.

    from crate_client import CrateClient
    crate = CrateClient("https://files.example.com", api_key)

    f = crate.upload("hr/payslips/2026", "/tmp/slip.pdf", private=True)   # -> {"id": ..., ...}
    link = crate.create_link(f["id"], ttl_secs=120)                      # -> {"url": ..., ...}

Run this on your SERVER. The API key must never reach a browser or mobile app.
"""

from __future__ import annotations

import base64
import hashlib
import io
import mimetypes
import os
import time
from typing import BinaryIO, Optional, Union
from urllib.parse import urljoin, urlparse

import requests

FileLike = Union[str, os.PathLike, bytes, BinaryIO]
RETRY_STATUSES = (429, 503)


class CrateError(Exception):
    def __init__(self, status: int, message: str, retry_after: Optional[int] = None):
        super().__init__(f"crate-vault {status}: {message}")
        self.status = status
        self.message = message
        self.retry_after = retry_after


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

    # ---- files ----------------------------------------------------------------------------

    def upload(self, path: str, file: FileLike, *, private: bool = True, filename: Optional[str] = None,
               content_type: Optional[str] = None) -> dict:
        """Simple multipart upload. ``requests`` encodes the body in memory, so use
        :meth:`upload_resumable` for files above roughly 100 MB."""
        fh, name, _, close = self._open(file, filename)
        try:
            ctype = content_type or mimetypes.guess_type(name)[0] or "application/octet-stream"
            r = self._request("POST", "/v1/files", data={"path": path, "private": "1" if private else "0"},
                              files={"file": (name, fh, ctype)})
        finally:
            if close:
                fh.close()
        return self._check(r).json()

    def upload_resumable(self, path: str, file: FileLike, *, private: bool = True, filename: Optional[str] = None,
                         content_type: Optional[str] = None, chunk_size: int = 8 * 1024 * 1024,
                         verify_sha256: bool = True, max_retries: int = 5) -> dict:
        """Chunked tus upload that resumes after network errors. Needs a seekable file or a path."""
        fh, name, size, close = self._open(file, filename)
        try:
            if size is None:
                raise ValueError("upload_resumable needs a seekable file, a path or bytes")
            ctype = content_type or mimetypes.guess_type(name)[0] or "application/octet-stream"
            md = {"path": path, "private": "1" if private else "0", "filename": name, "filetype": ctype}
            if verify_sha256:
                h, start = hashlib.sha256(), fh.tell()
                for block in iter(lambda: fh.read(1024 * 1024), b""):
                    h.update(block)
                fh.seek(start)
                md["sha256"] = h.hexdigest()
            enc = ",".join(f"{k} {base64.b64encode(v.encode()).decode()}" for k, v in md.items())
            tus = {"Tus-Resumable": "1.0.0"}

            r = self._request("POST", "/v1/uploads", retries=2,
                              headers={**tus, "Upload-Length": str(size), "Upload-Metadata": enc})
            self._check(r, ok=(201,))
            # Always talk to our own base_url, whatever host the server put in Location.
            upload_url = urljoin(self.base_url + "/", urlparse(r.headers["Location"]).path)
            file_id = r.headers.get("Crate-File-Id")

            base, offset, failures = fh.tell(), 0, 0
            while file_id is None:
                fh.seek(base + offset)
                try:
                    r = self.http.patch(
                        upload_url, data=fh.read(chunk_size), timeout=self.timeout * 4,
                        headers={**tus, "Upload-Offset": str(offset), "Content-Type": "application/offset+octet-stream"})
                    if r.status_code == 409:                      # we are out of sync: ask the server
                        raise requests.ConnectionError("offset mismatch")
                    self._check(r, ok=(204,))
                    offset, failures = int(r.headers["Upload-Offset"]), 0
                    file_id = r.headers.get("Crate-File-Id")
                except (requests.ConnectionError, requests.Timeout):
                    failures += 1
                    if failures > max_retries:
                        raise
                    time.sleep(min(2 ** failures, 15))
                    h = self._check(self.http.head(upload_url, headers=tus, timeout=self.timeout))
                    offset = int(h.headers["Upload-Offset"])
                    file_id = h.headers.get("Crate-File-Id")
            return self.get(file_id)
        finally:
            if close:
                fh.close()

    def get(self, file_id: str) -> dict:
        return self._check(self._request("GET", f"/v1/files/{file_id}", retries=2)).json()

    def list(self, path: str, *, private: bool = True, recursive: bool = False, limit: int = 1000) -> list:
        r = self._request("GET", "/v1/files", retries=2, params={
            "path": path, "private": "1" if private else "0", "recursive": str(recursive).lower(), "limit": limit})
        return self._check(r).json()

    def delete(self, file_id: str) -> None:
        self._check(self._request("DELETE", f"/v1/files/{file_id}", retries=2))

    def regenerate_thumbnails(self, file_id: str) -> dict:
        return self._check(self._request("POST", f"/v1/files/{file_id}/thumbnails")).json()

    # ---- links ----------------------------------------------------------------------------

    def create_link(self, file_id: str, *, ttl_secs: Optional[int] = None, one_time: Optional[bool] = None,
                    original: bool = False, size: Optional[str] = None, disposition: Optional[str] = None) -> dict:
        """Mint a temporary URL. Images/videos give a thumbnail unless ``original=True``."""
        body: dict = {}
        if ttl_secs is not None:
            body["ttl_secs"] = ttl_secs
        if one_time is not None:
            body["one_time"] = one_time
        if original:
            body["variant"] = "original"
        if size:
            body["size"] = size
        if disposition:
            body["disposition"] = disposition
        return self._check(self._request("POST", f"/v1/files/{file_id}/links", retries=2, json=body)).json()

    def revoke_link(self, token_or_url: str) -> None:
        token = token_or_url
        if "/d/" in token_or_url:
            token = token_or_url.split("/d/", 1)[1].split("/", 1)[0].split("?", 1)[0]
        self._check(self._request("DELETE", f"/v1/links/{token}"))
