use anyhow::Context;
use candle_core::{DType, Device, Tensor};
use log::{debug, info};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use crate::config::AsrConfig;
use crate::decoder::{compute_mrope_cos_sin, create_causal_mask, KvCache, TextDecoder};
use crate::encoder::AudioEncoder;
use crate::error::AsrError;
use crate::mel::{load_audio_wav, MelExtractor};

pub(crate) const IM_END_TOKEN_ID: i64 = 151645;
pub(crate) const ENDOFTEXT_TOKEN_ID: i64 = 151643;
pub(crate) const ASR_TEXT_SEP_TOKEN_ID: u32 = 151704;

pub(crate) const MEL_SAMPLE_RATE: u32 = 16000;
const N_FFT:           usize = 400;
const HOP_LENGTH:      usize = 160;

pub(crate) const TOK_IM_START:  i64 = 151644;
pub(crate) const TOK_SYSTEM:    i64 = 8948;
pub(crate) const TOK_NEWLINE:   i64 = 198;
pub(crate) const TOK_IM_END:    i64 = IM_END_TOKEN_ID;
pub(crate) const TOK_USER:      i64 = 872;
pub(crate) const TOK_ASSISTANT: i64 = 77091;

#[non_exhaustive]
pub struct TranscribeOptions {
    pub language: Option<String>,
    pub context: String,
    pub max_new_tokens: usize,
    pub abort: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self { context: String::new(), language: None, max_new_tokens: 512, abort: None }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("transcription cancelled")]
pub struct Cancelled;

pub(crate) fn check_abort(aborted: &dyn Fn() -> bool) -> anyhow::Result<()> {
    if aborted() {
        return Err(Cancelled.into());
    }
    Ok(())
}

impl TranscribeOptions {
    pub fn with_max_new_tokens(mut self, max_new_tokens: usize) -> Self {
        self.max_new_tokens = max_new_tokens;
        self
    }

    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    pub fn with_abort(mut self, abort: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.abort = Some(std::sync::Arc::new(abort));
        self
    }
}

#[non_exhaustive]
pub struct TranscribeResult {
    pub text: String,
    pub language: String,
    pub raw_output: String,
}

pub(crate) struct AsrInferenceInner {
    pub(crate) audio_encoder: AudioEncoder,
    pub(crate) text_decoder: TextDecoder,
    pub(crate) mel_extractor: MelExtractor,
    pub(crate) tokenizer: tokenizers::Tokenizer,
    pub(crate) config: AsrConfig,
    pub(crate) device: Device,
}

unsafe impl Send for AsrInferenceInner {}

pub struct AsrInference {
    pub(crate) inner: Mutex<AsrInferenceInner>,
}

impl AsrInference {
    pub fn load(model_dir: &Path, device: Device) -> crate::Result<Self> {
        info!("Loading config...");
        let (config, hf_layout) = AsrConfig::from_file(&model_dir.join("config.json"))
            .context("load config")
            .map_err(AsrError::ModelLoad)?;

        let (mut weights, tokenizer) = std::thread::scope(|scope| {
            let tokenizer = scope.spawn(|| {
                info!("Loading tokenizer...");
                tokenizers::Tokenizer::from_file(model_dir.join("tokenizer.json"))
                    .map_err(|e| anyhow::anyhow!("tokenizer load failed: {}", e))
            });
            info!("Loading weights (this may take a moment)...");
            let weights = load_weights(model_dir, &device).context("load weights");
            let tokenizer = tokenizer.join()
                .map_err(|_| anyhow::anyhow!("tokenizer loading thread panicked"));
            Ok::<_, AsrError>((
                weights.map_err(AsrError::ModelLoad)?,
                tokenizer.map_err(AsrError::ModelLoad)?.map_err(AsrError::ModelLoad)?,
            ))
        })?;
        if hf_layout {
            weights = remap_hf_weights(weights);
        }
        info!("Loaded {} weight tensors", weights.len());

        maybe_convert_weights_for_cpu(&mut weights, &device);

        info!("Model loaded successfully.");
        Self::build_engine(config, weights, tokenizer, device).map_err(AsrError::ModelLoad)
    }

    #[cfg(feature = "hub")]
    pub fn from_pretrained(model_id: &str, cache_dir: &Path, device: Device) -> crate::Result<Self> {
        let model_dir = crate::hub::ensure_model_cached(model_id, cache_dir).map_err(AsrError::ModelLoad)?;
        Self::load(&model_dir, device)
    }

    fn build_engine(
        config: AsrConfig,
        weights: HashMap<String, Tensor>,
        tokenizer: tokenizers::Tokenizer,
        device: Device,
    ) -> anyhow::Result<Self> {
        info!("Loading audio encoder...");
        let audio_encoder = AudioEncoder::load(
            &weights,
            "thinker.audio_tower",
            &config.thinker_config.audio_config,
            &device,
        )
        .context("load audio encoder")?;

        info!("Loading text decoder...");
        let text_decoder = TextDecoder::load(
            &weights,
            "thinker.model",
            &config.thinker_config.text_config,
        )
        .context("load text decoder")?;

        let mel_extractor = MelExtractor::new(
            N_FFT,
            HOP_LENGTH,
            config.thinker_config.audio_config.num_mel_bins,
            MEL_SAMPLE_RATE,
        );

        let inner = AsrInferenceInner { audio_encoder, text_decoder, mel_extractor, tokenizer, config, device };
        Ok(AsrInference { inner: Mutex::new(inner) })
    }

    pub fn transcribe(
        &self,
        audio_path: &str,
        options: TranscribeOptions,
    ) -> crate::Result<TranscribeResult> {
        info!("Loading audio: {}", audio_path);
        let samples = load_audio_wav(audio_path, MEL_SAMPLE_RATE)?;
        info!("Audio: {} samples @ {}Hz", samples.len(), MEL_SAMPLE_RATE);
        let inner = self.inner.lock()
            .map_err(|_| AsrError::Inference(anyhow::anyhow!("mutex poisoned")))?;
        inner.run_inference(&samples, &options).map_err(AsrError::Inference)
    }

    pub fn transcribe_samples(
        &self,
        samples: &[f32],
        options: TranscribeOptions,
    ) -> crate::Result<TranscribeResult> {
        let inner = self.inner.lock()
            .map_err(|_| AsrError::Inference(anyhow::anyhow!("mutex poisoned")))?;
        inner.run_inference(samples, &options).map_err(AsrError::Inference)
    }
}

impl AsrInferenceInner {
    pub(crate) fn run_inference(
        &self,
        samples: &[f32],
        options: &TranscribeOptions,
    ) -> anyhow::Result<TranscribeResult> {
        let aborted = || options.abort.as_ref().is_some_and(|f| f());
        if aborted() {
            return Err(Cancelled.into());
        }
        let audio_embeds = self.encode_audio_with_abort(samples, &aborted)?;
        let generated_ids = self.generate_with_abort(
            &audio_embeds,
            options.language.as_deref(),
            &options.context,
            None,
            options.max_new_tokens,
            &aborted,
        )?;
        self.decode_result(&generated_ids, options.language.as_deref())
    }

    fn encode_audio_with_abort(&self, samples: &[f32], aborted: &dyn Fn() -> bool) -> anyhow::Result<Tensor> {
        check_abort(aborted)?;
        let (mel_data, n_mels, n_frames) = self.mel_extractor.extract(samples)?;
        check_abort(aborted)?;
        debug!("Mel: {}×{} frames", n_mels, n_frames);
        let mel = Tensor::from_vec(mel_data, (n_mels, n_frames), &self.device)?;
        let audio_embeds = self.audio_encoder.forward_with_abort(&mel, aborted)?;
        check_abort(aborted)?;
        info!("Audio tokens: {}", audio_embeds.dims()[0]);
        Ok(audio_embeds)
    }

    pub(crate) fn generate(
        &self,
        audio_embeds: &Tensor,
        language: Option<&str>,
        prefix_text: Option<&str>,
        max_new_tokens: usize,
    ) -> anyhow::Result<Vec<u32>> {
        self.generate_with_abort(audio_embeds, language, "", prefix_text, max_new_tokens, &|| false)
    }

    pub(crate) fn generate_with_abort(
        &self,
        audio_embeds: &Tensor,
        language: Option<&str>,
        context: &str,
        prefix_text: Option<&str>,
        max_new_tokens: usize,
        aborted: &dyn Fn() -> bool,
    ) -> anyhow::Result<Vec<u32>> {
        check_abort(aborted)?;
        let num_audio_tokens = audio_embeds.dims()[0];

        let (input_ids, audio_start_pos) =
            self.build_prompt(num_audio_tokens, language, context, prefix_text)?;
        let seq_len = input_ids.len();

        let before_ids: Vec<i64> = input_ids[..audio_start_pos].to_vec();
        let after_ids: Vec<i64> = input_ids[audio_start_pos + num_audio_tokens..].to_vec();

        let before_t =
            Tensor::from_vec(before_ids, (audio_start_pos,), &self.device)?.to_dtype(DType::U32)?;
        let after_t = Tensor::from_vec(
            after_ids,
            (input_ids.len() - audio_start_pos - num_audio_tokens,),
            &self.device,
        )?
        .to_dtype(DType::U32)?;

        let before_emb = self.text_decoder.embed(&before_t)?;
        let after_emb = self.text_decoder.embed(&after_t)?;
        let audio_emb = audio_embeds.to_dtype(before_emb.dtype())?;

        let hidden_states =
            Tensor::cat(&[&before_emb, &audio_emb, &after_emb], 0)?.unsqueeze(0)?;

        let text_cfg = &self.config.thinker_config.text_config;
        let total_positions = seq_len + max_new_tokens;
        let all_pos: Vec<i64> = (0..total_positions as i64).collect();
        let full_ids: [Vec<i64>; 3] = [all_pos.clone(), all_pos.clone(), all_pos.clone()];
        let (cos_table, sin_table) = compute_mrope_cos_sin(
            &full_ids,
            text_cfg.head_dim,
            text_cfg.rope_theta,
            &text_cfg.mrope_section(),
            text_cfg.mrope_interleaved(),
            &self.device,
        )?;

        let cos = cos_table.narrow(0, 0, seq_len)?;
        let sin = sin_table.narrow(0, 0, seq_len)?;

        check_abort(aborted)?;
        let mask = create_causal_mask(seq_len, 0, &self.device)?;
        let mut kv_cache = KvCache::new(text_cfg.num_hidden_layers);

        let logits = self.text_decoder.forward_with_abort(
            &hidden_states,
            &cos,
            &sin,
            &mut kv_cache,
            Some(&mask),
            aborted,
        )?;

        let mut generated_ids: Vec<u32> = Vec::new();
        let eos_ids: &[i64] = &[ENDOFTEXT_TOKEN_ID, IM_END_TOKEN_ID];

        let mut next_logits = logits.narrow(1, seq_len - 1, 1)?.squeeze(1)?;
        let mut current_pos = seq_len;

        for step_idx in 0..max_new_tokens {
            if aborted() {
                return Err(Cancelled.into());
            }
            let next_token = next_logits.argmax(1)?.to_vec1::<u32>()?[0];

            if log::log_enabled!(log::Level::Debug) {
                let logits_f32 = next_logits.to_dtype(candle_core::DType::F32)?;
                let logits_vec = logits_f32.to_vec2::<f32>()?[0].clone();
                let mut indexed: Vec<(f32, u32)> = logits_vec
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| (v, i as u32))
                    .collect();
                indexed.sort_by(|a, b| b.0.total_cmp(&a.0));
                let top10: Vec<String> = indexed
                    .iter()
                    .take(10)
                    .map(|(score, tok)| format!("{}({:.2})", tok, score))
                    .collect();
                debug!(
                    "  step {:2}: top10 = {}  chosen={}",
                    step_idx,
                    top10.join(" "),
                    next_token
                );
            }

            if eos_ids.contains(&(next_token as i64)) {
                break;
            }

            generated_ids.push(next_token);

            let next_id_t =
                Tensor::from_vec(vec![next_token], (1,), &self.device)?;
            let next_emb = self.text_decoder.embed(&next_id_t)?.unsqueeze(0)?;

            let new_cos = cos_table.narrow(0, current_pos, 1)?;
            let new_sin = sin_table.narrow(0, current_pos, 1)?;

            let past_len = kv_cache.seq_len();
            let step_mask = create_causal_mask(1, past_len, &self.device)?;

            let step_logits = self.text_decoder.forward_with_abort(
                &next_emb,
                &new_cos,
                &new_sin,
                &mut kv_cache,
                Some(&step_mask),
                aborted,
            )?;

            next_logits = step_logits.squeeze(1)?;
            current_pos += 1;
        }

        info!("Generated {} tokens", generated_ids.len());
        Ok(generated_ids)
    }

    pub(crate) fn decode_result(
        &self,
        generated_ids: &[u32],
        language: Option<&str>,
    ) -> anyhow::Result<TranscribeResult> {
        let raw_text = self
            .tokenizer
            .decode(generated_ids, true)
            .map_err(|e| anyhow::anyhow!("decode: {}", e))?;

        let (lang, text) = if language.is_some() {
            ("forced".to_string(), raw_text.trim().to_string())
        } else if let Some(sep_pos) =
            generated_ids.iter().position(|&id| id == ASR_TEXT_SEP_TOKEN_ID)
        {
            let lang_ids: Vec<u32> = generated_ids[..sep_pos].to_vec();
            let text_ids: Vec<u32> = generated_ids[sep_pos + 1..].to_vec();
            let lang_raw = self
                .tokenizer
                .decode(&lang_ids, true)
                .map_err(|e| anyhow::anyhow!("decode lang: {}", e))?;
            let text_raw = self
                .tokenizer
                .decode(&text_ids, true)
                .map_err(|e| anyhow::anyhow!("decode text: {}", e))?;
            let lang =
                lang_raw.strip_prefix("language ").unwrap_or(&lang_raw).trim().to_string();
            (lang, text_raw.trim().to_string())
        } else {
            parse_asr_output(&raw_text, false)
        };
        Ok(TranscribeResult { text, language: lang, raw_output: raw_text })
    }

    #[allow(dead_code)]
    pub(crate) fn tokenizer_encode(&self, text: &str) -> anyhow::Result<Vec<u32>> {
        let enc = self
            .tokenizer
            .encode(text, false)
            .map_err(|e| anyhow::anyhow!("encode: {}", e))?;
        Ok(enc.get_ids().to_vec())
    }

    pub(crate) fn tokenizer_decode(&self, ids: &[u32]) -> anyhow::Result<String> {
        self.tokenizer
            .decode(ids, true)
            .map_err(|e| anyhow::anyhow!("decode: {}", e))
    }

    pub(crate) fn build_prompt(
        &self,
        num_audio_tokens: usize,
        language: Option<&str>,
        context: &str,
        prefix_text: Option<&str>,
    ) -> anyhow::Result<(Vec<i64>, usize)> {
        let cfg = &self.config.thinker_config;
        let mut tokens = vec![TOK_IM_START, TOK_SYSTEM, TOK_NEWLINE];
        if !context.is_empty() {
            let enc = self.tokenizer.encode(context, false).map_err(|e| anyhow::anyhow!("encode vocabulary: {}", e))?;
            tokens.extend(enc.get_ids().iter().map(|&id| i64::from(id)));
        }
        tokens.extend_from_slice(&[
            TOK_IM_END,
            TOK_NEWLINE,
            TOK_IM_START,
            TOK_USER,
            TOK_NEWLINE,
            cfg.audio_start_token_id,
        ]);

        let audio_start_pos = tokens.len();
        tokens.extend(std::iter::repeat_n(cfg.audio_token_id, num_audio_tokens));

        tokens.extend_from_slice(&[
            cfg.audio_end_token_id,
            TOK_IM_END,
            TOK_NEWLINE,
            TOK_IM_START,
        ]);

        if let Some(lang) = language {
            tokens.push(TOK_ASSISTANT);
            tokens.push(TOK_NEWLINE);
            let prefix = format!("language {}", capitalize_first(lang));
            let enc = self
                .tokenizer
                .encode(prefix.as_str(), false)
                .map_err(|e| anyhow::anyhow!("encode: {}", e))?;
            tokens.extend(enc.get_ids().iter().map(|&id| id as i64));
        } else {
            tokens.push(TOK_ASSISTANT);
            tokens.push(TOK_NEWLINE);
        }

        if let Some(prefix) = prefix_text {
            if !prefix.is_empty() {
                let enc = self
                    .tokenizer
                    .encode(prefix, false)
                    .map_err(|e| anyhow::anyhow!("encode prefix: {}", e))?;
                tokens.extend(enc.get_ids().iter().map(|&id| id as i64));
            }
        }

        Ok((tokens, audio_start_pos))
    }
}

fn parse_asr_output(raw: &str, language_forced: bool) -> (String, String) {
    if language_forced {
        return ("forced".to_string(), raw.trim().to_string());
    }
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("language ") {
        if let Some(pos) = rest.find("<asr_text>") {
            let lang = rest[..pos].trim().to_string();
            let text = rest[pos + "<asr_text>".len()..].trim().to_string();
            return (lang, text);
        }
        let mut lang_end = rest.len();
        for (i, c) in rest.char_indices() {
            if c.is_whitespace() || !c.is_alphabetic() {
                lang_end = i;
                break;
            }
        }
        if lang_end > 0 && lang_end < rest.len() {
            let lang = rest[..lang_end].to_string();
            let text = rest[lang_end..].trim().to_string();
            return (lang, text);
        }
    }
    ("unknown".to_string(), raw.to_string())
}

fn capitalize_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

fn maybe_convert_weights_for_cpu(weights: &mut HashMap<String, Tensor>, device: &Device) {
    if !device.is_cpu() {
        return;
    }
    let mut converted = 0usize;
    for (name, tensor) in weights.iter_mut() {
        match tensor.dtype() {
            DType::BF16 | DType::F16 => match tensor.to_dtype(DType::F32) {
                Ok(t) => {
                    *tensor = t;
                    converted += 1;
                }
                Err(e) => {
                    log::warn!("Failed to convert {name} to F32: {e}");
                }
            },
            _ => {}
        }
    }
    if converted > 0 {
        info!(
            "Converted {converted} weight tensors from BF16/F16 to F32 for CPU inference"
        );
    }
}

fn remap_hf_weights(weights: HashMap<String, Tensor>) -> HashMap<String, Tensor> {
    weights
        .into_iter()
        .map(|(name, tensor)| (remap_hf_name(&name), tensor))
        .collect()
}

pub(crate) fn remap_hf_name(name: &str) -> String {
    const RULES: [(&str, &str); 4] = [
        ("model.multi_modal_projector.linear_1.", "thinker.audio_tower.proj1."),
        ("model.multi_modal_projector.linear_2.", "thinker.audio_tower.proj2."),
        ("model.audio_tower.", "thinker.audio_tower."),
        ("model.language_model.", "thinker.model."),
    ];
    for (from, to) in RULES {
        if let Some(rest) = name.strip_prefix(from) {
            return format!("{to}{rest}");
        }
    }
    name.to_string()
}

fn load_weights(model_dir: &Path, device: &Device) -> anyhow::Result<HashMap<String, Tensor>> {
    let index_path = model_dir.join("model.safetensors.index.json");
    if index_path.exists() {
        let index_content = std::fs::read_to_string(&index_path)?;
        let index: serde_json::Value = serde_json::from_str(&index_content)?;
        let weight_map = index["weight_map"]
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("invalid index.json"))?;

        let mut shard_files: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for v in weight_map.values() {
            if let Some(s) = v.as_str() {
                shard_files.insert(s.to_string());
            }
        }

        let mut all_weights = HashMap::new();
        for shard in shard_files {
            let shard_path = model_dir.join(&shard);
            let w = load_checkpoint(&shard_path, device)?;
            all_weights.extend(w);
        }
        return Ok(all_weights);
    }

    let model_path = model_dir.join("model.safetensors");
    load_checkpoint(&model_path, device)
}

fn load_checkpoint(path: &Path, device: &Device) -> anyhow::Result<HashMap<String, Tensor>> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new().read(true).share_mode(1).open(path)?;
        let mapping = unsafe { memmap2::Mmap::map(&file)? };
        let checkpoint = candle_core::safetensors::SliceSafetensors::new(&mapping)?;
        let mut tensors = checkpoint.tensors();
        tensors.sort_unstable_by_key(|(_, view)| view.data().as_ptr());
        let mut weights = HashMap::with_capacity(tensors.len());
        let offset = |view: &[u8]| view.as_ptr() as usize - mapping.as_ptr() as usize;
        let mut pending = tensors.into_iter().peekable();
        while let Some((_, first)) = pending.peek() {
            let start = offset(first.data());
            let len = (mapping.len() - start).min((64 * 1024 * 1024).max(first.data().len()));
            let window = unsafe { memmap2::MmapOptions::new().offset(start as u64).len(len).map(&file)? };
            let loaded = std::iter::from_fn(|| {
                pending.next_if(|(_, view)| offset(view.data()) + view.data().len() <= start + len)
            }).try_for_each(|(name, view)| -> candle_core::Result<()> {
                let pos = offset(view.data()) - start;
                let data = &window[pos..pos + view.data().len()];
                let tensor = Tensor::from_raw_buffer(data, view.dtype().try_into()?, view.shape(), device)?;
                weights.insert(name, tensor);
                Ok(())
            });
            device.synchronize()?;
            loaded?;
        }
        Ok(weights)
    }
    #[cfg(not(windows))]
    candle_core::safetensors::load(path, device).map_err(Into::into)
}

#[cfg(test)]
#[path = "checkpoint_tests.rs"]
mod checkpoint_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires local Qwen checkpoint"]
    fn fixture_cancellation_inside_encoder_and_prefill() {
        use std::cell::Cell;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let device = crate::best_device();
        eprintln!("cancellation fixture device={device:?}");
        let model = AsrInference::load(&root.join("models/Qwen3-ASR-0.6B-hf"), device).unwrap();
        let inner = model.inner.lock().unwrap();
        let mel = Tensor::zeros((128, 100), DType::F32, &inner.device).unwrap();
        let checks = Cell::new(0);
        let error = inner.audio_encoder.forward_with_abort(&mel, &|| {
            checks.set(checks.get() + 1);
            checks.get() == 7
        }).unwrap_err();
        assert!(error.downcast_ref::<Cancelled>().is_some(), "{error:#}");
        assert_eq!(checks.get(), 7);

        let embeds = inner.audio_encoder.forward_with_abort(&mel, &|| false).unwrap();
        checks.set(0);
        let error = inner.generate_with_abort(&embeds, Some("Indonesian"), "", None, 1, &|| {
            checks.set(checks.get() + 1);
            checks.get() == 5
        }).unwrap_err();
        assert!(error.downcast_ref::<Cancelled>().is_some(), "{error:#}");
        assert_eq!(checks.get(), 5);
        inner.generate_with_abort(&embeds, Some("Indonesian"), "", None, 1, &|| false).unwrap();
    }

    #[test]
    fn test_convert_bf16_to_f32_on_cpu() {
        let device = Device::Cpu;
        let t = Tensor::zeros((2, 3), DType::BF16, &device).unwrap();
        let mut weights = HashMap::from([("w".to_string(), t)]);
        maybe_convert_weights_for_cpu(&mut weights, &device);
        assert_eq!(weights["w"].dtype(), DType::F32);
    }

    #[test]
    fn test_convert_f16_to_f32_on_cpu() {
        let device = Device::Cpu;
        let t = Tensor::zeros((2, 3), DType::F16, &device).unwrap();
        let mut weights = HashMap::from([("w".to_string(), t)]);
        maybe_convert_weights_for_cpu(&mut weights, &device);
        assert_eq!(weights["w"].dtype(), DType::F32);
    }

    #[test]
    fn test_convert_preserves_f32() {
        let device = Device::Cpu;
        let t = Tensor::zeros((2, 3), DType::F32, &device).unwrap();
        let mut weights = HashMap::from([("w".to_string(), t)]);
        maybe_convert_weights_for_cpu(&mut weights, &device);
        assert_eq!(weights["w"].dtype(), DType::F32);
    }

    #[test]
    fn test_convert_mixed_dtypes() {
        let device = Device::Cpu;
        let bf16 = Tensor::zeros((2, 2), DType::BF16, &device).unwrap();
        let f32_ = Tensor::zeros((2, 2), DType::F32, &device).unwrap();
        let f16 = Tensor::zeros((2, 2), DType::F16, &device).unwrap();
        let mut weights = HashMap::from([
            ("a".to_string(), bf16),
            ("b".to_string(), f32_),
            ("c".to_string(), f16),
        ]);
        maybe_convert_weights_for_cpu(&mut weights, &device);
        assert_eq!(weights["a"].dtype(), DType::F32);
        assert_eq!(weights["b"].dtype(), DType::F32);
        assert_eq!(weights["c"].dtype(), DType::F32);
    }

    #[test]
    fn test_convert_preserves_values() {
        let device = Device::Cpu;
        let data = vec![1.0f32, 2.0, 3.0, 4.0];
        let t = Tensor::from_vec(data.clone(), (2, 2), &device)
            .unwrap()
            .to_dtype(DType::BF16)
            .unwrap();
        let mut weights = HashMap::from([("w".to_string(), t)]);
        maybe_convert_weights_for_cpu(&mut weights, &device);
        let result = weights["w"].to_vec2::<f32>().unwrap();
        assert_eq!(result, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
    }

    #[test]
    fn test_convert_empty_map() {
        let device = Device::Cpu;
        let mut weights = HashMap::new();
        maybe_convert_weights_for_cpu(&mut weights, &device);
        assert!(weights.is_empty());
    }
}
