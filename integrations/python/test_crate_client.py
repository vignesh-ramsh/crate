"""Live test of crate_client against a running server (skipped unless configured).

    CRATE_URL=http://127.0.0.1:8080 CRATE_KEY=... python3 -m unittest -v test_crate_client
"""
import hashlib
import os
import tempfile
import unittest

import requests

from crate_client import CrateClient, CrateError

URL, KEY = os.environ.get("CRATE_URL"), os.environ.get("CRATE_KEY")


@unittest.skipUnless(URL and KEY, "set CRATE_URL and CRATE_KEY to run against a live server")
class LiveTest(unittest.TestCase):
    def setUp(self):
        self.c = CrateClient(URL, KEY)
        self.created = []

    def tearDown(self):
        for fid in self.created:
            try:
                self.c.delete(fid)
            except CrateError:
                pass

    def test_upload_link_download_delete(self):
        f = self.c.upload("clienttest/docs", b"hello payslip", filename="slip.pdf", private=True)
        self.created.append(f["id"])
        self.assertEqual(f["visibility"], "private")
        self.assertEqual(f["size"], 13)
        link = self.c.create_link(f["id"], ttl_secs=60, one_time=True)
        self.assertTrue(link["one_time"])
        self.assertEqual(requests.get(link["url"], headers={"User-Agent": "a"}).content, b"hello payslip")
        self.assertEqual(requests.get(link["url"], headers={"User-Agent": "b"}).status_code, 404)
        self.assertEqual([x["id"] for x in self.c.list("clienttest/docs")], [f["id"]])
        link = self.c.create_link(f["id"], one_time=False)
        self.c.revoke_link(link["url"])
        self.assertEqual(requests.get(link["url"]).status_code, 404)
        self.c.delete(f["id"])
        with self.assertRaises(CrateError) as cm:
            self.c.get(f["id"])
        self.assertEqual(cm.exception.status, 404)

    def test_errors(self):
        with self.assertRaises(CrateError) as cm:
            self.c.upload("a/b/c/d", b"x")                      # 4 levels
        self.assertEqual(cm.exception.status, 400)
        bad = CrateClient(URL, "wrong-key")
        with self.assertRaises(CrateError) as cm:
            bad.list("x")
        self.assertEqual(cm.exception.status, 401)

    def test_resumable_upload_survives_interruption(self):
        data = os.urandom(3_500_000)
        with tempfile.NamedTemporaryFile(suffix=".bin") as tmp:
            tmp.write(data)
            tmp.flush()
            # Break the connection on the 2nd chunk to force the HEAD/resume path.
            real, calls = self.c.http.patch, {"n": 0}

            def flaky(url, **kw):
                calls["n"] += 1
                if calls["n"] == 2:
                    raise requests.ConnectionError("simulated drop")
                return real(url, **kw)

            self.c.http.patch = flaky
            f = self.c.upload_resumable("clienttest/big", tmp.name, chunk_size=1_000_000, private=False)
        self.created.append(f["id"])
        self.assertGreaterEqual(calls["n"], 5)                   # 4 chunks + 1 retry
        self.assertEqual(f["size"], len(data))
        self.assertEqual(f["sha256"], hashlib.sha256(data).hexdigest())
        got = requests.get(f["public_url"] + "?original=1").content
        self.assertEqual(hashlib.sha256(got).hexdigest(), hashlib.sha256(data).hexdigest())

    def test_image_thumbnail_default_original_explicit(self):
        import base64
        script = os.path.join(os.path.dirname(__file__), "../../scripts/smoke-test.sh")
        with open(script) as fh:      # reuse the PNG embedded in the smoke test
            png = base64.b64decode(fh.read().split("<<'B64'\n")[1].split("\nB64")[0])
        f = self.c.upload("clienttest/img", png, filename="pic.png")
        self.created.append(f["id"])
        self.assertEqual(f["kind"], "image")
        thumb = self.c.create_link(f["id"], one_time=False)
        self.assertEqual(thumb["variant"], "thumbnail")
        self.assertEqual(requests.get(thumb["url"]).headers["Content-Type"], "image/jpeg")
        orig = self.c.create_link(f["id"], one_time=False, original=True)
        self.assertEqual(requests.get(orig["url"]).content, png)


if __name__ == "__main__":
    unittest.main()
