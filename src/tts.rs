use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::http_client::HttpClient;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoicePreset {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone)]
pub struct KokoroClient {
    base_url: String,
    http: HttpClient,
}

impl KokoroClient {
    pub fn from_config(cfg: &Config, http: HttpClient) -> Self {
        Self {
            base_url: cfg.kokoro_url.clone(),
            http,
        }
    }

    pub async fn healthy(&self) -> bool {
        let url = format!("{}/v1/audio/voices", self.base_url);
        matches!(self.http.get_bytes(&url, 3).await, Ok((200..=299, _)))
    }

    /// Queries Kokoro-FastAPI `/v1/audio/voices` and falls back to standard Kokoro voices.
    pub async fn list_voices(&self) -> Vec<String> {
        let url = format!("{}/v1/audio/voices", self.base_url);
        if let Ok((200..=299, text)) = self.http.get_text(&url, 5).await {
            let parsed = parse_kokoro_voices(&text);
            if !parsed.is_empty() {
                return parsed;
            }
        }

        default_kokoro_voices()
    }

    /// Synthesizes speech via Kokoro-FastAPI OpenAI-compatible `/v1/audio/speech`.
    /// Supports single voices (e.g. `af_heart`) and blended voices (e.g. `af_heart+af_nicole`
    /// or weighted blends like `af_heart(2)+am_michael(1)`).
    pub async fn synthesize_wav(
        &self,
        text: &str,
        voice: &str,
        speed: f32,
        dest_wav: &Path,
    ) -> Result<()> {
        let clean = text.trim();
        if clean.is_empty() {
            bail!("empty TTS script");
        }
        if let Some(parent) = dest_wav.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }

        let payload = serde_json::json!({
            "model": "kokoro",
            "input": clean,
            "voice": voice,
            "response_format": "wav",
            "speed": speed.clamp(0.5, 2.0),
        });

        let url = format!("{}/v1/audio/speech", self.base_url);
        let (status, bytes) = self
            .http
            .post_json_bytes(&url, &payload.to_string(), 45)
            .await
            .context("failed calling Kokoro TTS endpoint")?;

        if status >= 400 {
            let err_text = String::from_utf8_lossy(&bytes);
            bail!("Kokoro HTTP {status}: {err_text}");
        }
        if bytes.len() < 64 {
            bail!("Kokoro returned unexpectedly small audio ({} bytes)", bytes.len());
        }

        tokio::fs::write(dest_wav, &bytes).await?;
        Ok(())
    }
}

pub fn preset_custom_blends() -> Vec<VoicePreset> {
    vec![
        VoicePreset {
            id: "af_heart+af_nicole".into(),
            label: "Velvet Late-Night (Blend)".into(),
            description: "Warm, relaxed blend of af_heart and af_nicole".into(),
        },
        VoicePreset {
            id: "am_michael+am_fenrir".into(),
            label: "Classic FM Host (Blend)".into(),
            description: "Rich, grounded radio host blend".into(),
        },
        VoicePreset {
            id: "af_bella+bf_emma".into(),
            label: "Transatlantic Indie (Blend)".into(),
            description: "Crisp blend of US and British female voices".into(),
        },
        VoicePreset {
            id: "am_adam+af_sky".into(),
            label: "Studio Mid-Tone (Blend)".into(),
            description: "Balanced neutral blend for long listening".into(),
        },
        VoicePreset {
            id: "af_heart".into(),
            label: "Heart (Single)".into(),
            description: "Expressive, upbeat default Kokoro voice".into(),
        },
        VoicePreset {
            id: "bm_george".into(),
            label: "George (Single)".into(),
            description: "Calm British narrator".into(),
        },
    ]
}

fn default_kokoro_voices() -> Vec<String> {
    vec![
        "af_heart",
        "af_bella",
        "af_nicole",
        "af_sky",
        "af_sarah",
        "am_adam",
        "am_michael",
        "am_fenrir",
        "bf_emma",
        "bf_isabella",
        "bm_george",
        "bm_lewis",
    ]
    .into_iter()
    .map(ToString::to_string)
    .collect()
}

pub fn parse_kokoro_voices(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let arr = val
        .get("voices")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(arr) = arr else {
        return Vec::new();
    };

    arr.iter()
        .filter_map(|item| {
            item.as_str().map(ToString::to_string).or_else(|| {
                item.get("id")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kokoro_voices_handles_objects_and_strings() {
        let obj_json = r#"{"voices":[{"id":"af_alloy","name":"af_alloy"},{"id":"af_heart"}]}"#;
        assert_eq!(parse_kokoro_voices(obj_json), vec!["af_alloy", "af_heart"]);

        let str_json = r#"{"voices":["af_heart","bm_george"]}"#;
        assert_eq!(parse_kokoro_voices(str_json), vec!["af_heart", "bm_george"]);
    }
}
