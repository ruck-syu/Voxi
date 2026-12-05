> Voxi is 100% local, free, and lightweight. Never propose paid/cloud LLM APIs (Claude, OpenAI, etc.) for command parsing.

## Guardrails

1. **Hard product constraint.** Keep Voxi 100% local, free, and lightweight. Never propose paid or cloud LLM APIs for command parsing.
2. **Diff size and review loops.** Cap automated review-and-fix cycles at two rounds. Flag any fix exceeding 300 lines of code before continuing.
3. **Safety at the planner, action, and preview boundary.** Never put full-sentence regex allowlists in front of the local model, including equivalents of the removed `accounts_for` and `fallback_guard::certify_bound`. The rule layer must not have to understand the sentence the model is parsing. Require a preview before execution, send deletions to Trash only, support full undo, and restrict filesystem actions to the roots allowed by `fsx::Roots`.
4. **Verify the active model before debugging.** Check the local model toggle in Settings and whether Voxi is using the downloaded package or the `VOXI_PLAN_MODEL_DIR` development override. Use `npm run dev:model` to launch with the exported development package.
5. **Optional Apple signing and notarization secrets.** Verify that all required secrets are present before enabling release steps that fail without them. Keep the self-signed fallback available when optional Apple credentials are unconfigured.

## Skill routing

When the user's request matches an available skill, invoke it via the Skill tool. Route only to skills in the session's available-skills list; answer directly for quick questions or small scoped edits.

Key routing rules:
- Product ideas/brainstorming → invoke /office-hours
- Strategy/scope → invoke /plan-ceo-review
- Architecture → invoke /plan-eng-review
- Design system/plan review → invoke /design-consultation or /plan-design-review
- Full review pipeline → invoke /autoplan
- Bugs/errors → fix them directly: one read-only check of the cause, or a focused failing test first when the cause is unclear; then fix it and run that test
- QA/testing site behavior → invoke /qa or /qa-only
- Code review/diff check → invoke /review
- Visual polish → invoke /design-review
- Building UI → once it renders, invoke /design-review --build <preview url> (opt-in)
- Ship/deploy/PR → invoke /ship (merge + deploy: the user types /land-and-deploy)
- Save progress → invoke /context-save
- Resume context → invoke /context-restore
- Author a backlog-ready spec/issue → invoke /spec

## Bug fixes

For every user-reported failure, add a planner test in `app/src-tauri/src/plan/messy_tests.rs` that reproduces the folder layout. If grammar was involved, also add a parser corpus case.

## Testing

Use `.github/workflows/pr-checks.yml` and its shared app suites in `.github/workflows/quality.yml` as the reference for CI coverage. Use rustup stable for Cargo (`rustup run stable cargo …`), because Homebrew's `rustc` may come first on PATH and CI uses the latest stable.

- Frontend, from `app/`: `npm ci && node scripts/check-versions.mjs && node --test scripts/*.test.mjs && npm run lint && npm run test:finder-handoff && npm run build`
- Feedback endpoints and checklist folding, from the repo root: `node --test .github/scripts/command-requests.test.mjs`
- Rust, from `app/src-tauri/`:
  - `env -u VOXI_PLAN_MODEL_DIR rustup run stable cargo test --locked --lib`
  - `rustup run stable cargo fmt --check`
  - `rustup run stable cargo clippy --locked --all-targets -- -D warnings`

## Local plan model

Default and release builds use the same native runtime. Default routing is exact saved shortcuts → built-in rules → signed vocabulary packs → local `plan_model` fallback. Near-miss shortcuts are checked only after a rule and vocabulary miss, before model inference. Users can download the optional model in Settings. Voxi verifies each file against its pinned SHA-256 before installing it. Downloads come from GitHub Releases, with an HTTPS base URL override via `VOXI_PLAN_MODEL_URL`. For development, `VOXI_PLAN_MODEL_DIR` selects a local copy of the same package.
