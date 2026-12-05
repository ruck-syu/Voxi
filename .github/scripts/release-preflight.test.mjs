import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { checkVersion } from './release-preflight.mjs';

test('rejects an exact tag or release collision, including a draft', () => {
  assert.doesNotThrow(() => checkVersion('v1.2.3', [{ ref: 'refs/tags/v1.2.30' }], []));
  assert.throws(() => checkVersion('v1.2.3', [{ ref: 'refs/tags/v1.2.3' }], []), /Tag .* already exists/);
  assert.throws(() => checkVersion('v1.2.3', [], [{ tag_name: 'v1.2.3', draft: true }]), /Release .* already exists/);
});

test('compares stable versions numerically and ignores drafts and prereleases for ordering', () => {
  const releases = [
    { tag_name: 'v1.10.0', draft: false, prerelease: false },
    { tag_name: 'v1.6.0', draft: false, prerelease: false },
    { tag_name: 'v3.0.0', draft: false, prerelease: true },
    { tag_name: 'v4.0.0', draft: true, prerelease: false },
  ];
  assert.throws(() => checkVersion('v1.9.0', [], releases), /must be above .*v1\.10\.0/);
  assert.doesNotThrow(() => checkVersion('v1.10.1', [], releases));
});

test('a GitHub API error aborts preflight', t => {
  const dir = mkdtempSync(join(tmpdir(), 'voxi-release-preflight-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, 'gh'), '#!/bin/sh\necho "HTTP 403" >&2\nexit 1\n', { mode: 0o700 });
  const script = fileURLToPath(new URL('./release-preflight.mjs', import.meta.url));
  const result = spawnSync(process.execPath, [script, '1.2.3'], {
    env: { ...process.env, PATH: dir, GITHUB_REPOSITORY: 'owner/repo' },
    encoding: 'utf8',
  });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /::error::GitHub lookup failed for git\/matching-refs\/tags\/v1\.2\.3.*HTTP 403/);
});
