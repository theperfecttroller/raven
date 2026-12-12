import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import worker from "../src/index.js";

const id = "ABCD1234";
const video = `clips/${id}.mp4`;
const key = `lifetime/${id}.json`;

function fixture(legacy = null) {
  const objects = new Map([[video, {
    key: video,
    customMetadata: { created: "1", deleteHash: createHash("sha256").update("fixture").digest("hex") },
  }]]);
  let sequence = 0;
  const env = {
    LIFETIME_DAYS: 7,
    KEYS: {
      list: async () => ({ keys: legacy ? [{ name: "life:" + id, metadata: legacy }] : [], list_complete: true }),
      getWithMetadata: async () => ({ metadata: legacy }),
      delete: async () => { legacy = null; },
    },
    BUCKET: {
      get: async k => objects.get(k),
      head: async k => objects.get(k),
      list: async ({ prefix }) => ({ objects: [...objects.values()].filter(o => o.key.startsWith(prefix)) }),
      put: async (k, body, { onlyIf, customMetadata }) => {
        if (onlyIf instanceof Headers) {
          assert.equal(onlyIf.get("if-none-match"), "*");
          if (objects.has(k)) return null;
        } else if (objects.get(k)?.etag !== onlyIf.etagMatches) {
          return null;
        }
        const obj = { key: k, customMetadata, etag: String(++sequence), json: async () => JSON.parse(body) };
        objects.set(k, obj);
        return obj;
      },
      delete: async keys => [keys].flat().forEach(k => objects.delete(k)),
    },
  };
  const change = (method = "POST") => worker.fetch(new Request(`https://example.invalid/api/clips/${id}/keep`, {
    method, headers: { "X-Delete-Token": "fixture" },
  }), env);
  return { env, objects, change };
}

test("cleanup honors pre-upgrade keeps and expires ordinary uploads", async () => {
  for (const kept of [true, false]) {
    const { env, objects } = fixture(kept ? { keep: true } : null);
    await worker.scheduled({}, env);
    assert.equal(objects.has(video), kept);
    assert.equal(objects.has(key), false);
  }
});

test("letting a legacy keep expire gives it a new lifetime", async () => {
  const { env, objects, change } = fixture({ keep: true });
  assert.equal((await change("DELETE")).status, 200);
  assert.ok((await objects.get(key).json()).expires > Date.now());
  await worker.scheduled({}, env);
  assert.ok(objects.has(video));
});

for (const existing of [false, true]) {
  test(`keep wins between scan and conditional delete, existing record = ${existing}`, async () => {
    const { env, objects, change } = fixture();
    const put = env.BUCKET.put;
    if (existing) await put(key, '{"expires":1}', {
      onlyIf: new Headers({ "If-None-Match": "*" }), customMetadata: { state: '{"expires":1}' },
    });
    let raced = false;
    env.BUCKET.put = async (...args) => {
      if (JSON.parse(args[1]).deleting) {
        raced = true;
        assert.equal((await change()).status, 200);
      }
      return put(...args);
    };
    await worker.scheduled({}, env);
    assert.ok(raced && objects.has(video));
    assert.equal((await objects.get(key).json()).keep, true);
  });
}

test("explicitly removing a kept upload clears both lifetime stores", async () => {
  const { env, objects, change } = fixture({ keep: true });
  assert.equal((await change()).status, 200);
  const remove = () => worker.fetch(new Request(`https://example.invalid/api/clips/${id}`, {
    method: "DELETE", headers: { "X-Delete-Token": "fixture" },
  }), env);
  assert.equal((await remove()).status, 200);
  assert.equal(objects.has(video), false);
  assert.equal(objects.has(key), false);
  assert.equal((await env.KEYS.list()).keys.length, 0);
  assert.equal((await remove()).status, 200);
});

test("a later sweep completes an interrupted deletion", async () => {
  const { env, objects } = fixture();
  const remove = env.BUCKET.delete;
  env.BUCKET.delete = async () => { throw new Error("storage unavailable"); };
  await assert.rejects(worker.scheduled({}, env), /storage unavailable/);
  assert.ok(objects.has(video));
  assert.equal((await objects.get(key).json()).deleting, true);
  env.BUCKET.delete = remove;
  await worker.scheduled({}, env);
  assert.ok(!objects.has(video) && !objects.has(key));
});

test("once deletion is claimed, a keep cannot report success", async () => {
  const { env, objects, change } = fixture();
  const remove = env.BUCKET.delete;
  env.BUCKET.delete = async keys => {
    if (Array.isArray(keys)) assert.equal((await change()).status, 409);
    await remove(keys);
  };
  await worker.scheduled({}, env);
  assert.ok(!objects.has(video));
});
