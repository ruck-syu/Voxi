# Tiny T5 native inference

Voxi uses this crate to run the pinned v4c Q8 plan model locally with Candle.
The model returns text. The app validates that text before it can produce a
preview and requires confirmation before executing file changes.

## Callable API

```rust
let mut model = voxi_tiny_native::NativeRewriter::load_plan_with_threads(model_dir, 1)?;
let rewrite = model.rewrite(text)?;
```

`load_plan()` uses one Rayon worker. `load_plan_with_threads()` accepts 1–64
workers in a dedicated pool and leaves the host's global pool alone. The API
is blocking, so the app runs inference on a worker thread.

The Voxi desktop app and this CLI default to one thread for Candle's quantized
CPU kernels. Set `CANDLE_NUM_THREADS=2` before launch to try two threads.
Both call `configure_candle_threads()` at startup. It keeps a positive whole
number and replaces an absent, empty, zero, negative or malformed value with
`1`, so Candle never falls back to `RAYON_NUM_THREADS` or the core count.
Candle reads the value once per process. The setting is process-wide, and
child processes the app or CLI starts inherit it.

The CLI's `--threads` option controls the separate Rayon pool. Library users
and `cargo test` binaries do not call `configure_candle_threads()`, so they
keep Candle's own default unless they set `CANDLE_NUM_THREADS` before launch
or call it themselves before any threads start. The model-free
`candle_threads` test probes each setting in a fresh process.

Inputs over 192 tokens are rejected without truncation. The decoder starts
with token 0 and feeds Candle one token at a time. Its key/value cache reuses
the attention state for earlier tokens in the same command. Each step picks
the highest-scoring token, breaking ties by lowest ID. Generation ends at
EOS (token 1) or returns `NoEos` after 256 steps. Both success and error paths
clear the cache before another command can use the model.

## Run the current model

From this crate, set `VOXI_PLAN_MODEL_DIR` to the installed package directory.
The CLI loads the model once and reads one JSON object per line. Each result
includes `rewrite` and `elapsed_ms`. A failed request returns a null rewrite
and an error. The tests include a check that later outputs are unchanged
after a successful request and after a forced token limit.

```sh
rtk rustup run stable cargo test --release --locked -- --include-ignored --test-threads=1
rtk proxy printf '%s\n' '{"id":"1","text":"move PDFs from Downloads to Documents"}' | \
  rtk rustup run stable cargo run --release --locked -- --threads 1
```

## Historical v3 export and benchmarks

The following records describe the original prototype. Its package is
incompatible with the current v4c loader.

The frozen checkpoint is at
`/Users/vishalshekhar/.local/share/voxi/experiments/parser-model-2026-11-15/legacy/out-v3/model_t5-efficient-tiny-v3`.
Generated weights, the Python exporter environment, and Cargo target output stay
under `/Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/`.

```sh
rtk python3 -m venv /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/export-venv
rtk /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/export-venv/bin/python -m pip install gguf==0.19.0 safetensors==0.8.0 numpy==2.5.5
rtk /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/export-venv/bin/python crates/voxi-tiny-native/export_gguf.py \
  --source /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-2026-11-15/legacy/out-v3/model_t5-efficient-tiny-v3 \
  --output /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/model
rtk env CARGO_TARGET_DIR=/Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/target cargo build --release --locked --manifest-path crates/voxi-tiny-native/Cargo.toml
```

Exporter uses GGUF `Q8_0` for every 2D tensor whose row dimension is a multiple
of 32, including `shared.weight` (the 32,101 by 256 shared embedding). Small
relative-attention-bias matrices and 1D layer norms remain F32. The tied
`lm_head.weight` duplicate is omitted; Candle uses `shared.weight` for the
output projection. The GGUF tensor names and dimensions are validated by
Candle's own T5 loader. The config and tokenizer are copied without editing.

### Evidence

`candidate-manifest.json` records original/export/tool/runtime hashes and the
measured package/runtime sizes. The measured model package is 18,985,400 bytes:
GGUF 16,562,016; tokenizer 2,422,598; config 786. This is below the 25,000,000
byte cap. The native arm64 release executable is 7,595,040 bytes; `otool -L`
shows only the OS-provided `libSystem` and `libiconv` dylibs, so there are no
additional bundled runtime libraries. Cargo dependency versions are pinned by
the checked-in `Cargo.lock`.

On this arm64 Mac, the post-fix 300-row parity run is in
`/Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/parity-verified-package/`.
It samples 300 evenly spread rows from the pre-existing 9,940-row
`generated-development` subset in the old v3 FP32 predictions; it uses no new
holdout. The old saved Python FP32 rewrite is the reference, not a new Python
inference run. All 300 native Q8 rewrites match it exactly; there are no
mismatches to list. Three warmups precede 40 evenly spread timings. Timing
includes tokenization, encoder/decoder inference, and decode, excludes model
load, and reports 67.04 ms p95 / 41.50 ms median (index floor of sorted 40
samples at `floor((n-1)*0.95)`). Model load was 107.55 ms.

Failure behavior was exercised on-device: missing model directory and invalid
GGUF report load errors; malformed JSON, absent/non-string text, and empty
text produce per-line errors; an over-limit 416-token sentence is rejected
without truncation; an under-limit input whose model output does not reach EOS
returns `max_new_tokens reached without eos`. This last deliberately long
generation took about 453 ms in the current smoke run,
so the 200 ms p95 evidence applies to the
specified known-development sample, not a worst-case 64-token output guarantee.

Re-run parity and latency with:

```sh
rtk python3 crates/voxi-tiny-native/run_parity.py \
  --reference /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-2026-11-15/v3-local-fp32/predictions.jsonl \
  --binary /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/target/release/voxi-tiny-native \
  --model-dir /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/model \
  --output /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/parity-q8-new
```

Re-run the failure cases and save their raw evidence with:

```sh
rtk python3 crates/voxi-tiny-native/failure_smoke.py \
  --binary /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/target/release/voxi-tiny-native \
  --model-dir /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/model \
  --output /Users/vishalshekhar/.local/share/voxi/experiments/parser-model-readiness-2026-11-16/native/failure-path-results.json
```

This establishes an export/runtime prototype, not overall readiness: the
independent untouched-bank and semantic-guard results belong to the parent
integration task.

### Parent integration hardening

The parent replaced process-global pool initialization with a per-instance pool,
matched PyTorch first-index argmax tie handling, and flushed CLI responses before
stdin EOF. Two unit regressions pass, along with a real-model multiple-instance
and failed-load retry test after host pool initialization. `parent-runtime-checks.json`
records a live streaming response before stdin closes and rechecked package hashes.

The current candidate manifest supersedes the original benchmark/source fields.
Current parity evidence is under `native/parity-verified-package` in the external
experiment root, with 300/300 generated-development rewrites matching FP32. The
separate adversarial 300 commands match on 297: T032, T073 and S003 differ after
quantization. Thus the export is not universally output-equivalent to FP32.
None of those three commands is an effective model addition when original rules
have priority; the final certificate evaluation must still verify that claim.

## Package identity

The loader pins the versioned `PLAN_PACKAGE_ID` to SHA-256 hashes of all three
package files. It parses the exact verified buffers, including GGUF, rather than
reading the paths again after verification. A valid but replaced config/tokenizer
or weights file therefore fails closed as `PackageMismatch`. This closes the
packaging finding in `../review-native-before-freeze.md`; new exports require an
explicit candidate/version update and validation, not an unverified runtime switch.
The failure harness includes a valid JSON config with a changed decoder-start
ID and requires rejection before input/inference.
