import { execFileSync } from 'node:child_process';
import { pathToFileURL } from 'node:url';
import { compareSemver, latestSemverTag, parseSemver } from '../../app/scripts/next-version.mjs';

function api(endpoint, { paginate = false, method = 'GET' } = {}) {
  const path = `repos/${process.env.GITHUB_REPOSITORY}/${endpoint}`;
  try {
    const args = ['api', path, '--method', method];
    if (paginate) args.push('--paginate', '--slurp');
    const output = execFileSync('gh', args, {
      encoding: 'utf8',
      maxBuffer: 16 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    return method === 'GET' ? JSON.parse(output) : undefined;
  } catch (error) {
    const operation = method === 'GET' ? 'lookup' : method;
    throw new Error(`GitHub ${operation} failed for ${endpoint}: ${error.stderr?.trim() || error.message}`);
  }
}

export function checkVersion(tag, refs, releases) {
  if (refs.some(({ ref }) => ref === `refs/tags/${tag}`)) {
    throw new Error(`Tag ${tag} already exists`);
  }
  if (releases.some(({ tag_name }) => tag_name === tag)) {
    throw new Error(`GitHub Release ${tag} already exists`);
  }
  const published = releases.filter(({ draft, prerelease }) => !draft && !prerelease);
  const latest = latestSemverTag(published.map(({ tag_name }) => tag_name));
  if (latest && compareSemver(parseSemver(tag), latest) <= 0) {
    throw new Error(`${tag} must be above the latest published stable version (${latest.tag})`);
  }
}

const INCONCLUSIVE = ['skipped', 'neutral', 'cancelled', 'stale'];

// Total order by (completion time, id). A missing or unparsable time sorts as
// newest so an untimed failure can never be hidden by a timed success.
function newerThan(a, b) {
  const time = check => Date.parse(check.completed_at) || Infinity;
  const ta = time(a), tb = time(b);
  return ta === tb ? a.id > b.id : ta > tb;
}

export function failedChecks(checks, releaseIds) {
  const latest = new Map();
  for (const check of checks) {
    // A skipped, cancelled or stale rerun says nothing about commit health,
    // so it must not replace an earlier failure.
    if (check.status !== 'completed' || INCONCLUSIVE.includes(check.conclusion)) continue;
    const runId = check.details_url?.match(/\/actions\/runs\/(\d+)(?:\/|$)/)?.[1];
    if (check.app?.slug === 'github-actions' && runId && releaseIds.has(runId)) continue;

    const key = JSON.stringify([check.app?.id, check.name]);
    const previous = latest.get(key);
    if (!previous || newerThan(check, previous)) latest.set(key, check);
  }
  return [...latest.values()].filter(check =>
    ['failure', 'timed_out', 'action_required', 'startup_failure'].includes(check.conclusion));
}

function checkCommit() {
  const { GITHUB_REF: ref, GITHUB_SHA: sha, GITHUB_RUN_ID: runId } = process.env;
  if (ref !== 'refs/heads/main') {
    throw new Error(`Dispatch the release from main (selected ${ref})`);
  }
  const comparison = api(`compare/${sha}...main?per_page=1`);
  if (comparison.merge_base_commit?.sha !== sha) {
    throw new Error(`Commit ${sha} is not on main`);
  }

  // Both quality jobs test this SHA in this run. Earlier release attempts
  // can fail for signing or publishing reasons unrelated to commit health.
  const runs = api(`actions/workflows/release.yml/runs?head_sha=${sha}&per_page=100`, { paginate: true });
  const releaseIds = new Set([runId, ...runs.flatMap(page => page.workflow_runs.map(run => String(run.id)))]);
  // A skipped rerun can share a suite with the last completed result we need.
  const pages = api(`commits/${sha}/check-runs?filter=all&per_page=100`, { paginate: true });
  const failures = failedChecks(pages.flatMap(page => page.check_runs), releaseIds);
  if (failures.length) {
    throw new Error(`Commit ${sha} has failed checks: ${failures.map(({ name }) => name).join(', ')}`);
  }
}

const MODES = ['--check-commit', '--clean-untagged-draft'];

function main(version, mode, ...extra) {
  if (extra.length) throw new Error(`Unexpected arguments: ${extra.join(' ')}`);
  const tag = `v${version}`;
  if (parseSemver(tag)?.tag !== tag) throw new Error(`Invalid release version: ${version}`);
  if (mode !== undefined && !MODES.includes(mode)) throw new Error(`Unknown mode: ${mode}`);
  if (mode === '--check-commit') checkCommit();

  // Matching refs returns a successful empty list for a missing tag.
  // An API error (including a 404 for the repository) always stops the run.
  const releases = api('releases?per_page=100', { paginate: true }).flat();
  const refs = api(`git/matching-refs/tags/${tag}?per_page=100`, { paginate: true }).flat();
  // Only the publish job can see and remove drafts. A tag or published
  // release with this version must still stop publication.
  const staleDraft = mode === '--clean-untagged-draft'
    ? releases.find(release => release.tag_name === tag && release.draft === true)
    : undefined;
  checkVersion(tag, refs, releases.filter(release => release !== staleDraft));
  if (staleDraft) api(`releases/${staleDraft.id}`, { method: 'DELETE' });
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    main(...process.argv.slice(2));
  } catch (error) {
    const message = error.message.replaceAll('%', '%25').replaceAll('\r', '%0D').replaceAll('\n', '%0A');
    console.error(`::error::${message}`);
    process.exitCode = 1;
  }
}
