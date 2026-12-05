import { execFileSync } from 'node:child_process';
import { pathToFileURL } from 'node:url';
import { compareSemver, latestSemverTag, parseSemver } from '../../app/scripts/next-version.mjs';

function api(endpoint, paginate = false) {
  const path = `repos/${process.env.GITHUB_REPOSITORY}/${endpoint}`;
  try {
    return JSON.parse(execFileSync('gh', ['api', path, ...(paginate ? ['--paginate', '--slurp'] : [])], {
      encoding: 'utf8',
      maxBuffer: 16 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'pipe'],
    }));
  } catch (error) {
    throw new Error(`GitHub lookup failed for ${endpoint}: ${error.stderr?.trim() || error.message}`);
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
  const runs = api(`actions/workflows/release.yml/runs?head_sha=${sha}&per_page=100`, true);
  const releaseIds = new Set([runId, ...runs.flatMap(page => page.workflow_runs.map(run => String(run.id)))]);
  const pages = api(`commits/${sha}/check-runs?filter=latest&per_page=100`, true);
  const failures = pages.flatMap(page => page.check_runs).filter(check => {
    const id = check.details_url?.match(/\/actions\/runs\/(\d+)\/job\//)?.[1];
    return !(id && releaseIds.has(id)) &&
      ['failure', 'timed_out', 'action_required', 'startup_failure'].includes(check.conclusion);
  });
  if (failures.length) {
    throw new Error(`Commit ${sha} has failed checks: ${failures.map(({ name }) => name).join(', ')}`);
  }
}

function main(version, mode) {
  const tag = `v${version}`;
  if (parseSemver(tag)?.tag !== tag) throw new Error(`Invalid release version: ${version}`);
  if (mode === '--check-commit') checkCommit();

  // Matching refs returns a successful empty list for a missing tag.
  // An API error (including a 404 for the repository) always stops the run.
  const refs = api(`git/matching-refs/tags/${tag}?per_page=100`, true).flat();
  const releases = api('releases?per_page=100', true).flat();
  checkVersion(tag, refs, releases);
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
