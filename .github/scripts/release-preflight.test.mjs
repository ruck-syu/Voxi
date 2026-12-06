import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { checkVersion, failedChecks } from './release-preflight.mjs';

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

const githubActions = { id: 15368, slug: 'github-actions' };
const earlier = { id: 2, name: 'fold', app: githubActions, status: 'completed', completed_at: '2026-12-01T00:00:00Z' };
const later = { ...earlier, id: 1, completed_at: '2026-12-02T00:00:00Z' };

test('a newer success clears an old failure for the same app and check name', () => {
  const failure = { ...earlier, conclusion: 'failure' };
  const success = { ...later, conclusion: 'success' };
  assert.deepEqual(failedChecks([success, failure], new Set()), []);
  const otherApp = { ...failure, app: { id: 42, slug: 'another-app' } };
  assert.deepEqual(failedChecks([success, otherApp], new Set()), [otherApp]);
});

test('a newer failure blocks preflight and check IDs break timestamp ties', () => {
  const failure = { ...later, conclusion: 'failure' };
  const success = { ...earlier, conclusion: 'success' };
  assert.deepEqual(failedChecks([success, failure], new Set()), [failure]);
  const retried = { ...failure, id: 3, completed_at: success.completed_at };
  assert.deepEqual(failedChecks([retried, success], new Set()), [retried]);
  const missingTimestamp = { ...retried, completed_at: null };
  assert.deepEqual(failedChecks([missingTimestamp, success], new Set()), [missingTimestamp]);
  // Input order must not matter when one run has no timestamp.
  const timedSuccess = { ...success, id: 9 };
  for (const order of [[missingTimestamp, timedSuccess, failure], [failure, timedSuccess, missingTimestamp],
    [timedSuccess, missingTimestamp, failure]]) {
    assert.deepEqual(failedChecks(order, new Set()), [missingTimestamp]);
  }
});

test('rejects an unknown mode or extra arguments before any GitHub call', () => {
  const script = fileURLToPath(new URL('./release-preflight.mjs', import.meta.url));
  for (const args of [['1.2.3', '--check-comit'], ['1.2.3', '--check-commit', 'extra']]) {
    const result = spawnSync(process.execPath, [script, ...args], { encoding: 'utf8', env: { PATH: '' } });
    assert.equal(result.status, 1);
    assert.match(result.stderr, /Unknown mode|Unexpected arguments/);
  }
});

test('skipped, neutral, cancelled, stale, and unfinished checks do not supersede a completed failure', () => {
  const failure = { ...earlier, conclusion: 'failure' };
  const ignored = [
    { ...later, conclusion: 'skipped' },
    { ...later, conclusion: 'neutral' },
    { ...later, conclusion: 'cancelled' },
    { ...later, conclusion: 'stale' },
    { ...later, status: 'in_progress', conclusion: null },
  ];
  assert.deepEqual(failedChecks([failure, ...ignored], new Set()), [failure]);
  assert.deepEqual(failedChecks([{ ...failure, conclusion: 'success' }, ...ignored], new Set()), []);
});

test('excludes release startup failures only for GitHub Actions run URLs', () => {
  const startup = {
    ...later,
    name: 'Release',
    conclusion: 'startup_failure',
    details_url: 'https://github.com/owner/repo/actions/runs/123',
  };
  const otherApp = { ...startup, app: { id: 42, slug: 'another-app' } };
  const otherRun = { ...startup, name: 'CI', details_url: startup.details_url + '4' };
  assert.deepEqual(failedChecks([startup, otherApp, otherRun], new Set(['123'])), [otherApp, otherRun]);
});

function runPreflight(t, mockGh, args = [], extraEnv = {}) {
  const dir = mkdtempSync(join(tmpdir(), 'voxi-release-preflight-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  writeFileSync(join(dir, 'gh'), '#!/bin/sh\n' + mockGh, { mode: 0o700 });
  const script = fileURLToPath(new URL('./release-preflight.mjs', import.meta.url));
  return spawnSync(process.execPath, [script, '1.2.3', ...args], {
    env: { ...process.env, PATH: dir, GITHUB_REPOSITORY: 'owner/repo', ...extraEnv },
    encoding: 'utf8',
  });
}

test('a GitHub API error aborts preflight', t => {
  const result = runPreflight(t, 'case "$2" in */releases[?]*) echo "[[]]";; *) echo "HTTP 403" >&2; exit 1;; esac\n');
  assert.equal(result.status, 1);
  assert.match(result.stderr, /::error::GitHub lookup failed for git\/matching-refs\/tags\/v1\.2\.3.*HTTP 403/);
});

test('preflight considers checks across every page', t => {
  const pages = [
    { check_runs: [{ ...earlier, conclusion: 'failure' }] },
    { check_runs: [{ ...later, conclusion: 'success' }] },
  ];
  const result = runPreflight(t, `
    case "$2" in
      */compare/abc...main[?]*) echo '{"merge_base_commit":{"sha":"abc"}}' ;;
      */actions/workflows/release.yml/runs[?]*) echo '[{"workflow_runs":[]}]' ;;
      */commits/abc/check-runs'?filter=all&per_page=100')
        [ "$5 $6" = "--paginate --slurp" ] || exit 1
        echo '${JSON.stringify(pages)}' ;;
      */git/matching-refs/tags/*|*/releases[?]*) echo '[[]]' ;;
      *) exit 1 ;;
    esac
  `, ['--check-commit'], { GITHUB_REF: 'refs/heads/main', GITHUB_SHA: 'abc' });
  assert.equal(result.status, 0, result.stderr);
});

test('publish deletes an exact untagged draft by ID and preserves a tagged draft', t => {
  const gh = `
    case "$2" in
      */git/matching-refs/tags/*) echo "$REFS" ;;
      */releases[?]*) echo '[[{"id":7,"tag_name":"v1.2.3","draft":true}]]' ;;
      */releases/7) [ "$3 $4" = "--method DELETE" ] || exit 1; exit "$DELETE_STATUS" ;;
      *) exit 1 ;;
    esac
  `;
  const args = ['--clean-untagged-draft'];
  const prefix = { REFS: '[[{"ref":"refs/tags/v1.2.30"}]]' };
  const untagged = runPreflight(t, gh, args, { ...prefix, DELETE_STATUS: '0' });
  assert.equal(untagged.status, 0, untagged.stderr);
  const deleteError = runPreflight(t, gh, args, { ...prefix, DELETE_STATUS: '1' });
  assert.equal(deleteError.status, 1);
  assert.match(deleteError.stderr, /GitHub DELETE failed for releases\/7/);
  const tagged = runPreflight(t, gh, args, { REFS: '[[{"ref":"refs/tags/v1.2.3"}]]', DELETE_STATUS: '1' });
  assert.equal(tagged.status, 1);
  assert.match(tagged.stderr, /Tag v1\.2\.3 already exists/);
  const readOnly = runPreflight(t, gh, [], { ...prefix, DELETE_STATUS: '1' });
  assert.equal(readOnly.status, 1);
  assert.match(readOnly.stderr, /GitHub Release v1\.2\.3 already exists/);
});
