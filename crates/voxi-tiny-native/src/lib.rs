use candle_core::{Device, Tensor};
use candle_transformers::models::quantized_t5::{Config, T5ForConditionalGeneration, VarBuilder};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Instant};
use tokenizers::Tokenizer;

const CONFIG_SHA256: &str = "d833cc011ea12e96ff11e8c718223206a7a8985f35e553684602bcfb432aede9";
pub const PLAN_PACKAGE_ID: &str = "voxi-plan-v4c-q8_0-2026-11-17";
pub const PLAN_PACKAGE_BYTES: u64 = 18_985_148;
pub const PLAN_FILES: [&str; 3] = ["config.json", "tokenizer.json", "model-q8_0.gguf"];
const PLAN_TOKENIZER_SHA256: &str =
    "c9dda81803280849da5f5c63f9c6781cebd0c866601099fa201d28f5f68f6db8";
const PLAN_WEIGHTS_SHA256: &str =
    "7f0c2139e54d682d9acb7bf477ec938975f5f169a049af633ea81beea17deb99";

/// Default Candle's quantized CPU kernels to one thread. Candle reads
/// `CANDLE_NUM_THREADS` once per process, independently of the rewriter's
/// dedicated Rayon pool. A valid positive override is kept. An absent, empty,
/// zero, negative or malformed value becomes `1`; otherwise Candle would fall
/// back to `RAYON_NUM_THREADS` or the core count.
///
/// The variable is process-wide and inherited by child processes. Library
/// users and test harnesses that never call this keep Candle's own default.
///
/// # Safety
/// Call at process startup while single-threaded, before any model is loaded.
pub unsafe fn configure_candle_threads() {
    let valid = std::env::var("CANDLE_NUM_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .is_some_and(|threads| threads > 0);
    if !valid {
        // SAFETY: the caller guarantees exclusive access to the environment.
        unsafe { std::env::set_var("CANDLE_NUM_THREADS", "1") };
    }
}

#[derive(Debug)]
pub enum NativeError {
    InvalidInput(String),
    InputTooLong { actual: usize, limit: usize },
    NoEos,
    PackageMismatch { file: String },
    Model(String),
}

impl std::fmt::Display for NativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(s) => write!(f, "invalid_input: {s}"),
            Self::InputTooLong { actual, limit } => {
                write!(f, "input_too_long: {actual} tokens exceeds {limit}")
            }
            Self::NoEos => write!(f, "max_new_tokens reached without eos"),
            Self::PackageMismatch { file } => write!(
                f,
                "package_mismatch: {file} is not part of the pinned model package"
            ),
            Self::Model(s) => write!(f, "model_error: {s}"),
        }
    }
}

impl std::error::Error for NativeError {}

#[derive(Deserialize)]
struct ConfigIds {
    eos_token_id: usize,
    pad_token_id: usize,
    decoder_start_token_id: usize,
}

pub struct NativeRewriter {
    pool: rayon::ThreadPool,
    core: RewriterCore,
}

struct RewriterCore {
    model: T5ForConditionalGeneration,
    tokenizer: Tokenizer,
    device: Device,
    eos_id: usize,
    start_id: usize,
    max_input: usize,
    max_output: usize,
    unknown_id: Option<u32>,
}

impl NativeRewriter {
    pub fn load_plan(model_dir: impl AsRef<Path>) -> Result<Self, NativeError> {
        Self::load_plan_with_threads(model_dir, 1)
    }

    /// Load the pinned plan model with a dedicated CPU pool.
    pub fn load_plan_with_threads(
        model_dir: impl AsRef<Path>,
        threads: usize,
    ) -> Result<Self, NativeError> {
        if threads == 0 || threads > 64 {
            return Err(NativeError::InvalidInput(
                "threads must be between 1 and 64".into(),
            ));
        }
        let dir = model_dir.as_ref();
        let [config, tokenizer, weights] = PLAN_FILES;
        let cfg_bytes = verified_bytes(dir, config)?;
        let tokenizer_bytes = verified_bytes(dir, tokenizer)?;
        let model_bytes = verified_bytes(dir, weights)?;
        let ids: ConfigIds = serde_json::from_slice(&cfg_bytes).map_err(model_err)?;
        let mut cfg: Config = serde_json::from_slice(&cfg_bytes).map_err(model_err)?;
        cfg.use_cache = true;
        let mut tokenizer = Tokenizer::from_bytes(&tokenizer_bytes)
            .map_err(|e| NativeError::Model(e.to_string()))?;
        // Disable the tokenizer’s built-in truncation
        // so length validation sees the complete token sequence and refuses it.
        tokenizer
            .with_truncation(None)
            .map_err(|e| NativeError::Model(e.to_string()))?;
        let device = Device::Cpu;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(|e| NativeError::Model(format!("cannot configure CPU threads: {e}")))?;
        let model = pool.install(|| {
            let vb = VarBuilder::from_gguf_buffer(&model_bytes, &device).map_err(model_err)?;
            T5ForConditionalGeneration::load(vb, &cfg).map_err(model_err)
        })?;
        let _ = ids.pad_token_id;
        let unknown_id = tokenizer.token_to_id("<unk>");
        Ok(Self {
            pool,
            core: RewriterCore {
                model,
                tokenizer,
                device,
                eos_id: ids.eos_token_id,
                start_id: ids.decoder_start_token_id,
                max_input: 192,
                max_output: 256,
                unknown_id,
            },
        })
    }

    /// Deterministic CPU greedy rewrite. Errors are refusals; no truncation occurs.
    pub fn rewrite(&mut self, text: &str) -> Result<String, NativeError> {
        let core = &mut self.core;
        // The model is reused across commands. Discard this command's
        // attention state even if decoding failed or hit the token limit.
        self.pool.install(|| {
            then_reset(
                core,
                |core| core.rewrite(text),
                |core| core.model.clear_kv_cache(),
            )
        })
    }
}

/// Run one command, then reset per-command state whatever the outcome.
fn then_reset<S, R>(state: &mut S, run: impl FnOnce(&mut S) -> R, reset: impl FnOnce(&mut S)) -> R {
    let result = run(state);
    reset(state);
    result
}

impl RewriterCore {
    fn rewrite(&mut self, text: &str) -> Result<String, NativeError> {
        if text.trim().is_empty() {
            return Err(NativeError::InvalidInput("text is empty".into()));
        }
        let encoding = self
            .tokenizer
            .encode(text, true)
            .map_err(|e| NativeError::InvalidInput(e.to_string()))?;
        let input_ids = encoding.get_ids();
        if input_ids.is_empty() {
            return Err(NativeError::InvalidInput(
                "tokenizer produced no tokens".into(),
            ));
        }
        if self.unknown_id.is_some_and(|id| input_ids.contains(&id)) {
            return Err(NativeError::InvalidInput(
                "unknown characters; quote literal names so they can be preserved exactly".into(),
            ));
        }
        if input_ids.len() > self.max_input {
            return Err(NativeError::InputTooLong {
                actual: input_ids.len(),
                limit: self.max_input,
            });
        }
        let input =
            Tensor::from_slice(input_ids, (1, input_ids.len()), &self.device).map_err(model_err)?;
        let encoder = self.model.encode(&input).map_err(model_err)?;
        let mut token = self.start_id as u32;
        let mut generated = Vec::with_capacity(self.max_output);
        for _ in 0..self.max_output {
            // Candle already has the preceding tokens in its self-attention cache.
            let decoder = Tensor::from_slice(&[token], (1, 1), &self.device).map_err(model_err)?;
            let logits = self.model.decode(&decoder, &encoder).map_err(model_err)?;
            let logits = logits
                .squeeze(0)
                .map_err(model_err)?
                .to_vec1::<f32>()
                .map_err(model_err)?;
            token = greedy_token(&logits)?;
            if token as usize == self.eos_id {
                return self
                    .tokenizer
                    .decode(&generated, true)
                    .map_err(|e| NativeError::Model(e.to_string()));
            }
            generated.push(token);
        }
        Err(NativeError::NoEos)
    }
}

pub fn timed_rewrite(
    rewriter: &mut NativeRewriter,
    text: &str,
) -> (Result<String, NativeError>, f64) {
    let t = Instant::now();
    let value = rewriter.rewrite(text);
    (value, t.elapsed().as_secs_f64() * 1000.0)
}

fn verify_identity(bytes: &[u8], expected: &str, file: &str) -> Result<(), NativeError> {
    if format!("{:x}", Sha256::digest(bytes)) != expected {
        return Err(NativeError::PackageMismatch {
            file: file.to_string(),
        });
    }
    Ok(())
}

/// Check that a file belongs to the pinned model package before installing it.
pub fn verify_package_file(file_name: &str, bytes: &[u8]) -> Result<(), NativeError> {
    let expected = match file_name {
        "config.json" => CONFIG_SHA256,
        "tokenizer.json" => PLAN_TOKENIZER_SHA256,
        "model-q8_0.gguf" => PLAN_WEIGHTS_SHA256,
        _ => {
            return Err(NativeError::PackageMismatch {
                file: file_name.to_string(),
            })
        }
    };
    verify_identity(bytes, expected, file_name)
}

fn verified_bytes(dir: &Path, name: &str) -> Result<Vec<u8>, NativeError> {
    let path = dir.join(name);
    if !path.is_file() {
        return Err(NativeError::Model(format!("missing {}", path.display())));
    }
    let bytes = fs::read(path).map_err(model_err)?;
    verify_package_file(name, &bytes)?;
    // The exact verified bytes are parsed, not a second read of a mutable path.
    Ok(bytes)
}

fn model_err(e: impl std::fmt::Display) -> NativeError {
    NativeError::Model(e.to_string())
}

// Match PyTorch argmax: equal maxima choose the first token ID.
fn greedy_token(logits: &[f32]) -> Result<u32, NativeError> {
    if logits.is_empty() || logits.iter().any(|value| !value.is_finite()) {
        return Err(NativeError::Model("empty or non-finite logits".into()));
    }
    let mut best = 0;
    for index in 1..logits.len() {
        if logits[index] > logits[best] {
            best = index;
        }
    }
    Ok(best as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_but_different_package_bytes_are_rejected() {
        let abc_sha = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_identity(b"abc", abc_sha, "fixture").is_ok());
        assert!(matches!(
            verify_identity(b"abd", abc_sha, "fixture"),
            Err(NativeError::PackageMismatch { .. })
        ));
    }

    #[test]
    fn argmax_ties_match_pytorch_and_invalid_logits_refuse() {
        assert_eq!(greedy_token(&[0.0, 2.0, 2.0]).unwrap(), 1);
        assert!(greedy_token(&[]).is_err());
        assert!(greedy_token(&[f32::NAN, 1.0]).is_err());
    }

    #[test]
    fn package_verification_rejects_unknown_names_and_invalid_bytes() {
        for file in PLAN_FILES
            .into_iter()
            .chain(["other.json", "../config.json"])
        {
            assert!(matches!(
                verify_package_file(file, b"invalid file"),
                Err(NativeError::PackageMismatch { file: rejected }) if rejected == file
            ));
        }
    }

    #[test]
    fn per_command_state_is_reset_after_success_and_refusal() {
        // Stand-in for the decoder cache: each command appends its tokens.
        let mut cache: Vec<u32> = Vec::new();
        let mut command = |tokens: &[u32], ok: bool| {
            then_reset(
                &mut cache,
                |cache| {
                    assert!(cache.is_empty(), "stale state from an earlier command");
                    cache.extend_from_slice(tokens);
                    if ok {
                        Ok(cache.len())
                    } else {
                        Err(NativeError::NoEos)
                    }
                },
                Vec::clear,
            )
        };
        assert_eq!(command(&[1, 2], true).unwrap(), 2);
        assert!(matches!(
            command(&[3, 4, 5], false),
            Err(NativeError::NoEos)
        ));
        assert_eq!(command(&[6], true).unwrap(), 1);
    }

    #[test]
    fn failed_load_does_not_poison_later_load_attempts() {
        let missing =
            std::env::temp_dir().join(format!("voxi-missing-model-{}", std::process::id()));
        for _ in 0..2 {
            let error = NativeRewriter::load_plan(&missing)
                .err()
                .expect("missing model must refuse");
            assert!(error.to_string().contains("missing"), "{error}");
        }
    }

    #[test]
    #[ignore = "requires VOXI_PLAN_MODEL_DIR pointing to the pinned plan model"]
    fn incremental_decode_is_isolated_after_success_and_token_limit() {
        let dir = std::env::var_os("VOXI_PLAN_MODEL_DIR").expect("model path");
        let mut model = NativeRewriter::load_plan(dir).unwrap();
        // Exact outputs from the uncached decoder for this package.
        let daily = "create a folder in downloads called PDFS and move pdfs into it everyday";
        let daily_plan = r#"["plan",[["mkdir","PDFS","Downloads"],["move","pdfs","Downloads",["ref",0]]],["repeat",1,"days",null]]"#;
        let transfer = "move PDFs from Downloads to Documents";
        let transfer_plan = r#"["plan",[["move","pdfs","Downloads","Documents"]],null]"#;

        assert_eq!(model.rewrite(daily).unwrap(), daily_plan);
        assert_eq!(model.rewrite(transfer).unwrap(), transfer_plan);

        let limit = model.core.max_output;
        model.core.max_output = 8;
        assert!(matches!(model.rewrite(daily), Err(NativeError::NoEos)));
        model.core.max_output = limit;
        assert_eq!(model.rewrite(transfer).unwrap(), transfer_plan);
        assert_eq!(model.rewrite(daily).unwrap(), daily_plan);
    }

    #[test]
    #[ignore = "requires VOXI_PLAN_MODEL_DIR pointing to the exported local model"]
    fn instances_work_after_host_pool_initialization_and_failed_load() {
        rayon::join(|| 1, || 2); // Simulate a host that already uses Rayon.
        let model_dir = std::env::var("VOXI_PLAN_MODEL_DIR").expect("export path");
        let mut size = 0;
        for name in PLAN_FILES {
            let bytes = fs::read(Path::new(&model_dir).join(name)).unwrap();
            verify_package_file(name, &bytes).unwrap();
            assert!(verify_package_file("unknown", &bytes).is_err());
            size += bytes.len() as u64;
        }
        assert_eq!(size, PLAN_PACKAGE_BYTES);
        let missing =
            std::env::temp_dir().join(format!("voxi-missing-model-{}", std::process::id()));
        assert!(NativeRewriter::load_plan(&missing).is_err());
        let mut first = NativeRewriter::load_plan_with_threads(&model_dir, 1).unwrap();
        let mut second = NativeRewriter::load_plan_with_threads(&model_dir, 2).unwrap();
        let text = "move PDFs from Downloads to Documents";
        assert_eq!(first.rewrite(text).unwrap(), second.rewrite(text).unwrap());
    }
}
