// Raven clip host.
//
// Raven uploads a clip in parts (each under the 100 MB request limit) with a
// personal upload key, then shares /videos/<id>: a page that plays the clip and
// embeds in Discord. Clips are deleted LIFETIME_DAYS days after upload by the
// hourly cleanup (scheduled() below), unless someone chose to keep them.
//
// R2 stores per-clip lifetime overrides. Conditional writes serialize a keep
// request with expiration. Existing KV lifetime entries remain readable.
//
// API (all need "Authorization: Bearer <upload key>" except DELETE /api/clips):
//   POST   /api/uploads                         {size, title, game, width, height, duration}
//          -> {id, uploadId, partSize, deleteToken}
//   PUT    /api/uploads/<id>/parts/<n>?uploadId= (body: part n, 1-based) -> {etag}
//   PUT    /api/uploads/<id>/thumb               (body: JPEG)
//   POST   /api/uploads/<id>/complete?uploadId=  {parts: [{partNumber, etag}]} -> {id, url, expires}
//   DELETE /api/uploads/<id>?uploadId=           abort an unfinished upload
//   DELETE /api/clips/<id>                       "X-Delete-Token: <token>" removes a finished clip
//   POST   /api/clips/<id>/keep                  (same token) never delete it -> {kept: true, expires: null}
//   DELETE /api/clips/<id>/keep                  (same token) expire again, LIFETIME_DAYS from now -> {kept: false, expires}
//   GET    /api/releases/latest                  newest Raven release -> {version, notes, size, sha256, url}
//   GET    /api/releases/files/<name>.zip        download it (package.ps1 -Publish puts both in releases/)

const PART_SIZE = 10 * 1024 * 1024; // small parts give smooth progress in Raven (R2 minimum is 5 MiB)
const MAX_CLIP = 4 * 1024 * 1024 * 1024;
const MAX_THUMB = 2 * 1024 * 1024;
const ID_RE = /^[A-Za-z0-9]{8}$/;

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    const p = url.pathname.split("/").filter(Boolean);
    try {
      if (p[0] === "api") return await api(req, env, p.slice(1), url);
      if (req.method !== "GET" && req.method !== "HEAD") return error(405, "Method not allowed");
      if (p[0] === "videos" && p.length === 2) return await page(env, p[1], url);
      // Links from before share pages moved to /videos/.
      if (p[0] === "v" && p.length === 2 && ID_RE.test(p[1])) return Response.redirect(`${url.origin}/videos/${p[1]}`, 301);
      if (p[0] === "f" && p.length === 2) return await file(req, env, p[1]);
      if (p.length === 0) return html(shell("Raven", `<p class="muted">Raven clip host.</p>`), 200);
      return notFoundPage();
    } catch (e) {
      console.error(e);
      return error(500, String(e?.message ?? e));
    }
  },

  // Hourly (wrangler.jsonc "triggers"): delete clips whose time is up.
  async scheduled(_event, env) {
    await cleanUp(env);
  },
};

// ---------- API ----------

async function api(req, env, p, url) {
  // Deleting or keeping a finished clip only needs the token handed out when it was uploaded.
  if (p[0] === "clips" && p.length === 2 && req.method === "DELETE") {
    return deleteClip(req, env, p[1]);
  }
  if (p[0] === "clips" && p.length === 3 && p[2] === "keep" && (req.method === "POST" || req.method === "DELETE")) {
    return keepClip(req, env, p[1], req.method === "POST");
  }
  const uploader = await authenticate(req, env);
  if (!uploader) return error(401, "That upload key isn't valid.");

  if (p[0] === "releases" && req.method === "GET") return release(env, p.slice(1));
  if (p[0] !== "uploads") return error(404, "Not found");
  const id = p[1];
  if (id !== undefined && !ID_RE.test(id)) return error(404, "Not found");

  if (p.length === 1 && req.method === "POST") return startUpload(req, env, uploader);
  const uploadId = url.searchParams.get("uploadId");
  if (p.length === 4 && p[2] === "parts" && req.method === "PUT") {
    const n = Number(p[3]);
    if (!uploadId || !Number.isInteger(n) || n < 1 || n > 10000) return error(400, "Bad part");
    const upload = env.BUCKET.resumeMultipartUpload(videoKey(id), uploadId);
    const part = await upload.uploadPart(n, req.body);
    return json({ etag: part.etag });
  }
  if (p.length === 3 && p[2] === "thumb" && req.method === "PUT") {
    const len = Number(req.headers.get("content-length") ?? 0);
    if (!len || len > MAX_THUMB) return error(413, "Thumbnail too large");
    await env.BUCKET.put(thumbKey(id), req.body, { httpMetadata: { contentType: "image/jpeg" } });
    return json({ ok: true });
  }
  if (p.length === 3 && p[2] === "complete" && req.method === "POST") {
    if (!uploadId) return error(400, "Missing uploadId");
    const { parts } = await req.json();
    const upload = env.BUCKET.resumeMultipartUpload(videoKey(id), uploadId);
    const obj = await upload.complete(parts);
    const created = Number(obj.customMetadata?.created ?? Date.now());
    return json({ id, url: `${url.origin}/videos/${id}`, expires: created + lifetimeMs(env) });
  }
  if (p.length === 2 && req.method === "DELETE") {
    if (uploadId) await env.BUCKET.resumeMultipartUpload(videoKey(id), uploadId).abort().catch(() => {});
    await env.BUCKET.delete(thumbKey(id));
    return json({ ok: true });
  }
  return error(404, "Not found");
}

async function startUpload(req, env, uploader) {
  const meta = await req.json();
  const size = Number(meta.size);
  if (!Number.isFinite(size) || size <= 0) return error(400, "Missing size");
  if (size > MAX_CLIP) return error(413, "That clip is over 4 GB.");

  const cap = Number(env.STORAGE_CAP_GB) * 1024 ** 3;
  if ((await storedBytes(env)) + size > cap) {
    return error(507, "Upload storage is full. Clips are deleted after a few days, so try again later.");
  }

  let id;
  do id = randomId(8);
  while (await env.BUCKET.head(videoKey(id)));

  const deleteToken = randomId(32);
  const upload = await env.BUCKET.createMultipartUpload(videoKey(id), {
    httpMetadata: { contentType: "video/mp4" },
    customMetadata: {
      uploader,
      title: clean(meta.title, 200),
      game: clean(meta.game, 100),
      width: String(Math.round(Number(meta.width) || 0)),
      height: String(Math.round(Number(meta.height) || 0)),
      duration: String(Number(meta.duration) || 0),
      created: String(Date.now()),
      deleteHash: await sha256(deleteToken),
    },
  });
  return json({ id, uploadId: upload.uploadId, partSize: PART_SIZE, deleteToken });
}

// Raven updates (optional: Raven falls back to GitHub releases). Needs an upload key.
async function release(env, p) {
  if (p.length === 1 && p[0] === "latest") {
    const obj = await env.BUCKET.get("releases/latest.json");
    if (!obj) return error(404, "No Raven release has been published here yet.");
    const r = await obj.json();
    return json({
      version: r.version,
      notes: r.notes ?? "",
      size: r.size,
      sha256: r.sha256,
      // Relative, so Raven downloads from whichever address it reached us on.
      url: `/api/releases/files/${encodeURIComponent(r.file)}`,
    });
  }
  if (p.length === 2 && p[0] === "files" && /^Raven-v[0-9A-Za-z.\-]+\.zip$/.test(p[1])) {
    const obj = await env.BUCKET.get(`releases/${p[1]}`);
    if (!obj) return error(404, "That release isn't available anymore.");
    return new Response(obj.body, {
      headers: {
        "content-type": "application/zip",
        "content-length": String(obj.size),
        "cache-control": "private, no-store",
      },
    });
  }
  return error(404, "Not found");
}

// The clip's object if the request carries its delete token; otherwise null.
async function ownedClip(req, env, id) {
  const token = req.headers.get("x-delete-token") ?? "";
  const obj = await env.BUCKET.head(videoKey(id));
  if (!obj || !token || (await sha256(token)) !== obj.customMetadata?.deleteHash) return null;
  return obj;
}

async function deleteClip(req, env, id) {
  if (!ID_RE.test(id)) return error(404, "Not found");
  if (!(await env.BUCKET.head(videoKey(id)))) return json({ ok: true }); // already gone (expired or deleted)
  if (!(await ownedClip(req, env, id))) return error(403, "Wrong delete token");
  const record = await readLife(env, id);
  if (!record.life?.deleting && !(await writeLife(env, id, record, { deleting: true }))) {
    return error(409, "The clip changed. Try again.");
  }
  await removeClip(env, id);
  return json({ ok: true });
}

async function keepClip(req, env, id, keep) {
  if (!ID_RE.test(id)) return error(404, "Not found");
  if (!(await env.BUCKET.head(videoKey(id)))) return error(404, "This upload is gone (it expired or was deleted).");
  if (!(await ownedClip(req, env, id))) return error(403, "Wrong delete token");
  // Letting a kept clip expire again gives it the usual time from now, so it
  // doesn't vanish the moment someone changes their mind.
  const life = keep ? { keep: true } : { expires: Date.now() + lifetimeMs(env) };
  const record = await readLife(env, id);
  if (record.life?.deleting || !(await writeLife(env, id, record, life))) {
    return error(409, "The clip is being changed or deleted. Try again.");
  }
  // A deletion may have finished between the initial head and readLife.
  if (!(await env.BUCKET.head(videoKey(id)))) return error(404, "This upload is gone.");
  return json({ kept: keep, expires: life.expires ?? null });
}

const lifetimeKey = (id) => `lifetime/${id}.json`;

async function readLife(env, id) {
  const obj = await env.BUCKET.get(lifetimeKey(id));
  if (obj) return { etag: obj.etag, life: await obj.json() };
  return { life: (await env.KEYS.getWithMetadata(lifeKey(id))).metadata };
}

// A stale cleanup snapshot cannot overwrite an accepted keep, including
// the first change on a clip that has never had an R2 lifetime record.
async function writeLife(env, id, record, life) {
  const onlyIf = record.etag
    ? { etagMatches: record.etag }
    : new Headers({ "If-None-Match": "*" });
  return env.BUCKET.put(lifetimeKey(id), JSON.stringify(life), {
    onlyIf, customMetadata: { state: JSON.stringify(life) },
  });
}

async function removeClip(env, id) {
  await env.BUCKET.delete([videoKey(id), thumbKey(id)]);
  await env.KEYS.delete(lifeKey(id));
  await env.BUCKET.delete(lifetimeKey(id));
}

// When a clip will be deleted (unix ms), or null if it's kept.
function expiresAt(obj, life, env) {
  if (life?.keep) return null;
  if (life?.expires) return life.expires;
  return Number(obj.customMetadata?.created ?? obj.uploaded.getTime()) + lifetimeMs(env);
}

async function cleanUp(env) {
  const lives = new Map();
  let cursor;
  do {
    const page = await env.KEYS.list({ prefix: "life:", cursor });
    for (const k of page.keys) lives.set(k.name.slice(5), k.metadata);
    cursor = page.list_complete ? undefined : page.cursor;
  } while (cursor);

  // List overrides in bulk. Recheck each candidate before claiming deletion.
  do {
    const page = await env.BUCKET.list({ prefix: "lifetime/", cursor, include: ["customMetadata"] });
    for (const o of page.objects) {
      const m = /^lifetime\/([A-Za-z0-9]{8})\.json$/.exec(o.key);
      if (m && o.customMetadata?.state) lives.set(m[1], JSON.parse(o.customMetadata.state));
    }
    cursor = page.truncated ? page.cursor : undefined;
  } while (cursor);

  const now = Date.now();
  const videos = new Set();
  const thumbs = [];
  const doomed = [];
  cursor = undefined;
  do {
    const page = await env.BUCKET.list({ prefix: "clips/", cursor, include: ["customMetadata"] });
    for (const o of page.objects) {
      const m = /^clips\/([A-Za-z0-9]{8})\.(mp4|jpg)$/.exec(o.key);
      if (!m) continue;
      if (m[2] === "jpg") {
        thumbs.push(o);
        continue;
      }
      videos.add(m[1]);
      const exp = expiresAt(o, lives.get(m[1]), env);
      if (lives.get(m[1])?.deleting || (exp !== null && now >= exp)) doomed.push([m[1], o]);
    }
    cursor = page.truncated ? page.cursor : undefined;
  } while (cursor);

  let deleted = 0;
  for (const [id, video] of doomed) {
    const record = await readLife(env, id);
    if (!record.life?.deleting) {
      const exp = expiresAt(video, record.life, env);
      if (exp === null || exp > now) continue;
      if (!(await writeLife(env, id, record, { deleting: true }))) continue;
    }
    await removeClip(env, id);
    deleted++;
  }
  // Thumbnails of uploads that never finished.
  const day = 86400000;
  const orphans = thumbs.filter((o) => !videos.has(o.key.slice(6, 14)) && now - o.uploaded.getTime() > day);
  if (orphans.length) await env.BUCKET.delete(orphans.map((o) => o.key));
  // Keep/expiry entries of clips that are gone some other way.
  for (const id of lives.keys()) {
    if (!videos.has(id) && !(await env.BUCKET.head(videoKey(id)))) {
      await env.KEYS.delete(lifeKey(id));
      await env.BUCKET.delete(lifetimeKey(id));
    }
  }
  if (deleted || orphans.length) console.log(`cleanup: deleted ${deleted} clips, ${orphans.length} stray thumbnails`);
}

async function authenticate(req, env) {
  const auth = req.headers.get("authorization") ?? "";
  const key = auth.startsWith("Bearer ") ? auth.slice(7).trim() : "";
  if (!key) return null;
  return env.KEYS.get(`key:${await sha256(key)}`);
}

async function storedBytes(env) {
  let total = 0;
  let cursor;
  do {
    const page = await env.BUCKET.list({ prefix: "clips/", cursor });
    for (const o of page.objects) total += o.size;
    cursor = page.truncated ? page.cursor : undefined;
  } while (cursor);
  return total;
}

// ---------- Share page and files ----------

async function page(env, id, url) {
  if (!ID_RE.test(id)) return notFoundPage();
  const obj = await env.BUCKET.head(videoKey(id));
  if (!obj) return notFoundPage();
  const m = obj.customMetadata ?? {};
  const hasThumb = !!(await env.BUCKET.head(thumbKey(id)));
  const video = `${url.origin}/f/${id}.mp4`;
  const thumb = `${url.origin}/f/${id}.jpg`;
  const title = m.title || "Clip";
  const by = [m.game, m.uploader].filter(Boolean).join(" · ");
  const { life } = await readLife(env, id);
  if (life?.deleting) return notFoundPage();
  const expires = expiresAt(obj, life, env);
  const days = expires === null ? 0 : Math.max(0, Math.ceil((expires - Date.now()) / 86400000));
  const lifeText = expires === null ? "Kept forever" : days === 1 ? "Expires in 1 day" : `Expires in ${days} days`;
  const w = Number(m.width) || 1920;
  const h = Number(m.height) || 1080;

  const head = `
    <meta property="og:type" content="video.other">
    <meta property="og:site_name" content="Raven">
    <meta property="og:title" content="${esc(title)}">
    ${by ? `<meta property="og:description" content="${esc(by)}">` : ""}
    <meta property="og:url" content="${esc(`${url.origin}/videos/${id}`)}">
    ${hasThumb ? `<meta property="og:image" content="${esc(thumb)}">
    <meta property="og:image:width" content="${w}"><meta property="og:image:height" content="${h}">` : ""}
    <meta property="og:video" content="${esc(video)}">
    <meta property="og:video:secure_url" content="${esc(video)}">
    <meta property="og:video:type" content="video/mp4">
    <meta property="og:video:width" content="${w}">
    <meta property="og:video:height" content="${h}">
    <meta name="twitter:card" content="player">
    <meta name="theme-color" content="#7c5cff">`;
  const body = `
    <video src="${esc(video)}" ${hasThumb ? `poster="${esc(thumb)}"` : ""} controls autoplay playsinline
      style="aspect-ratio:${w}/${h}"></video>
    <h1>${esc(title)}</h1>
    <p class="muted">${by ? `${esc(by)} · ` : ""}${lifeText}</p>`;
  return html(shell(title, body, head), 200);
}

async function file(req, env, name) {
  const m = /^([A-Za-z0-9]{8})\.(mp4|jpg)$/.exec(name);
  if (!m) return error(404, "Not found");
  const key = m[2] === "mp4" ? videoKey(m[1]) : thumbKey(m[1]);
  const obj = await env.BUCKET.get(key, { range: req.headers, onlyIf: req.headers });
  if (!obj) return error(404, "Not found");

  const headers = new Headers();
  obj.writeHttpMetadata(headers);
  headers.set("etag", obj.httpEtag);
  headers.set("accept-ranges", "bytes");
  headers.set("cache-control", "public, max-age=3600");
  headers.set("x-robots-tag", NOINDEX);
  if (!("body" in obj) || !obj.body) return new Response(null, { status: 304, headers });

  let status = 200;
  let length = obj.size;
  if (obj.range && req.headers.has("range")) {
    let offset, len;
    if (typeof obj.range.suffix === "number") {
      len = Math.min(obj.range.suffix, obj.size);
      offset = obj.size - len;
    } else {
      offset = obj.range.offset ?? 0;
      len = obj.range.length ?? obj.size - offset;
    }
    status = 206;
    length = len;
    headers.set("content-range", `bytes ${offset}-${offset + len - 1}/${obj.size}`);
  }
  headers.set("content-length", String(length));
  return new Response(req.method === "HEAD" ? null : obj.body, { status, headers });
}

function notFoundPage() {
  return html(shell("Clip not found", `<h1>This clip is gone</h1>
    <p class="muted">It expired or was deleted.</p>`), 404);
}

function shell(title, body, head = "") {
  return `<!DOCTYPE html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex, nofollow, noarchive">
<title>${esc(title)}</title>${head}
<style>
  html{background:#0e0e12;color:#e8e8ef;font:15px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif}
  body{max-width:1100px;margin:0 auto;padding:24px}
  video{width:100%;max-height:80vh;background:#000;border-radius:10px;display:block}
  h1{font-size:20px;margin:16px 0 2px;font-weight:600}
  .muted{color:#9a9aab;margin:0}
</style></head><body>${body}</body></html>`;
}

// ---------- Helpers ----------

const videoKey = (id) => `clips/${id}.mp4`;
const thumbKey = (id) => `clips/${id}.jpg`;
const lifeKey = (id) => `life:${id}`;
const lifetimeMs = (env) => Number(env.LIFETIME_DAYS) * 86400000;

function randomId(n) {
  const abc = "ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
  const bytes = crypto.getRandomValues(new Uint8Array(n));
  return Array.from(bytes, (b) => abc[b % abc.length]).join("");
}

async function sha256(s) {
  const d = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(s));
  return Array.from(new Uint8Array(d), (b) => b.toString(16).padStart(2, "0")).join("");
}

function clean(v, max) {
  return String(v ?? "").replace(/[\u0000-\u001f]/g, "").slice(0, max);
}

function esc(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
}

const json = (v, status = 200) =>
  new Response(JSON.stringify(v), { status, headers: { "content-type": "application/json" } });
const error = (status, message) => json({ error: message }, status);
// Share pages and files are for the people a link was sent to: keep them out
// of search engines (Discord's embeds don't mind).
const NOINDEX = "noindex, nofollow, noarchive";
const html = (s, status) =>
  new Response(s, { status, headers: { "content-type": "text/html; charset=utf-8", "x-robots-tag": NOINDEX } });
