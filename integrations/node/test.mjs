// Live test: CRATE_URL=http://127.0.0.1:8088 CRATE_KEY=... node test.mjs
// (server in delivery = "direct" mode, or behind nginx, with public_base_url == CRATE_URL)
import assert from "node:assert/strict";
import { randomBytes, createHash } from "node:crypto";
import { writeFileSync, mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { CrateClient, CrateError } from "./crate.mjs";

const { CRATE_URL: URL_, CRATE_KEY: KEY } = process.env;
if (!URL_ || !KEY) { console.log("SKIPPED: set CRATE_URL and CRATE_KEY"); process.exit(0); }
const c = new CrateClient(URL_, KEY);
const tag = randomBytes(4).toString("hex");
const get = (u, ua = "node-test") => fetch(u, { headers: { "user-agent": ua } });
const sha = (b) => createHash("sha256").update(b).digest("hex");
const created = [];

try {
  // resumable by default, with the caller's own id (slashes and spaces included)
  const myId = `/private/files/${tag}/slip one.pdf`;
  const f = await c.upload(`clienttest/${tag}`, new Blob(["hello payslip"]), { id: myId, filename: "slip.pdf" });
  created.push(f.file_id);
  assert.deepEqual([f.foreign_id, f.status, f.size], [myId, "active", 13]);
  assert.equal((await c.info(myId)).file_id, f.file_id);

  const link = await c.createLink(myId, { ttlSecs: 60, oneTime: true });
  assert.deepEqual([link.permanent, link.one_time, link.variant, link.foreign_id], [false, true, "original", myId]);
  assert.equal((await c.status(link.url)).claimed, false);
  assert.equal(await (await get(link.url, "a")).text(), "hello payslip");
  assert.equal((await get(link.url, "b")).status, 404, "one-time: first client only");

  // duplicate id -> 409; private file is never served by id
  await assert.rejects(c.uploadMultipart(`clienttest/${tag}`, new Blob(["x"]), { id: myId }), (e) => e instanceof CrateError && e.status === 409);
  assert.equal((await get(`${URL_}/v1/files/${f.file_id}`)).status, 404);

  // large file in chunks, with a connection drop on the 2nd chunk
  const data = randomBytes(3_500_000);
  const path = join(mkdtempSync(join(tmpdir(), "crate-")), "big.bin");
  writeFileSync(path, data);
  const realFetch = globalThis.fetch;
  let patches = 0;
  globalThis.fetch = async (u, init) => {
    if (init?.method === "PATCH" && ++patches === 2) throw new TypeError("simulated drop");
    return realFetch(u, init);
  };
  const big = await c.upload(`clienttest/${tag}`, path, { chunkSize: 1_000_000, private: false, maxRetries: 3 });
  globalThis.fetch = realFetch;
  created.push(big.file_id);
  assert.ok(patches >= 5, `chunks sent: ${patches}`);
  assert.equal(sha(Buffer.from(await (await get(big.original_url)).arrayBuffer())), sha(data));

  // public: permanent URL vs temporary
  const perm = await c.createLink(big.file_id);
  assert.deepEqual([perm.permanent, perm.expires_at], [true, null]);
  assert.equal((await c.createLink(big.file_id, { ttlSecs: 30 })).permanent, false);

  // browsing + soft delete
  const page = await c.list(`clienttest/${tag}`);
  assert.deepEqual(page.files.map((x) => x.name).sort(), ["big.bin", "slip.pdf"]);
  await c.delete(myId);
  await assert.rejects(c.info(myId), (e) => e.status === 404);
  console.log("node client: all checks passed");
} finally {
  for (const id of created) await c.delete(id).catch(() => {});
}
