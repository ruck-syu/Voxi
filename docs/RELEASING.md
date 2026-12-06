# Releases

Every pull request that touches the app runs the quality gate in
[`.github/workflows/release.yml`](../.github/workflows/release.yml). Releases
are manual: merging to `main` never publishes one. Run the **Release**
workflow on `main` (Actions tab, or `gh workflow run release.yml --ref main`)
when you want to ship.

## CI quality gate and publishing

On pull requests, the `quality` job:

- checks version agreement,
- builds the frontend,
- runs both Rust test suites,
- runs the rule-only cross-build equivalence suite in both feature sets, and
- runs strict Clippy in both feature sets.

On a manual run on `main`, the release job requires that gate, assigns one version to every
manifest and lockfile, builds a universal app for Apple silicon and Intel with
`--no-default-features`, signs it, verifies signatures, effective entitlements,
and both CPU slices, and only then publishes:

- the `.dmg` for new installs,
- a signed update bundle and `latest.json` for in-app updates, and
- release notes highlighting changes to the shipped app since the previous version.

Pull requests that only touch `website/`, `docs/` or `vocab/` skip this workflow.

## Versioning

[`app/scripts/next-version.mjs`](../app/scripts/next-version.mjs) is the single source of truth for release gating, SemVer bumping, and release notes:

- **Automatic bump:** `auto` (the default) always bumps the **patch** version (`0.1.0` → `0.1.1`), whatever the PR titles say.
- **Manual trigger:** a run on `main` (`workflow_dispatch`) always releases and accepts an optional `bump` input (`auto`, `patch`, `minor`, or `major`). Minor and major releases happen only when you pick them.
- **Monotonicity & failed runs:** release tags are only created when a release is published, so pull request runs and failed runs never burn a version.
- **Release notes** use PR and commit titles for changes under `app/` or `crates/`.
  They omit `[skip release]` changes and conventional maintenance types. GitHub
  notes keep PR numbers and include install, update, and model details. The build
  passes its notarization status to the generator for the Gatekeeper instructions.
  The updater's `latest.json` `notes` field contains only the What's new bullets
  with PR numbers removed.

The Vocabulary workflow publishes the signed pack to the app-managed `vocab-latest`
prerelease and records the pack version in its notes.

The manifests in the repository stay at `0.0.0`, so a local build is never
mistaken for a release; only the release job writes the real version via
`node app/scripts/check-versions.mjs --set "$VERSION"`.

## Signing and notarization

Signing has two modes, chosen by which secrets exist:

- **Self-signed (current):** `VOXI_SIGNING_CERT` and
  `VOXI_SIGNING_CERT_PASSWORD` hold the "Voxi Self-Signed" certificate and its
  `.p12` password. The app keeps one identity across versions, so macOS
  remembers its folder access, while the `.dmg` container is left unsigned so
  macOS mounts it without a separate Gatekeeper block; only `Voxi.app` asks
  once on first launch.
- **Developer ID:** also set `APPLE_SIGNING_IDENTITY` and `APPLE_TEAM_ID` (the
  signing identity and team), and `APPLE_API_KEY`, `APPLE_API_ISSUER`, and
  `APPLE_API_KEY_P8` (notarization API credentials), and replace
  `VOXI_SIGNING_CERT` with the Developer ID certificate. The release is then
  notarized and stapled, and Gatekeeper acceptance is verified.

Setting only some of the Apple secrets fails the release. Both modes need
`TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` (update
signing). Everyday local, rule-based use needs none of them.
