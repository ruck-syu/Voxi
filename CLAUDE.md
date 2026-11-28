> Voxi is 100% local, free, and lightweight. Never propose paid/cloud LLM APIs (Claude, OpenAI, etc.) for command parsing.

## Guardrails

1. **Hard product constraint.** Keep Voxi 100% local, free, and lightweight. Never propose paid or cloud LLM APIs for command parsing.
2. **Diff size and review loops.** Cap automated review-and-fix cycles at two rounds. Flag any fix exceeding 300 lines of code before continuing.
3. **Safety at the planner, action, and preview boundary.** Never put full-sentence regex allowlists in front of the local model, including equivalents of the removed `accounts_for` and `fallback_guard::certify_bound`. The rule layer must not have to understand the sentence the model is parsing. Require a preview before execution, send deletions to Trash only, support full undo, and restrict filesystem actions to the roots allowed by `fsx::Roots`.
4. **Verify active build mode before debugging.** Before investigating parser misses in local-model testing, confirm the running app was launched with `npm run dev:model` and has `VOXI_PLAN_MODEL_DIR` set to the intended model directory.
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

Use the `quality` job in `.github/workflows/release.yml` as the reference for CI coverage. Use rustup stable for Cargo (`rustup run stable cargo …`), because Homebrew's `rustc` may come first on PATH and CI uses the latest stable.

- Frontend, from `app/`: `npm ci && node scripts/check-versions.mjs && node --test scripts/*.test.mjs && npm run lint && npm run test:finder-handoff && npm run build`
- Command requests, from the repo root: `node --test .github/scripts/command-requests.test.mjs`
- Rust, from `app/src-tauri/`, each with `env -u VOXI_PLAN_MODEL_DIR`:
  - `cargo test --locked --lib` and `cargo test --locked --lib --features tiny-model`
  - Run `cargo test --locked --test rule_only_equivalence` once after both `--lib` suites, using the same target directory and profile. The equivalence test reads both builds and fails if either is missing or stale.
  - `cargo fmt --check`
  - `cargo clippy --locked --all-targets -- -D warnings`, with and without `--features tiny-model`
