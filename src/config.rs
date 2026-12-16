#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(feature = "local")]
pub const ASR_FILE: &str = "ggml-large-v3-turbo.bin";
#[cfg(feature = "local")]
pub const VAD_FILE: &str = "ggml-silero-v6.2.0.bin";
#[cfg(feature = "local")]
pub const ASR_DIR: &str = "whisper-large-v3-turbo";
#[cfg(feature = "local")]
pub const VAD_DIR: &str = "silero-vad-v6.2.0";
#[cfg(feature = "local")]
pub const QWEN_DIR: &str = "Qwen3-ASR-0.6B-hf";
#[cfg(feature = "local")]
pub const QWEN17_DIR: &str = "Qwen3-ASR-1.7B-hf";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    #[cfg_attr(feature = "local", default)]
    #[serde(rename = "whisper")]
    Whisper,
    #[serde(rename = "qwen3-asr")]
    Qwen3Asr,
    #[serde(rename = "qwen3-asr-1.7b")]
    Qwen3Asr17,
    #[serde(rename = "google-chirp-3")]
    #[cfg_attr(not(feature = "local"), default)]
    GoogleChirp3,
    #[serde(rename = "deepseek-asr")]
    DeepSeekAsr,
}

impl Engine {
    #[cfg(not(feature = "local"))]
    pub const ALL: [Self; 2] = [Self::GoogleChirp3, Self::DeepSeekAsr];
    #[cfg(feature = "local")]
    pub const ALL: [Self; 5] = [
        Self::Whisper,
        Self::Qwen3Asr,
        Self::Qwen3Asr17,
        Self::GoogleChirp3,
        Self::DeepSeekAsr,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Whisper => "Whisper large-v3-turbo",
            Self::Qwen3Asr => "Qwen3-ASR 0.6B",
            Self::Qwen3Asr17 => "Qwen3-ASR 1.7B",
            Self::GoogleChirp3 => "Google Cloud - Chirp 3",
            Self::DeepSeekAsr => "DeepSeek ASR",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Self::Whisper => "Whisper",
            Self::Qwen3Asr => "Qwen3 0.6B",
            Self::Qwen3Asr17 => "Qwen3 1.7B",
            Self::GoogleChirp3 => "Chirp 3",
            Self::DeepSeekAsr => "DeepSeek",
        }
    }

    #[cfg(feature = "local")]
    pub fn is_qwen(self) -> bool {
        matches!(self, Self::Qwen3Asr | Self::Qwen3Asr17)
    }

    pub fn is_cloud(self) -> bool {
        matches!(self, Self::GoogleChirp3 | Self::DeepSeekAsr)
    }

    #[cfg(feature = "local")]
    pub fn default_name(self) -> &'static str {
        match self {
            Self::Whisper => r"whisper-large-v3-turbo\ggml-large-v3-turbo.bin",
            Self::Qwen3Asr => QWEN_DIR,
            Self::Qwen3Asr17 => QWEN17_DIR,
            Self::GoogleChirp3 | Self::DeepSeekAsr => "",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    #[default]
    #[serde(rename = "id")]
    Indonesian,
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "en")]
    English,
}

impl Language {
    pub fn chirp_code(self) -> &'static str {
        match self {
            Self::English => "en-US",
            _ => "id-ID",
        }
    }

    pub const ALL: [Self; 3] = [Self::Indonesian, Self::Auto, Self::English];

    #[cfg(feature = "local")]
    pub fn code(self) -> Option<&'static str> {
        match self {
            Self::Indonesian => Some("id"),
            Self::Auto => None,
            Self::English => Some("en"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Indonesian => "Indonesia (id)",
            Self::Auto => "Auto",
            Self::English => "English (US)",
        }
    }

    #[cfg(feature = "local")]
    pub fn qwen_name(self) -> Option<&'static str> {
        match self {
            Self::Indonesian => Some("Indonesian"),
            Self::Auto => None,
            Self::English => Some("English"),
        }
    }
}

pub const VOCABULARY_LIMIT: usize = 512;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "String")]
pub struct Vocabulary(String);

impl From<String> for Vocabulary {
    fn from(input: String) -> Self {
        let cleaned: String = input.chars().filter(|&c| c != '\0').take(VOCABULARY_LIMIT).collect();
        Self(
            cleaned
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

impl Vocabulary {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GoogleConfig {
    pub project: String,
    pub region: String,
    pub monthly_limit_minutes: u32,
}

impl Default for GoogleConfig {
    fn default() -> Self {
        Self {
            project: String::new(),
            region: "us".into(),
            monthly_limit_minutes: 600,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeepSeekConfig {
    pub api_key: String,
    pub monthly_limit_minutes: u32,
}

impl fmt::Debug for DeepSeekConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeepSeekConfig")
            .field("api_key", &if self.api_key.is_empty() { "" } else { "[REDACTED]" })
            .field("monthly_limit_minutes", &self.monthly_limit_minutes)
            .finish()
    }
}

impl Default for DeepSeekConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            monthly_limit_minutes: 600,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub google: GoogleConfig,
    pub deepseek: DeepSeekConfig,
    pub engine: Engine,
    pub asr_model: Option<PathBuf>,
    pub qwen_model: Option<PathBuf>,
    pub qwen17_model: Option<PathBuf>,
    pub vad_model: Option<PathBuf>,
    pub microphone: Option<String>,
    pub language: Language,
    pub shortcut: String,
    pub hold_to_talk: bool,
    pub vocabulary: Vocabulary,
    pub replacements: Vocabulary,
    pub close_to_tray: bool,
    pub auto_startup: bool,
    pub focus_enabled: bool,
    pub keep_screen_on: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            google: GoogleConfig::default(),
            deepseek: DeepSeekConfig::default(),
            engine: Engine::default(),
            asr_model: None,
            qwen_model: None,
            qwen17_model: None,
            vad_model: None,
            microphone: None,
            language: Language::Indonesian,
            hold_to_talk: false,
            vocabulary: Vocabulary::default(),
            replacements: Vocabulary::default(),
            shortcut: DEFAULT_SHORTCUT.into(),
            close_to_tray: true,
            auto_startup: false,
            focus_enabled: false,
            keep_screen_on: false,
        }
    }
}

pub const APP_ID: &str = if cfg!(feature = "local") {
    "fi-whisper"
} else {
    "fi-whisper-cloud"
};
pub const APP_NAME: &str = if cfg!(feature = "local") {
    "fi-whisper"
} else {
    "fi-whisper Cloud"
};
const DEFAULT_SHORTCUT: &str = if cfg!(feature = "local") {
    "Ctrl+Alt+Space"
} else {
    "Ctrl+Alt+Shift+Space"
};

pub fn app_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("fi-whisper"))
}

pub fn config_path() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join(APP_ID).join("config.json"))
}

pub fn google_adc_path() -> Option<PathBuf> {
    std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("gcloud/application_default_credentials.json"))
        })
}

pub fn deepseek_env_key() -> Option<String> {
    std::env::var("DEEPSEEK_API_KEY")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub fn load(path: &Path) -> Result<Option<Config>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("Konfigurasi rusak ({e}). File tidak diubah.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Konfigurasi tidak dapat dibaca: {e}")),
    }
}

pub fn save(path: &Path, config: &Config) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let tmp = path.with_extension("json.tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(config).map_err(io::Error::other)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

#[cfg(feature = "local")]
pub fn default_model(dir: &str, file: &str) -> Option<PathBuf> {
    model_candidates(dir)
        .map(|d| d.join(file))
        .chain(model_candidates(file))
        .find(|p| p.is_file())
}

#[cfg(feature = "local")]
pub fn validate_qwen_dir(dir: &Path) -> Result<(), String> {
    for file in ["config.json", "tokenizer.json"] {
        if !dir.join(file).is_file() {
            return Err(format!("{file} tidak ditemukan"));
        }
    }
    let index = dir.join("model.safetensors.index.json");
    if index.is_file() {
        let bytes = fs::read(index).map_err(|e| format!("Indeks shard tidak dapat dibaca: {e}"))?;
        let index: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| format!("Indeks shard rusak: {e}"))?;
        let weights = index["weight_map"]
            .as_object()
            .filter(|m| !m.is_empty())
            .ok_or("Indeks shard tidak berisi weight_map")?;
        for value in weights.values() {
            let shard = value
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("Nama shard tidak valid")?;
            if !dir.join(shard).is_file() {
                return Err(format!("Shard {shard} tidak ditemukan"));
            }
        }
    } else if !dir.join("model.safetensors").is_file() {
        return Err("model.safetensors atau indeks shard tidak ditemukan".into());
    }
    Ok(())
}

#[cfg(feature = "local")]
pub fn default_model_dir(dir: &str) -> Option<PathBuf> {
    model_candidates(dir).find(|p| validate_qwen_dir(p).is_ok())
}

#[cfg(feature = "local")]
fn model_candidates(name: &str) -> impl Iterator<Item = PathBuf> {
    let mut candidates = Vec::new();
    if let Some(dir) = app_dir() {
        candidates.push(dir.join("models").join(name));
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
    {
        candidates.push(dir.join("models").join(name));
    }
    if let Ok(dir) = std::env::current_dir() {
        candidates.push(dir.join("models").join(name));
    }
    candidates.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "local")]
    #[test]
    fn qwen_requires_complete_single_or_sharded_checkpoint() {
        let dir = std::env::temp_dir().join(format!("fi-whisper-qwen-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert!(validate_qwen_dir(&dir).is_err());
        fs::write(dir.join("config.json"), b"{}").unwrap();
        assert!(validate_qwen_dir(&dir).is_err());
        fs::write(dir.join("tokenizer.json"), b"{}").unwrap();
        assert!(validate_qwen_dir(&dir).is_err());
        fs::write(dir.join("model.safetensors"), b"weights").unwrap();
        assert!(validate_qwen_dir(&dir).is_ok());
        let index = dir.join("model.safetensors.index.json");
        fs::write(
            &index,
            br#"{"weight_map":{"a":"first.safetensors","b":"second.safetensors"}}"#,
        )
        .unwrap();
        assert!(validate_qwen_dir(&dir).is_err());
        fs::remove_file(dir.join("model.safetensors")).unwrap();
        fs::write(dir.join("first.safetensors"), b"a").unwrap();
        assert!(validate_qwen_dir(&dir).is_err());
        fs::write(dir.join("second.safetensors"), b"b").unwrap();
        assert!(validate_qwen_dir(&dir).is_ok());
        for invalid in ["invalid", "{}", r#"{"weight_map":{}}"#, r#"{"weight_map":{"a":42}}"#] {
            fs::write(&index, invalid).unwrap();
            assert!(validate_qwen_dir(&dir).is_err());
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn vocabulary_is_canonical_after_loading_old_config() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "vocabulary": " UGM\r\n\ncu\0DNN  "
        }))
        .unwrap();
        assert_eq!(config.vocabulary.as_str(), "UGM\ncuDNN");
        assert_eq!(serde_json::to_value(&config).unwrap()["vocabulary"], "UGM\ncuDNN");
        assert_eq!(
            Vocabulary::from("é".repeat(VOCABULARY_LIMIT + 1))
                .as_str()
                .chars()
                .count(),
            VOCABULARY_LIMIT
        );
    }

    #[test]
    fn save_load_roundtrip_and_corrupt_file_is_preserved() {
        let dir = std::env::temp_dir().join(format!("fi-whisper-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let config = Config {
            asr_model: Some(PathBuf::from(r"C:\Model ü\a.bin")),
            language: Language::Auto,
            ..Config::default()
        };
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap(), Some(config));

        fs::write(&path, b"{ rusak").unwrap();
        assert!(load(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{ rusak");
        assert_eq!(load(&dir.join("tidak-ada.json")).unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_fields_use_defaults() {
        let config: Config = serde_json::from_str(r#"{"language":"en"}"#).unwrap();
        assert_eq!(config.language, Language::English);
        assert!(!config.focus_enabled);
        assert!(!config.keep_screen_on);
        #[cfg(feature = "local")]
        assert_eq!(config.engine, Engine::Whisper);
        #[cfg(not(feature = "local"))]
        assert_eq!(config.engine, Engine::GoogleChirp3);
        let config: Config = serde_json::from_str(r#"{"engine":"qwen3-asr"}"#).unwrap();
        assert_eq!(config.engine, Engine::Qwen3Asr);
        let config: Config = serde_json::from_str(r#"{"engine":"qwen3-asr-1.7b"}"#).unwrap();
        assert_eq!(config.engine, Engine::Qwen3Asr17);
        let config: Config = serde_json::from_str(r#"{"engine":"deepseek-asr"}"#).unwrap();
        assert_eq!(config.engine, Engine::DeepSeekAsr);
        assert_eq!(config.deepseek.monthly_limit_minutes, 600);
        assert_eq!(config.shortcut, DEFAULT_SHORTCUT);
        assert!(config.close_to_tray);
        assert!(!config.auto_startup);
        let config: Config = serde_json::from_str(r#"{"close_hint_shown":true}"#).unwrap();
        assert!(config.close_to_tray);
        assert!(!config.auto_startup);
    }

    #[cfg(not(feature = "local"))]
    #[test]
    fn cloud_defaults_are_isolated() {
        let c = Config::default();
        assert_eq!(c.engine, Engine::GoogleChirp3);
        assert_eq!(Engine::ALL, [Engine::GoogleChirp3, Engine::DeepSeekAsr]);
        assert_ne!(c.shortcut, "Ctrl+Alt+Space");
        assert_eq!(APP_ID, "fi-whisper-cloud");
    }

    #[test]
    fn chirp_language_codes() {
        assert_eq!(Language::English.chirp_code(), "en-US");
        assert_eq!(Language::Indonesian.chirp_code(), "id-ID");
        assert_eq!(Language::Auto.chirp_code(), "id-ID");
    }

    #[test]
    fn deepseek_debug_redacts_api_key() {
        let cfg = DeepSeekConfig {
            api_key: "sk-secret-123".into(),
            monthly_limit_minutes: 600,
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("sk-secret-123"));
        assert!(rendered.contains("[REDACTED]"));
    }
}
