use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceoverMode {
    Off,
    Blocks,
    Chatty,
}

impl VoiceoverMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" | "0" => Self::Off,
            "chatty" | "full" | "always" => Self::Chatty,
            _ => Self::Blocks,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmProvider {
    Openai,
    Ollama,
}

impl LlmProvider {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "ollama" => Self::Ollama,
            _ => Self::Openai,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeSettings {
    pub voiceover_mode: VoiceoverMode,
    pub kokoro_voice: String,
    pub kokoro_speed: f32,
    pub crossfade_seconds: f32,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub public_base_url: String,

    pub navidrome_url: String,
    pub navidrome_user: String,
    pub navidrome_password: Option<String>,
    pub navidrome_api_key: Option<String>,
    pub navidrome_client_name: String,
    pub navidrome_register_radio: bool,
    pub navidrome_radio_name: String,

    pub llm_provider: LlmProvider,
    pub llm_url: String,
    pub llm_model: String,
    pub llm_api_key: Option<String>,

    pub kokoro_url: String,
    pub kokoro_voice: String,
    pub kokoro_speed: f32,
    pub voiceover_mode: VoiceoverMode,

    pub ffmpeg_bin: String,
    pub crossfade_seconds: f32,
    pub voice_duck_gain: f32,
    pub dj_block_size: usize,
    pub sync_interval_seconds: u64,
}

impl Config {
    pub fn from_env() -> Self {
        load_dotenv(Path::new(".env"));

        let env_str = |key: &str, default: &str| -> String {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_string())
        };

        let env_opt = |key: &str| -> Option<String> {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let host = env_str("HOST", "0.0.0.0");
        let port = env_str("PORT", "8787").parse().unwrap_or(8787);
        let data_dir = PathBuf::from(env_str("DATA_DIR", "./data"));
        let public_base_url = env_str("PUBLIC_BASE_URL", &format!("http://localhost:{port}"))
            .trim_end_matches('/')
            .to_string();

        let llm_provider = LlmProvider::parse(&env_str("LLM_PROVIDER", "openai"));
        let default_llm_url = match llm_provider {
            LlmProvider::Ollama => "http://localhost:11434",
            LlmProvider::Openai => "http://localhost:8080",
        };
        let llm_url = env_opt("LLM_URL")
            .or_else(|| env_opt("OLLAMA_URL"))
            .unwrap_or_else(|| default_llm_url.to_string())
            .trim_end_matches('/')
            .to_string();
        let llm_model = env_opt("LLM_MODEL")
            .or_else(|| env_opt("OLLAMA_MODEL"))
            .unwrap_or_else(|| match llm_provider {
                LlmProvider::Ollama => "qwen2.5:latest".to_string(),
                LlmProvider::Openai => "auto".to_string(),
            });

        Self {
            host,
            port,
            data_dir,
            public_base_url,
            navidrome_url: env_str("NAVIDROME_URL", "http://localhost:4533")
                .trim_end_matches('/')
                .to_string(),
            navidrome_user: env_str("NAVIDROME_USER", "admin"),
            navidrome_password: env_opt("NAVIDROME_PASSWORD"),
            navidrome_api_key: env_opt("NAVIDROME_API_KEY"),
            navidrome_client_name: env_str("NAVIDROME_CLIENT_NAME", "navidrome-ai-dj"),
            navidrome_register_radio: env_str("NAVIDROME_REGISTER_RADIO", "false")
                .eq_ignore_ascii_case("true"),
            navidrome_radio_name: env_str("NAVIDROME_RADIO_NAME", "Navidrome AI DJ"),
            llm_provider,
            llm_url,
            llm_model,
            llm_api_key: env_opt("LLM_API_KEY"),
            kokoro_url: env_str("KOKORO_URL", "http://localhost:8880")
                .trim_end_matches('/')
                .to_string(),
            kokoro_voice: env_str("KOKORO_VOICE", "af_heart+af_nicole"),
            kokoro_speed: env_str("KOKORO_SPEED", "1.0")
                .parse::<f32>()
                .unwrap_or(1.0)
                .clamp(0.5, 2.0),
            voiceover_mode: VoiceoverMode::parse(&env_str("VOICEOVER_MODE", "blocks")),
            ffmpeg_bin: env_str("FFMPEG_BIN", "ffmpeg"),
            crossfade_seconds: env_str("CROSSFADE_SECONDS", "4.0")
                .parse::<f32>()
                .unwrap_or(4.0)
                .clamp(0.0, 12.0),
            voice_duck_gain: env_str("VOICE_DUCK_GAIN", "0.22")
                .parse::<f32>()
                .unwrap_or(0.22)
                .clamp(0.05, 0.8),
            dj_block_size: env_str("DJ_BLOCK_SIZE", "4")
                .parse::<usize>()
                .unwrap_or(4)
                .clamp(2, 8),
            sync_interval_seconds: env_str("SYNC_INTERVAL_SECONDS", "900")
                .parse::<u64>()
                .unwrap_or(900)
                .max(60),
        }
    }

    pub fn initial_runtime_settings(&self) -> RuntimeSettings {
        RuntimeSettings {
            voiceover_mode: self.voiceover_mode,
            kokoro_voice: self.kokoro_voice.clone(),
            kokoro_speed: self.kokoro_speed,
            crossfade_seconds: self.crossfade_seconds,
        }
    }
}

/// Minimal `.env` loader so the project builds with zero extra config crates.
fn load_dotenv(path: &Path) {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return;
    };
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let mut val = val.trim();
        if (val.starts_with('"') && val.ends_with('"'))
            || (val.starts_with('\'') && val.ends_with('\''))
        {
            if val.len() >= 2 {
                val = &val[1..val.len() - 1];
            }
        }
        if std::env::var_os(key).is_none() {
            // Safe here during single-threaded startup before tokio worker tasks spawn.
            unsafe {
                std::env::set_var(key, val);
            }
        }
    }
}
