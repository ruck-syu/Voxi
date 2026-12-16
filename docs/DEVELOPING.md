# Developing Voxi

Voxi is a [Tauri](https://tauri.app) app: Rust for parsing and file work, React
for the window.

## Running locally

```bash
cd app && npm install
cd app && npm run tauri dev
```

Development builds run as `"Voxi Dev"` (`dev.voxi.app.dev`), with their own
settings, history, schedules, and login item, so they never touch an installed
Voxi on the same Mac. Give the dev build a different hotkey if both run at once.

`npm run dev` alone (from `app/`) serves the window in a browser with a stand-in
backend (`app/src/mock.ts`), useful for design work.

## Tests and parser evaluation

Tests cover one sentence per catalog row, safety rules, undo, and real runs of
`sips`, `ditto`, and PDFKit in a temporary folder:

```bash
cd app/src-tauri && cargo test --lib
```

The parser also runs a corpus of typed commands, one per line, in
`app/src-tauri/src/parse/corpus/`, and every line must pass.

Held-out sets in `app/src-tauri/eval/` measure how the parser handles phrasing
it wasn't tuned on:

```bash
cd app/src-tauri && HELDOUT=heldout-3 cargo test --lib heldout -- --ignored --nocapture
```

A set stops measuring accuracy once it has been used to fix something, so write
a new one before changing the parser.

### Finder selection bench

Run the macOS bench with a status line for each case:

```bash
cd app/src-tauri
env -u VOXI_PLAN_MODEL_DIR rustup run stable cargo test --locked --lib finder_selection_bench -- --nocapture
```

Add a row to the [original case table](../app/src-tauri/src/lib_tests/finder_selection_cases.json)
or the [wording corpus](../app/src-tauri/src/lib_tests/finder_selection_wording.json).
Supply a unique `name`, a list of `files`, the `selected` paths in Finder order,
and the spoken `command`. Use a command array when wordings share a fixture
and an expected outcome. The optional `cause` groups the status counts.
Paths are relative to the temporary home, under
`Desktop`, `Documents`, `Downloads`, or `Pictures`. Parent directories are
created automatically. Use `directories` for empty folders. `.png` files
contain a 4 × 4 PNG. Other input files contain their path as text. Use `archives`
to map a ZIP fixture path to a source file to include as its member.

- For an action, list the `expect.plan` rows in preview order as `[kind, primary, detail substring]`.
  Use `expect.remove` for paths that disappear and `expect.add` for outputs.
  An output can be `{"from": "Downloads/source.txt"}`, `{"pdf_pages": 2}`,
  `{"zip_entries": ["file.txt"]}`, `{"png_width": 2}`, `"jpeg"`, or
  `"directory"`. ZIP member
  checking skips macOS metadata. Use `.Trash/filename` for trashed files.
  Every other entry must stay unchanged, and undo must restore the original
  layout and file contents in all four folders. For resize, use `{stamp}`
  in the backup path and list the empty directories that undo leaves in
  `undo_directories`. For month sort, `{month}` resolves to the first
  selected file's creation month.
- For a refusal, use `expect.problem` for a message substring or
  `expect.not_understood` for the echoed command. Use `expect.refusal` for
  either response when the wording doesn't matter. Use `selection_notice` for
  a Finder handoff notice such as a skipped folder or an empty selection.
- For read-only results, specify a title fragment in `expect.info` together
  with ordered row names and a total. For Finder commands, `expect.finder`
  checks the exact planned target and unchanged disk without opening Finder.
- Set `local_model` to `true` for a model-dependent case. Run with
  `VOXI_PLAN_MODEL_DIR=/path/to/local/package` in place of the `env -u` prefix
  to include it. A missing package skips those rows.
- For a known bug, key an entry in the [known failures file](../app/src-tauri/src/lib_tests/finder_selection_known_failures.json)
  by the original command and include a one-line `reason` and the current
  `error_contains` substring. The test fails on a changed error or an unexpected pass.

#### Expanded benchmark results

The baseline ran 315 new commands plus the 21 original cases after merging
selection sort. Both runs in this table unset `VOXI_PLAN_MODEL_DIR`.

| Area | Baseline pass | Baseline fail | Final pass | Final known failure |
|---|---:|---:|---:|---:|
| ZIP and compression | 20 | 20 | 40 | 0 |
| Extraction | 1 | 19 | 20 | 0 |
| Open and reveal in Finder | 0 | 18 | 18 | 0 |
| Image conversion and resize | 9 | 18 | 26 | 0 |
| File details and size | 0 | 18 | 18 | 0 |
| Original cases | 20 | 0 | 20 | 0 |
| PDF from images | 5 | 13 | 18 | 0 |
| Refusals | 41 | 9 | 51 | 0 |
| Rename | 14 | 22 | 35 | 1 |
| Sort | 11 | 7 | 18 | 0 |
| Move, copy, and duplicate | 19 | 33 | 51 | 1 |
| Trash | 10 | 8 | 18 | 0 |
| **Total** | **150** | **185** | **333** | **2** |

The baseline had zero known failures and the final run had zero unexpected
failures. Each run skipped one optional model case. With the installed local
package selected, the final run had 333 passes, three known failures, and
zero skipped cases. The active Finder snapshot suppresses inference before the
request reaches the local model.

After the baseline, the ambiguous singular resize command was moved to the
refusal group, the size expectation was corrected to 54 bytes, and one archive
fixture was expanded from two selected files to twelve.

### Converting wrong-result feedback to test candidates

Developers can turn local wrong-result reports into parser test candidates with
`scripts/feedback-to-corpus.mjs`, which also flags reports that parsed but
failed in planning.

## Local plan model

Default and release builds include the native runtime. Model files stay outside
the app bundle and Git. Download the optional package in Settings and use the
local model toggle to control fallback. Voxi downloads from GitHub Releases
(`VOXI_PLAN_MODEL_URL` overrides the HTTPS base URL) and verifies each file
against a pinned SHA-256 hash before installing it. The loader checks the hashes
again and runs inference locally on a worker.

To launch the native development app with the trained structured-plan v4c model:

```bash
cd app && npm run dev:model
```

The development command uses the local exported package at
`~/.local/share/voxi/experiments/plan-model-v4c-2026-11-17/native-model`; set
`VOXI_PLAN_MODEL_DIR` to point to a different copy of the same verified package.
A nonempty value takes precedence over the downloaded package.

The desktop app and native CLI default to one thread for Candle's quantized
CPU kernels. To try a different count, set `CANDLE_NUM_THREADS` before launch,
for example `CANDLE_NUM_THREADS=2 npm run dev:model` from `app/`. Restart the
process after changing the value. Values that are not a positive whole number,
including empty and `0`, are treated as `1`. The variable is process-wide, so
child processes inherit it. It leaves the rewriter's separate Rayon pool alone.
Library users and `cargo test` binaries keep Candle's own default unless they
set the variable themselves; see `crates/voxi-tiny-native/README.md`.

Routing and safety rules:

- Default routing is exact saved shortcuts → built-in rules → signed vocabulary
  packs → local `plan_model` fallback. Near-miss shortcuts are checked only after
  a rule and vocabulary miss, before model inference. The model can also recover
  a built-in transfer plan when the source item lookup fails. If inference fails
  or declines, Voxi shows the original lookup error.
- Set `VOXI_MODEL_ROUTING=legacy` to try the model before eligible rules (`0`,
  `false`, and `off` also select legacy mode).
- Hard refusals, shortcuts, and active result lists keep their existing paths.
- Model plans for Trash follow the planner's safety checks. Repeating tasks use
  the schedule found in the command by Voxi's scheduler.
- All model plans go through path validation and confirmation, and their
  previews show a notice above the steps.

This model was enabled at the user's request despite the documented evaluation
errors; see the [training report](testing/plan-model-v4-2026-11-17/REPORT.md).

Run the model integration checks and report-only audit against the real local
package:

```bash
cd app/src-tauri
VOXI_PLAN_MODEL_DIR="$HOME/.local/share/voxi/experiments/plan-model-v4c-2026-11-17/native-model" VOXI_PLAN_AUDIT_OUT=/tmp/voxi-native-plan-audit.jsonl rustup run stable cargo test --locked --lib structured_model_ -- --ignored --nocapture --test-threads=1
```

## Website

`website/` is a static site with no build step. Its look comes from the app
icon: paper, ink, and the red smile that doubles as a sound wave, which ripples
in the hero while the demo command is typed.

Serve it locally with:

```bash
python3 -m http.server -d website
```

In Vercel, import this repo and set **Root Directory** to `website`. Pushes that
only touch the website or docs don't build a new app.

## Releases

See [RELEASING.md](RELEASING.md) for the CI quality gate, versioning, and macOS
signing/notarization configuration.
