import assert from "node:assert/strict";
import { test } from "node:test";
import { createHandler } from "../../website/api/download.js";

const DMG_URL = "https://github.com/ruck-syu/Voxi/releases/download/v0.1.4/Voxi_0.1.4_universal.dmg";
const release = {
  tag_name: "v0.1.4",
  assets: [
    { name: "latest.json", browser_download_url: "https://github.com/ruck-syu/Voxi/releases/download/v0.1.4/latest.json" },
    { name: "Voxi_0.1.4_universal.dmg", browser_download_url: DMG_URL },
  ],
};

function call(handler, query = {}) {
  const out = { headers: {}, status: 0, body: undefined };
  const res = {
    setHeader: (k, v) => (out.headers[k] = v),
    status(code) {
      out.status = code;
      return this;
    },
    json(body) {
      out.body = body;
      return this;
    },
    end() {
      return this;
    },
  };
  return handler({ query }, res).then(() => out);
}

const github = (status, body, seen = []) => async (url, init) => {
  seen.push({ url, init });
  return { ok: status === 200, status, json: async () => body };
};

test("redirects to the newest DMG and lets the CDN cache it", async () => {
  const out = await call(createHandler({ env: {}, fetch: github(200, release) }));
  assert.equal(out.status, 302);
  assert.equal(out.headers.Location, DMG_URL);
  assert.match(out.headers["Cache-Control"], /s-maxage=300/);
});

test("info returns the version", async () => {
  const out = await call(createHandler({ env: {}, fetch: github(200, release) }), { info: "1" });
  assert.deepEqual([out.status, out.body], [200, { version: "0.1.4" }]);
});

test("rate limits, errors and odd assets fall back to the releases page briefly", async () => {
  const cases = [
    github(403, { message: "API rate limit exceeded" }),
    async () => {
      throw new Error("offline");
    },
    github(200, { tag_name: "v1", assets: [{ name: "Voxi_1.dmg", browser_download_url: "https://evil.example/Voxi_1.dmg" }] }),
    github(200, { tag_name: "v1", assets: [] }),
  ];
  for (const fetch of cases) {
    const out = await call(createHandler({ env: {}, fetch }));
    assert.equal(out.status, 302);
    assert.equal(out.headers.Location, "https://github.com/ruck-syu/Voxi/releases/latest");
    assert.match(out.headers["Cache-Control"], /s-maxage=60\b/);
  }
});

test("uses the token when set", async () => {
  const seen = [];
  await call(createHandler({ env: { GITHUB_TOKEN_COMMAND_REQUESTS: "t0k" }, fetch: github(200, release, seen) }));
  assert.equal(seen[0].init.headers.Authorization, "Bearer t0k");
});
