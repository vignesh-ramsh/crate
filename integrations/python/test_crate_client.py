"""Live test of crate_client against a running server (skipped unless configured).

    CRATE_URL=http://127.0.0.1:8088 CRATE_KEY=... python3 -m unittest -v test_crate_client

Run it against a server in `delivery = "direct"` mode (or behind nginx) whose `public_base_url`
equals CRATE_URL, because the tests download through the links the server hands out.
"""
import base64
import hashlib
import os
import tempfile
import unittest
import uuid

import requests

from crate_client import CrateClient, CrateError

URL, KEY = os.environ.get("CRATE_URL"), os.environ.get("CRATE_KEY")
with open(os.path.join(os.path.dirname(__file__), "../../scripts/smoke-test.sh")) as _fh:   # the PNG embedded there
    PNG = base64.b64decode(_fh.read().split("<<'B64'\n")[1].split("\nB64")[0])


def get(url, ua="test"):
    return requests.get(url, headers={"User-Agent": ua})


@unittest.skipUnless(URL and KEY, "set CRATE_URL and CRATE_KEY to run against a live server")
class LiveTest(unittest.TestCase):
    def setUp(self):
        self.c = CrateClient(URL, KEY)
        self.tag = uuid.uuid4().hex[:8]
        self.created = []

    def tearDown(self):
        for ident in self.created:
            try:
                self.c.delete(ident)
            except CrateError:
                pass

    def up(self, *a, **kw):
        f = self.c.upload(*a, **kw)
        self.created.append(f["file_id"])
        return f

    def test_resumable_upload_with_your_own_id(self):
        my_id = f"/private/files/{self.tag}/slip one.pdf"          # slashes and a space
        f = self.up(f"clienttest/{self.tag}", b"hello payslip", id=my_id, filename="slip.pdf")
        self.assertEqual((f["foreign_id"], f["visibility"], f["size"], f["status"]), (my_id, "private", 13, "active"))
        self.assertNotEqual(f["file_id"], my_id)
        self.assertEqual(self.c.info(my_id)["file_id"], f["file_id"])      # your id
        self.assertEqual(self.c.info(f["file_id"])["foreign_id"], my_id)   # or ours

        link = self.c.create_link(my_id, ttl_secs=60, one_time=True)
        self.assertEqual((link["permanent"], link["one_time"], link["variant"], link["foreign_id"]), (False, True, "original", my_id))
        st = self.c.status(link["url"])                                    # by URL; does not use it up
        self.assertEqual((st["valid"], st["claimed"], st["file_id"]), (True, False, f["file_id"]))
        self.assertEqual(get(link["url"], "a").content, b"hello payslip")
        self.assertEqual(get(link["url"], "b").status_code, 404)           # one-time: first client only
        self.assertTrue(self.c.status(link["url"].split("/v1/files/")[1].split("/")[0])["claimed"])

        l2 = self.c.create_link(f["file_id"], one_time=False)
        self.c.revoke(l2["url"])
        self.assertEqual(get(l2["url"]).status_code, 404)
        with self.assertRaises(CrateError) as cm:
            self.c.status(l2["url"])
        self.assertEqual(cm.exception.status, 404)

        self.assertEqual(get(f"{URL}/v1/files/{f['file_id']}").status_code, 404)   # private: never by id
        self.c.delete(my_id)
        for call in (lambda: self.c.info(my_id), lambda: self.c.create_link(f["file_id"])):
            with self.assertRaises(CrateError) as cm:
                call()
            self.assertEqual(cm.exception.status, 404)
        # the caller's id is free again straight away
        again = self.up(f"clienttest/{self.tag}", b"v2", id=my_id)
        self.assertNotEqual(again["file_id"], f["file_id"])

    def test_duplicate_ids_are_refused_and_an_interrupted_upload_is_continued(self):
        my_id = f"dup-{self.tag}"
        data = os.urandom(3_500_000)
        # an earlier attempt that died after the first chunk: create + one PATCH by hand
        md = ",".join(f"{k} {base64.b64encode(v.encode()).decode()}" for k, v in
                      {"path": "clienttest/resume", "id": my_id, "filename": "r.bin", "sha256": hashlib.sha256(data).hexdigest()}.items())
        tus = {"Tus-Resumable": "1.0.0"}
        r = self.c.http.post(f"{URL}/v1/files", headers={**tus, "Upload-Length": str(len(data)), "Upload-Metadata": md})
        self.assertEqual(r.status_code, 201)
        self.created.append(r.json()["file_id"])
        self.assertEqual(r.json()["status"], "uploading")
        r = self.c.http.patch(r.headers["Location"], data=data[:1_000_000],
                              headers={**tus, "Upload-Offset": "0", "Content-Type": "application/offset+octet-stream"})
        self.assertEqual(r.headers["Upload-Offset"], "1000000")
        # not a file yet
        with self.assertRaises(CrateError) as cm:
            self.c.info(my_id)
        self.assertEqual(cm.exception.status, 404)
        # a plain second create is a 409 ...
        with self.assertRaises(CrateError) as cm:
            self.c.upload_multipart("clienttest/resume", b"x", id=my_id)
        self.assertEqual(cm.exception.status, 409)
        # ... but upload() with the same id and content CONTINUES from where it stopped
        with tempfile.NamedTemporaryFile() as tmp:
            tmp.write(data)
            tmp.flush()
            sent = []
            real = self.c.http.patch
            self.c.http.patch = lambda url, **kw: (sent.append(kw["headers"]["Upload-Offset"]), real(url, **kw))[1]
            f = self.c.upload("clienttest/resume", tmp.name, id=my_id, chunk_size=1_000_000, filename="r.bin")
        self.assertEqual(sent[0], "1000000", "continued, not restarted")
        self.assertEqual(f["sha256"], hashlib.sha256(data).hexdigest())
        # once finished: the same content is accepted as "already stored", different content is a 409
        again = self.c.upload("clienttest/resume", data, id=my_id, filename="r.bin")
        self.assertEqual(again["file_id"], f["file_id"])
        with self.assertRaises(CrateError) as cm:
            self.c.upload("clienttest/resume", b"different", id=my_id)
        self.assertEqual(cm.exception.status, 409)

    def test_chunks_survive_a_dropped_connection(self):
        data = os.urandom(3_500_000)
        real, calls = self.c.http.patch, {"n": 0}

        def flaky(url, **kw):
            calls["n"] += 1
            if calls["n"] == 2:
                raise requests.ConnectionError("simulated drop")
            return real(url, **kw)

        self.c.http.patch = flaky
        f = self.up(f"clienttest/{self.tag}", data, chunk_size=1_000_000, private=False)
        self.assertGreaterEqual(calls["n"], 5)
        self.assertEqual(hashlib.sha256(get(f["original_url"]).content).hexdigest(), hashlib.sha256(data).hexdigest())

    def test_browsing(self):
        base = f"clienttest/{self.tag}"
        self.up(f"{base}/docs", b"1", filename="b.txt")
        self.up(f"{base}/pics", PNG, filename="p.png", private=False)
        self.up(base, b"2", filename="z.txt")
        self.up(base, b"3", filename="a.txt")
        page = self.c.list(base)
        self.assertEqual([f["name"] for f in page["folders"]], ["docs", "pics"])
        self.assertEqual([f["name"] for f in page["files"]], ["a.txt", "z.txt"])
        self.assertEqual([f["name"] for f in self.c.list("/" + base, private=False)["folders"]], ["pics"])
        self.assertEqual([f["name"] for f in self.c.iter_files(base, limit=1)], ["a.txt", "z.txt"])
        top = self.c.list("")
        self.assertIn("clienttest", [f["name"] for f in top["folders"]])

    def test_public_files_and_thumbnails(self):
        f = self.up(f"clienttest/{self.tag}", PNG, id=f"logo-{self.tag}", filename="logo.png", private=False)
        self.assertEqual((f["kind"], f["content_type"]), ("image", "image/png"))
        perm = self.c.create_link(f"logo-{self.tag}")                       # public, no ttl/one_time -> permanent
        self.assertEqual((perm["permanent"], perm["variant"], perm["expires_at"]), (True, "thumbnail", None))
        self.assertIn(f["file_id"], perm["url"])
        self.assertNotIn(f"logo-{self.tag}", perm["url"])                   # the caller's id is not leaked into URLs
        self.assertEqual(get(perm["url"]).headers["Content-Type"], "image/jpeg")
        orig = self.c.create_link(f["file_id"], original=True)
        self.assertEqual(get(orig["url"]).content, PNG)
        temp = self.c.create_link(f["file_id"], ttl_secs=60)                # asking for a ttl -> temporary
        self.assertFalse(temp["permanent"])
        self.assertEqual(get(f"{URL}/v1/files/{f['file_id']}?size=sm").headers["Content-Type"], "image/jpeg")
        self.assertEqual(self.c.regenerate_thumbnails(f["file_id"])["thumbnail"], "ready")

    def test_errors(self):
        with self.assertRaises(CrateError) as cm:
            self.c.upload_multipart("a/b/c/d", b"x")                        # 4 levels
        self.assertEqual(cm.exception.status, 400)
        with self.assertRaises(CrateError) as cm:
            self.c.upload_multipart("clienttest", b"x", id="list/me")       # starts with a route word
        self.assertEqual(cm.exception.status, 400)
        with self.assertRaises(CrateError) as cm:
            CrateClient(URL, "wrong-key").list("x")
        self.assertEqual(cm.exception.status, 401)
        with self.assertRaises(CrateError) as cm:
            CrateClient(URL, "wrong-key").status("sometoken")               # status needs the key
        self.assertEqual(cm.exception.status, 401)


if __name__ == "__main__":
    unittest.main()
