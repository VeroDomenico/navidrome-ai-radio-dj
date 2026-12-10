use std::collections::HashMap;
use std::sync::Arc;

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::config::{Config, LlmProvider, VoiceoverMode};
use crate::http_client::HttpClient;
use crate::navidrome::Track;
use crate::store::{BlockTheme, LibraryStore};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedTrack {
    pub track: Track,
    pub voiceover_script: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedBlock {
    pub id: String,
    pub theme: BlockTheme,
    pub title: String,
    pub rationale: String,
    pub items: Vec<PlannedTrack>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LlmBlockResponse {
    block_title: Option<String>,
    rationale: Option<String>,
    intro_script: Option<String>,
    track_ids: Option<Vec<String>>,
    track_callouts: Option<HashMap<String, String>>,
}

pub struct DjBrain {
    provider: LlmProvider,
    llm_url: String,
    llm_model: String,
    llm_api_key: Option<String>,
    block_size: usize,
    http: HttpClient,
    store: Arc<LibraryStore>,
}

impl DjBrain {
    pub fn from_config(cfg: &Config, http: HttpClient, store: Arc<LibraryStore>) -> Self {
        Self {
            provider: cfg.llm_provider,
            llm_url: cfg.llm_url.clone(),
            llm_model: cfg.llm_model.clone(),
            llm_api_key: cfg.llm_api_key.clone(),
            block_size: cfg.dj_block_size,
            http,
            store,
        }
    }

    pub async fn llm_healthy(&self) -> bool {
        let url = match self.provider {
            LlmProvider::Openai => format!("{}/v1/models", self.llm_url),
            LlmProvider::Ollama => format!("{}/api/tags", self.llm_url),
        };
        matches!(
            self.http
                .get_bytes_with_auth(&url, self.llm_api_key.as_deref(), 5)
                .await,
            Ok((200..=299, _))
        )
    }

    pub async fn plan_next_block(
        &self,
        vibe_prompt: Option<&str>,
        voiceover_mode: VoiceoverMode,
        previous_theme: Option<BlockTheme>,
    ) -> PlannedBlock {
        let (theme, target_genre) = self.pick_theme(vibe_prompt, previous_theme).await;
        let candidates = self
            .store
            .select_candidates(theme, vibe_prompt, target_genre.as_deref(), 24)
            .await;

        if candidates.is_empty() {
            return PlannedBlock {
                id: uuid::Uuid::new_v4().to_string(),
                theme,
                title: "Waiting for Library".to_string(),
                rationale: "No tracks indexed from Navidrome yet.".to_string(),
                items: Vec::new(),
            };
        }

        let desired_count = self.block_size.min(candidates.len());
        let want_scripts = voiceover_mode != VoiceoverMode::Off;

        match self
            .ask_llm(
                theme,
                vibe_prompt,
                target_genre.as_deref(),
                &candidates,
                desired_count,
                voiceover_mode,
            )
            .await
        {
            Ok(llm) => self.materialize_block(theme, llm, &candidates, desired_count, voiceover_mode),
            Err(err) => {
                warn!("LLM DJ planning failed, using deterministic fallback: {err}");
                self.fallback_block(
                    theme,
                    vibe_prompt,
                    target_genre.as_deref(),
                    &candidates,
                    desired_count,
                    want_scripts,
                )
            }
        }
    }

    async fn pick_theme(
        &self,
        vibe_prompt: Option<&str>,
        previous: Option<BlockTheme>,
    ) -> (BlockTheme, Option<String>) {
        if vibe_prompt.is_some_and(|p| !p.trim().is_empty()) {
            return (BlockTheme::Prompted, None);
        }

        let mut pool = vec![
            BlockTheme::HeavyRotation,
            BlockTheme::ForgottenGems,
            BlockTheme::GenreDive,
            BlockTheme::FreshMix,
        ];
        if let Some(prev) = previous {
            pool.retain(|&t| t != prev);
        }
        let theme = *pool
            .choose(&mut rand::thread_rng())
            .unwrap_or(&BlockTheme::HeavyRotation);

        let genre = if theme == BlockTheme::GenreDive {
            let genres = self.store.top_genres(8).await;
            genres.choose(&mut rand::thread_rng()).cloned()
        } else {
            None
        };

        (theme, genre)
    }

    async fn ask_llm(
        &self,
        theme: BlockTheme,
        vibe_prompt: Option<&str>,
        target_genre: Option<&str>,
        candidates: &[Track],
        desired_count: usize,
        voiceover_mode: VoiceoverMode,
    ) -> anyhow::Result<LlmBlockResponse> {
        let candidate_lines: Vec<String> = candidates
            .iter()
            .map(|t| {
                let bpm_s = t.bpm.map(|b| format!("{b}bpm")).unwrap_or_else(|| "?".into());
                let star_s = if t.starred { " starred" } else { "" };
                let genre_s = if t.genres.is_empty() {
                    "Unknown".into()
                } else {
                    t.genres.join("/")
                };
                format!(
                    "- id={} | \"{}\" by {} | genre={} | plays={} | {}{}",
                    t.id, t.title, t.artist, genre_s, t.play_count, bpm_s, star_s
                )
            })
            .collect();

        let voice_instruction = match voiceover_mode {
            VoiceoverMode::Off => "Set intro_script to null and track_callouts to {}.",
            VoiceoverMode::Blocks => {
                "Write a warm, concise 2-sentence spoken radio DJ intro_script (under 45 words, natural speech, no emojis or hashtags) introducing this mini-set and referencing the actual artists or listener history. Set track_callouts to {}."
            }
            VoiceoverMode::Chatty => {
                "Write a warm 2-sentence intro_script (under 45 words, natural speech, no emojis) AND optionally 1-2 short 1-sentence track_callouts keyed by track id for tracks later in the block."
            }
        };

        let prompt_line = vibe_prompt
            .map(|p| format!("User requested vibe: \"{p}\""))
            .unwrap_or_else(|| {
                format!(
                    "Block theme: {}{}",
                    theme.label(),
                    target_genre
                        .map(|g| format!(" ({g})"))
                        .unwrap_or_default()
                )
            });

        let user_prompt = format!(
            "You are a charismatic music radio AI DJ curating a {desired_count}-track mini-set from the listener's Navidrome library.\n\
            {prompt_line}\n\n\
            Choose {desired_count} distinct track IDs ONLY from the candidate list below, sequenced for smooth energy/tempo flow.\n\
            {voice_instruction}\n\n\
            Respond strictly as a JSON object with keys:\n\
            {{\"block_title\": string, \"rationale\": string, \"intro_script\": string|null, \"track_ids\": [string], \"track_callouts\": {{}}}}\n\n\
            Candidates:\n{}",
            candidate_lines.join("\n")
        );

        let system_prompt = "You curate cohesive music blocks and output strictly valid JSON.";

        let started = std::time::Instant::now();
        let content = match self.provider {
            LlmProvider::Openai => self.call_openai_chat(system_prompt, &user_prompt).await?,
            LlmProvider::Ollama => self.call_ollama_chat(system_prompt, &user_prompt).await?,
        };
        info!(
            model = %self.llm_model,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "LLM block planned"
        );

        parse_llm_json(&content)
    }

    async fn resolve_openai_model(&self) -> anyhow::Result<String> {
        let configured = self.llm_model.trim();
        if !configured.is_empty() && configured != "auto" && configured != "default" {
            return Ok(configured.to_string());
        }
        let url = format!("{}/v1/models", self.llm_url);
        let (status, body) = self
            .http
            .get_text_with_auth(&url, self.llm_api_key.as_deref(), 10)
            .await?;
        if status >= 400 {
            anyhow::bail!("OpenAI /v1/models HTTP {status}: {body}");
        }
        let parsed: Value = serde_json::from_str(&body)?;
        let models = parsed
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("No models returned by {url}; set LLM_MODEL explicitly"))?;

        // Prefer a model that is already loaded (e.g. llama-swap status.value == "loaded")
        // so we don't trigger an unnecessary model swap on startup.
        let loaded_id = models.iter().find_map(|m| {
            let status = m.get("status").and_then(|s| s.get("value")).and_then(Value::as_str);
            if status == Some("loaded") {
                m.get("id").and_then(Value::as_str)
            } else {
                None
            }
        });

        let selected = loaded_id
            .or_else(|| models.first().and_then(|m| m.get("id")).and_then(Value::as_str))
            .ok_or_else(|| anyhow::anyhow!("No models returned by {url}; set LLM_MODEL explicitly"))?;
        Ok(selected.to_string())
    }

    async fn call_openai_chat(&self, system_prompt: &str, user_prompt: &str) -> anyhow::Result<String> {
        let model = self.resolve_openai_model().await?;
        let url = format!("{}/v1/chat/completions", self.llm_url);

        let payload_with_format = serde_json::json!({
            "model": model,
            "temperature": 0.7,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });

        let (status, body) = self
            .http
            .post_json_text_with_auth(
                &url,
                &payload_with_format.to_string(),
                self.llm_api_key.as_deref(),
                90,
            )
            .await?;

        // Some llama.cpp / llama-swap configs reject `response_format`; retry cleanly without it.
        let body = if status == 400 || status == 422 {
            let fallback_payload = serde_json::json!({
                "model": model,
                "temperature": 0.7,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    { "role": "user", "content": user_prompt }
                ]
            });
            let (retry_status, retry_body) = self
                .http
                .post_json_text_with_auth(
                    &url,
                    &fallback_payload.to_string(),
                    self.llm_api_key.as_deref(),
                    90,
                )
                .await?;
            if retry_status >= 400 {
                anyhow::bail!("OpenAI chat HTTP {retry_status}: {retry_body}");
            }
            retry_body
        } else if status >= 400 {
            anyhow::bail!("OpenAI chat HTTP {status}: {body}");
        } else {
            body
        };

        let resp: Value = serde_json::from_str(&body)?;
        let content = resp
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("OpenAI response missing choices[0].message.content"))?;

        Ok(content.to_string())
    }

    async fn call_ollama_chat(&self, system_prompt: &str, user_prompt: &str) -> anyhow::Result<String> {
        let payload = serde_json::json!({
            "model": self.llm_model,
            "stream": false,
            "format": "json",
            "options": {
                "temperature": 0.7
            },
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": user_prompt }
            ]
        });

        let url = format!("{}/api/chat", self.llm_url);
        let (status, body) = self
            .http
            .post_json_text(&url, &payload.to_string(), 90)
            .await?;
        if status >= 400 {
            anyhow::bail!("Ollama HTTP {status}: {body}");
        }

        let resp: Value = serde_json::from_str(&body)?;
        let content = resp
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("Ollama response missing message.content"))?;

        Ok(content.to_string())
    }

    fn materialize_block(
        &self,
        theme: BlockTheme,
        llm: LlmBlockResponse,
        candidates: &[Track],
        desired_count: usize,
        voiceover_mode: VoiceoverMode,
    ) -> PlannedBlock {
        let by_id: HashMap<&str, &Track> = candidates.iter().map(|t| (t.id.as_str(), t)).collect();
        let mut chosen: Vec<Track> = Vec::with_capacity(desired_count);
        let mut seen = std::collections::HashSet::new();

        if let Some(ids) = llm.track_ids {
            for id in ids {
                if let Some(&track) = by_id.get(id.as_str()) {
                    if seen.insert(track.id.clone()) {
                        chosen.push(track.clone());
                        if chosen.len() >= desired_count {
                            break;
                        }
                    }
                }
            }
        }
        for track in candidates {
            if chosen.len() >= desired_count {
                break;
            }
            if seen.insert(track.id.clone()) {
                chosen.push(track.clone());
            }
        }

        let callouts = llm.track_callouts.unwrap_or_default();
        let items: Vec<PlannedTrack> = chosen
            .into_iter()
            .enumerate()
            .map(|(idx, track)| {
                let script = match voiceover_mode {
                    VoiceoverMode::Off => None,
                    VoiceoverMode::Blocks => {
                        if idx == 0 {
                            llm.intro_script
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        } else {
                            None
                        }
                    }
                    VoiceoverMode::Chatty => {
                        if idx == 0 {
                            llm.intro_script
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        } else {
                            callouts
                                .get(&track.id)
                                .map(String::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string)
                        }
                    }
                };
                PlannedTrack {
                    track,
                    voiceover_script: script,
                }
            })
            .collect();

        let title = llm
            .block_title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| theme.label().to_string());
        let rationale = llm
            .rationale
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Curated {} set from your Navidrome library.", theme.label()));

        info!(block = %title, tracks = items.len(), "Planned AI DJ block via LLM");
        PlannedBlock {
            id: uuid::Uuid::new_v4().to_string(),
            theme,
            title,
            rationale,
            items,
        }
    }

    fn fallback_block(
        &self,
        theme: BlockTheme,
        vibe_prompt: Option<&str>,
        target_genre: Option<&str>,
        candidates: &[Track],
        desired_count: usize,
        want_scripts: bool,
    ) -> PlannedBlock {
        let chosen: Vec<Track> = candidates.iter().take(desired_count).cloned().collect();
        let title = vibe_prompt
            .map(|p| format!("Vibe: {p}"))
            .or_else(|| target_genre.map(|g| format!("{g} Deep Dive")))
            .unwrap_or_else(|| theme.label().to_string());

        let first_artist = chosen
            .first()
            .map(|t| t.artist.as_str())
            .unwrap_or("your library");
        let first_title = chosen
            .first()
            .map(|t| t.title.as_str())
            .unwrap_or("this next track");

        let intro = if want_scripts {
            Some(format!(
                "Switching things up with a {} block from your library. Kicking off right now with {} by {}.",
                title, first_title, first_artist
            ))
        } else {
            None
        };

        let items = chosen
            .into_iter()
            .enumerate()
            .map(|(i, track)| PlannedTrack {
                track,
                voiceover_script: if i == 0 { intro.clone() } else { None },
            })
            .collect();

        PlannedBlock {
            id: uuid::Uuid::new_v4().to_string(),
            theme,
            title,
            rationale: "Curated locally from your Navidrome tags and listening history.".to_string(),
            items,
        }
    }
}

/// Strips optional `<think>...</think>` tags (for reasoning models like Qwen3) and code fences.
pub(crate) fn parse_llm_json(raw: &str) -> anyhow::Result<LlmBlockResponse> {
    let without_think = if let Some(end_idx) = raw.find("</think>") {
        &raw[end_idx + "</think>".len()..]
    } else {
        raw
    };
    let trimmed = without_think.trim();
    let json_slice = if let Some(start) = trimmed.find('{') {
        if let Some(end) = trimmed.rfind('}') {
            &trimmed[start..=end]
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    Ok(serde_json::from_str(json_slice)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_llm_json_handles_think_blocks_and_fences() {
        let raw = r#"<think>reasoning here</think>
```json
{
  "block_title": "Midnight Drive",
  "rationale": "Moody synth tracks from your favorites.",
  "intro_script": "Settling into a late night groove with Massive Attack.",
  "track_ids": ["1", "2"],
  "track_callouts": {}
}
```"#;
        let parsed = parse_llm_json(raw).unwrap();
        assert_eq!(parsed.block_title.as_deref(), Some("Midnight Drive"));
        assert_eq!(parsed.track_ids.unwrap(), vec!["1", "2"]);
    }
}
