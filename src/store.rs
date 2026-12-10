use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::config::RuntimeSettings;
use crate::navidrome::Track;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockTheme {
    HeavyRotation,
    ForgottenGems,
    GenreDive,
    FreshMix,
    Prompted,
}

impl BlockTheme {
    pub fn label(self) -> &'static str {
        match self {
            Self::HeavyRotation => "Heavy Rotation",
            Self::ForgottenGems => "Forgotten Favorites",
            Self::GenreDive => "Genre Deep Dive",
            Self::FreshMix => "Fresh Discovery Mix",
            Self::Prompted => "Custom Vibe",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistoryState {
    pub recent_track_ids: Vec<String>,
    pub recent_artists: Vec<String>,
    pub disliked_track_ids: HashSet<String>,
    pub artist_penalties: HashMap<String, i32>,
    pub last_synced_epoch: Option<u64>,
}

pub struct LibraryStore {
    data_dir: PathBuf,
    tracks: RwLock<Vec<Track>>,
    history: RwLock<HistoryState>,
    settings: RwLock<RuntimeSettings>,
}

impl LibraryStore {
    pub fn load(data_dir: PathBuf, default_settings: RuntimeSettings) -> Result<Self> {
        std::fs::create_dir_all(&data_dir)?;

        let tracks: Vec<Track> = read_json_or_default(&data_dir.join("library.json"));
        let history: HistoryState = read_json_or_default(&data_dir.join("history.json"));
        let settings: RuntimeSettings =
            read_json_opt(&data_dir.join("settings.json")).unwrap_or(default_settings);

        Ok(Self {
            data_dir,
            tracks: RwLock::new(tracks),
            history: RwLock::new(history),
            settings: RwLock::new(settings),
        })
    }

    pub async fn replace_library(&self, tracks: Vec<Track>) -> Result<usize> {
        let count = tracks.len();
        atomic_write_json(&self.data_dir.join("library.json"), &tracks)?;
        *self.tracks.write().await = tracks;

        let mut history = self.history.write().await;
        history.last_synced_epoch = Some(now_epoch_secs());
        atomic_write_json(&self.data_dir.join("history.json"), &*history)?;
        Ok(count)
    }

    pub async fn track_count(&self) -> usize {
        self.tracks.read().await.len()
    }

    pub async fn last_synced_epoch(&self) -> Option<u64> {
        self.history.read().await.last_synced_epoch
    }

    pub async fn settings(&self) -> RuntimeSettings {
        self.settings.read().await.clone()
    }

    pub async fn update_settings<F>(&self, f: F) -> Result<RuntimeSettings>
    where
        F: FnOnce(&mut RuntimeSettings),
    {
        let mut guard = self.settings.write().await;
        f(&mut guard);
        let updated = guard.clone();
        atomic_write_json(&self.data_dir.join("settings.json"), &updated)?;
        Ok(updated)
    }

    pub async fn set_track_starred(&self, track_id: &str, starred: bool) -> Result<()> {
        let mut tracks = self.tracks.write().await;
        if let Some(track) = tracks.iter_mut().find(|t| t.id == track_id) {
            track.starred = starred;
            atomic_write_json(&self.data_dir.join("library.json"), &*tracks)?;
        }
        Ok(())
    }

    pub async fn record_played(&self, track: &Track) -> Result<()> {
        let mut history = self.history.write().await;
        history.recent_track_ids.retain(|id| id != &track.id);
        history.recent_track_ids.push(track.id.clone());
        if history.recent_track_ids.len() > 80 {
            let drain = history.recent_track_ids.len() - 80;
            history.recent_track_ids.drain(..drain);
        }

        history.recent_artists.retain(|a| a != &track.artist);
        history.recent_artists.push(track.artist.clone());
        if history.recent_artists.len() > 20 {
            let drain = history.recent_artists.len() - 20;
            history.recent_artists.drain(..drain);
        }

        atomic_write_json(&self.data_dir.join("history.json"), &*history)?;
        Ok(())
    }

    pub async fn record_dislike(&self, track: &Track) -> Result<()> {
        let mut history = self.history.write().await;
        history.disliked_track_ids.insert(track.id.clone());
        let entry = history
            .artist_penalties
            .entry(track.artist.clone())
            .or_insert(0);
        *entry = (*entry + 1).min(5);
        atomic_write_json(&self.data_dir.join("history.json"), &*history)?;
        Ok(())
    }

    pub async fn top_genres(&self, limit: usize) -> Vec<String> {
        let tracks = self.tracks.read().await;
        let mut counts: HashMap<String, usize> = HashMap::new();
        for track in tracks.iter() {
            for genre in &track.genres {
                let g = genre.trim();
                if !g.is_empty() {
                    *counts.entry(g.to_string()).or_insert(0) += 1;
                }
            }
        }
        let mut items: Vec<(String, usize)> = counts.into_iter().collect();
        items.sort_by(|a, b| b.1.cmp(&a.1));
        items.into_iter().take(limit).map(|(g, _)| g).collect()
    }

    /// Selects a scored candidate pool of tracks tailored to the block theme / vibe prompt.
    pub async fn select_candidates(
        &self,
        theme: BlockTheme,
        vibe_prompt: Option<&str>,
        target_genre: Option<&str>,
        limit: usize,
    ) -> Vec<Track> {
        let tracks = self.tracks.read().await;
        let history = self.history.read().await;
        if tracks.is_empty() {
            return Vec::new();
        }

        let recent_tracks: HashSet<&str> = history
            .recent_track_ids
            .iter()
            .map(String::as_str)
            .collect();
        let recent_artists: HashSet<&str> = history
            .recent_artists
            .iter()
            .rev()
            .take(6)
            .map(String::as_str)
            .collect();

        let prompt_terms: Vec<String> = vibe_prompt
            .unwrap_or("")
            .split(|c: char| !c.is_alphanumeric())
            .map(|w| w.trim().to_ascii_lowercase())
            .filter(|w| w.len() >= 3)
            .collect();

        let mut scored: Vec<(i32, Track)> = tracks
            .iter()
            .filter(|t| !history.disliked_track_ids.contains(&t.id))
            .filter(|t| t.duration >= 30 || t.duration == 0)
            .map(|t| {
                let mut score: i32 = 0;

                if recent_tracks.contains(t.id.as_str()) {
                    score -= 120;
                }
                if recent_artists.contains(t.artist.as_str()) {
                    score -= 40;
                }
                if let Some(&penalty) = history.artist_penalties.get(&t.artist) {
                    score -= penalty * 20;
                }

                match theme {
                    BlockTheme::HeavyRotation => {
                        score += (t.play_count.min(40) as i32) * 3;
                        if t.starred {
                            score += 45;
                        }
                    }
                    BlockTheme::ForgottenGems => {
                        if t.starred {
                            score += 60;
                        }
                        if t.play_count > 0 && t.play_count < 15 {
                            score += 25;
                        }
                        if t.last_played.is_none() {
                            score += 20;
                        }
                    }
                    BlockTheme::GenreDive => {
                        if let Some(tg) = target_genre {
                            let tg_low = tg.to_ascii_lowercase();
                            if t.genres
                                .iter()
                                .any(|g| g.to_ascii_lowercase().contains(&tg_low))
                            {
                                score += 90;
                            }
                        }
                        if t.starred {
                            score += 20;
                        }
                    }
                    BlockTheme::FreshMix => {
                        if t.play_count == 0 {
                            score += 45;
                        } else if t.play_count <= 3 {
                            score += 25;
                        }
                    }
                    BlockTheme::Prompted => {}
                }

                if !prompt_terms.is_empty() {
                    let haystack = format!(
                        "{} {} {} {} {}",
                        t.title,
                        t.artist,
                        t.album,
                        t.genres.join(" "),
                        t.year.map(|y| y.to_string()).unwrap_or_default()
                    )
                    .to_ascii_lowercase();
                    let matches = prompt_terms
                        .iter()
                        .filter(|term| haystack.contains(term.as_str()))
                        .count() as i32;
                    score += matches * 55;

                    if prompt_terms.iter().any(|w| w == "upbeat" || w == "fast" || w == "dance") {
                        if let Some(bpm) = t.bpm {
                            if bpm >= 115 {
                                score += 35;
                            }
                        }
                    } else if prompt_terms.iter().any(|w| w == "chill" || w == "slow" || w == "ambient" || w == "late") {
                        if let Some(bpm) = t.bpm {
                            if bpm <= 100 {
                                score += 35;
                            }
                        }
                    }
                }

                (score, t.clone())
            })
            .collect();

        // Shuffle before sorting by score so ties produce fresh variety each block.
        scored.shuffle(&mut rand::thread_rng());
        scored.sort_by(|a, b| b.0.cmp(&a.0));

        // Keep artist diversity in the candidate pool (at most 2 songs per artist).
        let mut per_artist: HashMap<String, usize> = HashMap::new();
        let mut out = Vec::with_capacity(limit);
        for (_, track) in scored {
            let count = per_artist.entry(track.artist.clone()).or_insert(0);
            if *count >= 2 && out.len() + 4 < limit {
                continue;
            }
            *count += 1;
            out.push(track);
            if out.len() >= limit {
                break;
            }
        }
        out
    }
}

fn read_json_opt<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn read_json_or_default<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    read_json_opt(path).unwrap_or_default()
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let json = serde_json::to_string_pretty(value)?;
    std::fs::write(&tmp, json)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VoiceoverMode;

    fn sample_track(id: &str, artist: &str, genre: &str, starred: bool, plays: u64) -> Track {
        Track {
            id: id.into(),
            title: format!("Track {id}"),
            artist: artist.into(),
            album: "Album".into(),
            genre: Some(genre.into()),
            genres: vec![genre.into()],
            year: Some(2019),
            duration: 210,
            bpm: Some(120),
            starred,
            play_count: plays,
            user_rating: None,
            cover_art: None,
            last_played: None,
            replay_gain_track_db: None,
        }
    }

    #[tokio::test]
    async fn prompt_and_dislike_affect_candidate_selection() {
        let dir = tempfile::tempdir().unwrap();
        let store = LibraryStore::load(
            dir.path().to_path_buf(),
            RuntimeSettings {
                voiceover_mode: VoiceoverMode::Blocks,
                kokoro_voice: "af_heart".into(),
                kokoro_speed: 1.0,
                crossfade_seconds: 4.0,
            },
        )
        .unwrap();

        let t1 = sample_track("1", "Bonobo", "Electronic", true, 12);
        let t2 = sample_track("2", "Metallica", "Metal", false, 5);
        let t3 = sample_track("3", "Tycho", "Ambient Electronic", true, 3);
        store.replace_library(vec![t1.clone(), t2.clone(), t3.clone()]).await.unwrap();
        store.record_dislike(&t2).await.unwrap();

        let picks = store
            .select_candidates(BlockTheme::Prompted, Some("electronic"), None, 5)
            .await;
        assert_eq!(picks.len(), 2);
        assert!(picks.iter().all(|t| t.id != "2"));
    }
}
