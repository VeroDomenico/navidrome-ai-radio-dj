use std::collections::VecDeque;
use std::f32::consts::FRAC_PI_2;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Mutex, RwLock, broadcast, mpsc};
use tracing::{error, info, warn};

use crate::config::{Config, VoiceoverMode};
use crate::dj_brain::{DjBrain, PlannedBlock, PlannedTrack};
use crate::navidrome::{NavidromeClient, Track};
use crate::store::{BlockTheme, LibraryStore};
use crate::tts::KokoroClient;

const SAMPLE_RATE: usize = 44_100;
const CHANNELS: usize = 2;
const BYTES_PER_SAMPLE: usize = 2;
const FRAME_BYTES: usize = CHANNELS * BYTES_PER_SAMPLE;
const BYTES_PER_SECOND: usize = SAMPLE_RATE * FRAME_BYTES;
// 50ms tick aligns cleanly on stereo sample boundaries (2205 frames * 4 bytes = 8820 bytes)
const TICK_MS: u64 = 50;
const TICK_BYTES: usize = (BYTES_PER_SECOND / 1000) * (TICK_MS as usize);

#[derive(Debug, Clone)]
pub enum MixerCommand {
    Skip,
    Pivot { prompt: Option<String> },
    RefreshQueue,
}

#[derive(Debug, Clone, Serialize)]
pub struct NowPlayingState {
    pub track: Option<Track>,
    pub block_id: Option<String>,
    pub block_title: Option<String>,
    pub block_theme: Option<BlockTheme>,
    pub block_rationale: Option<String>,
    pub voiceover_script: Option<String>,
    pub voiceover_active: bool,
    pub started_at_epoch: Option<u64>,
    pub active_prompt: Option<String>,
    pub upcoming: Vec<Track>,
}

impl Default for NowPlayingState {
    fn default() -> Self {
        Self {
            track: None,
            block_id: None,
            block_title: None,
            block_theme: None,
            block_rationale: None,
            voiceover_script: None,
            voiceover_active: false,
            started_at_epoch: None,
            active_prompt: None,
            upcoming: Vec::new(),
        }
    }
}

struct PreparedTrack {
    item: PlannedTrack,
    block_id: String,
    block_title: String,
    block_theme: BlockTheme,
    block_rationale: String,
    voiceover_active: bool,
    pcm: Vec<u8>,
}

pub struct StreamEngine {
    cfg: Config,
    navidrome: Arc<NavidromeClient>,
    store: Arc<LibraryStore>,
    brain: Arc<DjBrain>,
    tts: Arc<KokoroClient>,
    tx_audio: broadcast::Sender<Bytes>,
    now_playing: Arc<RwLock<NowPlayingState>>,
    cmd_tx: mpsc::Sender<MixerCommand>,
    cmd_rx: Mutex<Option<mpsc::Receiver<MixerCommand>>>,
}

impl StreamEngine {
    pub fn new(
        cfg: Config,
        navidrome: Arc<NavidromeClient>,
        store: Arc<LibraryStore>,
        brain: Arc<DjBrain>,
        tts: Arc<KokoroClient>,
    ) -> Arc<Self> {
        let (tx_audio, _) = broadcast::channel(256);
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        Arc::new(Self {
            cfg,
            navidrome,
            store,
            brain,
            tts,
            tx_audio,
            now_playing: Arc::new(RwLock::new(NowPlayingState::default())),
            cmd_tx,
            cmd_rx: Mutex::new(Some(cmd_rx)),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Bytes> {
        self.tx_audio.subscribe()
    }

    pub fn command_sender(&self) -> mpsc::Sender<MixerCommand> {
        self.cmd_tx.clone()
    }

    pub async fn status(&self) -> NowPlayingState {
        self.now_playing.read().await.clone()
    }

    pub async fn run(self: Arc<Self>) {
        let mut cmd_rx = self
            .cmd_rx
            .lock()
            .await
            .take()
            .expect("StreamEngine::run called more than once");

        let cache_dir = self.cfg.data_dir.join("cache");
        let _ = std::fs::create_dir_all(&cache_dir);

        // Spawn continuous MP3 encoder task; if it ever dies, restart it.
        let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<u8>>(64);
        let tx_audio = self.tx_audio.clone();
        let ffmpeg_bin = self.cfg.ffmpeg_bin.clone();
        tokio::spawn(async move {
            loop {
                if let Err(err) = run_mp3_encoder(&ffmpeg_bin, &mut pcm_rx, &tx_audio).await {
                    error!("MP3 encoder loop exited: {err}; restarting in 1s");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                } else {
                    break;
                }
            }
        });

        let mut queue: VecDeque<(PlannedBlock, PlannedTrack)> = VecDeque::new();
        let mut active_prompt: Option<String> = None;
        let mut last_theme: Option<BlockTheme> = None;
        let mut current: Option<PreparedTrack> = None;

        loop {
            // Wait until library has tracks synced from Navidrome.
            if self.store.track_count().await == 0 {
                let _ = pcm_tx.send(vec![0u8; TICK_BYTES]).await;
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(TICK_MS)) => {}
                    Some(cmd) = cmd_rx.recv() => {
                        if let MixerCommand::Pivot { prompt } = cmd {
                            active_prompt = prompt;
                        }
                    }
                }
                continue;
            }

            // Ensure current track is prepared.
            if current.is_none() {
                if queue.is_empty() {
                    self.refill_queue(&mut queue, active_prompt.as_deref(), &mut last_theme)
                        .await;
                }
                if let Some((block, item)) = queue.pop_front() {
                    match self.prepare_track(&cache_dir, &block, item).await {
                        Ok(prep) => current = Some(prep),
                        Err(err) => {
                            warn!("Failed preparing track, skipping: {err}");
                            continue;
                        }
                    }
                } else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            }

            let playing = current.take().unwrap();

            // Update Now Playing state + notify Navidrome (Now Playing).
            {
                let mut np = self.now_playing.write().await;
                np.track = Some(playing.item.track.clone());
                np.block_id = Some(playing.block_id.clone());
                np.block_title = Some(playing.block_title.clone());
                np.block_theme = Some(playing.block_theme);
                np.block_rationale = Some(playing.block_rationale.clone());
                np.voiceover_script = playing.item.voiceover_script.clone();
                np.voiceover_active = playing.voiceover_active;
                np.started_at_epoch = Some(now_epoch_secs());
                np.active_prompt = active_prompt.clone();
                np.upcoming = queue.iter().map(|(_, t)| t.track.clone()).collect();
            }

            let track_id = playing.item.track.id.clone();
            let nav_now = self.navidrome.clone();
            tokio::spawn(async move {
                if let Err(err) = nav_now.scrobble(&track_id, false, None).await {
                    warn!("Navidrome now-playing scrobble failed: {err}");
                }
            });
            let _ = self.store.record_played(&playing.item.track).await;

            // Pop the next queued track up front so `next_future` doesn't borrow `queue`.
            // If the queue is empty, the next block is planned here too, so the LLM call
            // runs while this track plays instead of stalling the stream.
            let next_pair = queue.pop_front();
            let plan_prompt = active_prompt.clone();
            let plan_theme = last_theme;
            let engine: &Self = &self;
            let cache_dir_ref: &Path = &cache_dir;
            let next_future = async move {
                let mut planned: Option<(VecDeque<(PlannedBlock, PlannedTrack)>, BlockTheme)> = None;
                let next_pair = match next_pair {
                    Some(pair) => Some(pair),
                    None => {
                        let mut fresh = VecDeque::new();
                        let mut theme = plan_theme;
                        engine.refill_queue(&mut fresh, plan_prompt.as_deref(), &mut theme).await;
                        let first = fresh.pop_front();
                        if let Some(t) = theme {
                            planned = Some((fresh, t));
                        }
                        first
                    }
                };
                let prepared = if let Some((next_block, next_item)) = next_pair {
                    match engine.prepare_track(cache_dir_ref, &next_block, next_item).await {
                        Ok(prep) => Some(prep),
                        Err(err) => {
                            warn!("Failed preparing upcoming track: {err}");
                            None
                        }
                    }
                } else {
                    None
                };
                (prepared, planned)
            };
            tokio::pin!(next_future);
            let mut next_prepared: Option<PreparedTrack> = None;
            let mut next_done = false;
            let mut queue_replaced = false;

            let settings = self.store.settings().await;
            let crossfade_bytes = align_frame_bytes(
                ((settings.crossfade_seconds * BYTES_PER_SECOND as f32) as usize)
                    .min(playing.pcm.len() / 3),
            );
            let main_end = playing.pcm.len().saturating_sub(crossfade_bytes);
            let mut offset = 0usize;
            let mut skipped = false;
            let mut start_instant = tokio::time::Instant::now();
            let mut ticks_sent: u64 = 0;

            while offset < main_end {
                if !next_done {
                    tokio::select! {
                        biased;
                        Some(cmd) = cmd_rx.recv() => {
                            match cmd {
                                MixerCommand::Skip => {
                                    skipped = true;
                                    break;
                                }
                                MixerCommand::Pivot { prompt } => {
                                    active_prompt = prompt;
                                    queue.clear();
                                    next_prepared = None;
                                    next_done = true;
                                    skipped = true;
                                    break;
                                }
                                MixerCommand::RefreshQueue => {
                                    queue_replaced = true;
                                    queue.clear();
                                    self.refill_queue(&mut queue, active_prompt.as_deref(), &mut last_theme).await;
                                    let mut np = self.now_playing.write().await;
                                    np.upcoming = queue.iter().map(|(_, t)| t.track.clone()).collect();
                                }
                            }
                        }
                        (prep, planned) = &mut next_future => {
                            next_prepared = prep;
                            next_done = true;
                            if let Some((rest, theme)) = planned {
                                last_theme = Some(theme);
                                if !queue_replaced {
                                    queue.extend(rest);
                                }
                                let mut np = self.now_playing.write().await;
                                np.upcoming = queue.iter().map(|(_, t)| t.track.clone()).collect();
                            }
                        }
                        _ = sleep_until_next_tick(&mut start_instant, &mut ticks_sent) => {}
                    }
                } else {
                    tokio::select! {
                        biased;
                        Some(cmd) = cmd_rx.recv() => {
                            match cmd {
                                MixerCommand::Skip => {
                                    skipped = true;
                                    break;
                                }
                                MixerCommand::Pivot { prompt } => {
                                    active_prompt = prompt;
                                    queue.clear();
                                    next_prepared = None;
                                    skipped = true;
                                    break;
                                }
                                MixerCommand::RefreshQueue => {
                                    queue_replaced = true;
                                    queue.clear();
                                    self.refill_queue(&mut queue, active_prompt.as_deref(), &mut last_theme).await;
                                    let mut np = self.now_playing.write().await;
                                    np.upcoming = queue.iter().map(|(_, t)| t.track.clone()).collect();
                                }
                            }
                        }
                        _ = sleep_until_next_tick(&mut start_instant, &mut ticks_sent) => {}
                    }
                }

                let end = (offset + TICK_BYTES).min(main_end);
                if end > offset {
                    let _ = pcm_tx.send(playing.pcm[offset..end].to_vec()).await;
                    offset = end;
                }
            }

            if skipped {
                // Quick 350ms fade-out on skip/pivot so transitions never click.
                let fade_len = align_frame_bytes(((BYTES_PER_SECOND * 35) / 100).min(playing.pcm.len() - offset));
                if fade_len > 0 {
                    let faded = fade_out_pcm(&playing.pcm[offset..offset + fade_len]);
                    for chunk in faded.chunks(TICK_BYTES) {
                        let _ = pcm_tx.send(chunk.to_vec()).await;
                        tokio::time::sleep(Duration::from_millis(TICK_MS)).await;
                    }
                }
                if !next_done && next_prepared.is_none() {
                    // Nothing prepped yet (e.g., pivot); loop immediately to plan new block.
                    current = None;
                } else {
                    current = next_prepared;
                }
                continue;
            }

            // Finish waiting for next_prepared if still preparing before crossfade.
            if !next_done {
                let (prep, planned) = next_future.await;
                next_prepared = prep;
                if let Some((rest, theme)) = planned {
                    last_theme = Some(theme);
                    if !queue_replaced {
                        queue.extend(rest);
                    }
                }
            }

            // Scrobble completed play to Navidrome.
            let played_ms = now_epoch_ms();
            let scrobble_id = playing.item.track.id.clone();
            let nav_scrobble = self.navidrome.clone();
            tokio::spawn(async move {
                if let Err(err) = nav_scrobble.scrobble(&scrobble_id, true, Some(played_ms)).await {
                    warn!("Navidrome completion scrobble failed: {err}");
                }
            });

            // Crossfade tail of current track with head of next track.
            let tail = &playing.pcm[main_end..];
            if !tail.is_empty() {
                let next_starts_with_dj = next_prepared
                    .as_ref()
                    .is_some_and(|n| n.voiceover_active);
                if next_starts_with_dj {
                    // Let the song finish cleanly so the DJ isn't buried in a crossfade.
                    for chunk in fade_out_pcm(tail).chunks(TICK_BYTES) {
                        let _ = pcm_tx.send(chunk.to_vec()).await;
                        tokio::time::sleep(Duration::from_millis(TICK_MS)).await;
                    }
                } else if let Some(ref mut next) = next_prepared {
                    let overlap = align_frame_bytes(tail.len().min(next.pcm.len()));
                    let mixed = crossfade_pcm_frames(&tail[..overlap], &next.pcm[..overlap]);
                    for chunk in mixed.chunks(TICK_BYTES) {
                        let _ = pcm_tx.send(chunk.to_vec()).await;
                        tokio::time::sleep(Duration::from_millis(TICK_MS)).await;
                    }
                    // Consume the overlapped head from next track so it doesn't replay.
                    next.pcm.drain(..overlap);
                } else {
                    for chunk in tail.chunks(TICK_BYTES) {
                        let _ = pcm_tx.send(chunk.to_vec()).await;
                        tokio::time::sleep(Duration::from_millis(TICK_MS)).await;
                    }
                }
            }

            current = next_prepared;
        }
    }

    async fn refill_queue(
        &self,
        queue: &mut VecDeque<(PlannedBlock, PlannedTrack)>,
        vibe_prompt: Option<&str>,
        last_theme: &mut Option<BlockTheme>,
    ) {
        let settings = self.store.settings().await;
        let block = self
            .brain
            .plan_next_block(vibe_prompt, settings.voiceover_mode, *last_theme)
            .await;
        *last_theme = Some(block.theme);
        for item in block.items.clone() {
            queue.push_back((block.clone(), item));
        }
    }

    async fn prepare_track(
        &self,
        cache_dir: &Path,
        block: &PlannedBlock,
        item: PlannedTrack,
    ) -> Result<PreparedTrack> {
        let settings = self.store.settings().await;
        let track_id = &item.track.id;
        let audio_path = cache_dir.join(format!("track_{track_id}.audio"));
        let pcm_path = cache_dir.join(format!("track_{track_id}.pcm"));
        let tts_path = cache_dir.join(format!("tts_{track_id}.wav"));

        let started = std::time::Instant::now();
        let script = if settings.voiceover_mode != VoiceoverMode::Off {
            item.voiceover_script.clone()
        } else {
            None
        };

        // Download the song and synthesize the DJ voice at the same time.
        let download = async {
            self.navidrome
                .download_song(track_id, &audio_path)
                .await
                .with_context(|| format!("downloading track {track_id} from Navidrome"))
        };
        let tts = async {
            let Some(script) = script.as_deref() else {
                return false;
            };
            match self
                .tts
                .synthesize_wav(script, &settings.kokoro_voice, settings.kokoro_speed, &tts_path)
                .await
            {
                Ok(()) => true,
                Err(err) => {
                    warn!("Kokoro TTS synthesis failed (continuing without voiceover): {err}");
                    false
                }
            }
        };
        let (download_res, use_tts) = tokio::join!(download, tts);
        if let Err(err) = download_res {
            let _ = tokio::fs::remove_file(&tts_path).await;
            return Err(err);
        }
        let voiceover_active = use_tts;
        let fetch_ms = started.elapsed().as_millis() as u64;

        let decode_res = decode_to_pcm(
            &self.cfg.ffmpeg_bin,
            &audio_path,
            if use_tts { Some(&tts_path) } else { None },
            &pcm_path,
            item.track.replay_gain_track_db,
        )
        .await;

        let _ = tokio::fs::remove_file(&audio_path).await;
        let _ = tokio::fs::remove_file(&tts_path).await;

        decode_res?;
        let pcm = tokio::fs::read(&pcm_path).await?;
        let _ = tokio::fs::remove_file(&pcm_path).await;

        if pcm.len() < FRAME_BYTES {
            bail!("decoded PCM for track {track_id} was empty");
        }

        info!(
            track = %item.track.title,
            artist = %item.track.artist,
            voiceover = voiceover_active,
            fetch_ms,
            total_ms = started.elapsed().as_millis() as u64,
            bytes = pcm.len(),
            "Prepared track PCM"
        );

        Ok(PreparedTrack {
            item,
            block_id: block.id.clone(),
            block_title: block.title.clone(),
            block_theme: block.theme,
            block_rationale: block.rationale.clone(),
            voiceover_active,
            pcm,
        })
    }
}

async fn sleep_until_next_tick(start: &mut tokio::time::Instant, ticks_sent: &mut u64) {
    *ticks_sent += 1;
    let target = *start + Duration::from_millis(TICK_MS * *ticks_sent);
    tokio::time::sleep_until(target).await;
}

async fn decode_to_pcm(
    ffmpeg_bin: &str,
    audio_path: &Path,
    tts_wav_path: Option<&Path>,
    out_pcm_path: &Path,
    replay_gain_db: Option<f32>,
) -> Result<()> {
    let gain_filter = replay_gain_db
        .map(|db| format!(",volume={db:.2}dB"))
        .unwrap_or_default();

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(["-y", "-v", "error", "-i"]).arg(audio_path);

    if let Some(tts_path) = tts_wav_path {
        // DJ speaks first on a clean channel, then the song kicks off after a short breath.
        let filter = format!(
            "[0:a]aresample={SAMPLE_RATE},aformat=sample_fmts=fltp:channel_layouts=stereo{gain_filter}[music];\
             [1:a]aresample={SAMPLE_RATE},aformat=sample_fmts=fltp:channel_layouts=stereo,apad=pad_dur=0.35[voice];\
             [voice][music]concat=n=2:v=0:a=1[out]"
        );
        cmd.arg("-i")
            .arg(tts_path)
            .args(["-filter_complex", &filter, "-map", "[out]"]);
    } else if !gain_filter.is_empty() {
        let af = format!("aresample={SAMPLE_RATE}{gain_filter}");
        cmd.args(["-af", &af]);
    }

    let output = cmd
        .args([
            "-vn",
            "-ar",
            &SAMPLE_RATE.to_string(),
            "-ac",
            &CHANNELS.to_string(),
            "-f",
            "s16le",
        ])
        .arg(out_pcm_path)
        .output()
        .await
        .with_context(|| format!("spawning {ffmpeg_bin} for PCM decode"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("ffmpeg decode failed: {stderr}");
    }
    Ok(())
}

async fn run_mp3_encoder(
    ffmpeg_bin: &str,
    pcm_rx: &mut mpsc::Receiver<Vec<u8>>,
    tx_audio: &broadcast::Sender<Bytes>,
) -> Result<()> {
    let mut child = Command::new(ffmpeg_bin)
        .args([
            "-v",
            "error",
            "-f",
            "s16le",
            "-ar",
            &SAMPLE_RATE.to_string(),
            "-ac",
            &CHANNELS.to_string(),
            "-i",
            "pipe:0",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            "-flush_packets",
            "1",
            "-f",
            "mp3",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn {ffmpeg_bin} MP3 encoder"))?;

    let mut stdin = child.stdin.take().context("missing ffmpeg stdin")?;
    let mut stdout = child.stdout.take().context("missing ffmpeg stdout")?;
    let tx_clone = tx_audio.clone();

    let reader = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let _ = tx_clone.send(Bytes::copy_from_slice(&buf[..n]));
                }
                Err(_) => break,
            }
        }
    });

    while let Some(pcm_chunk) = pcm_rx.recv().await {
        if stdin.write_all(&pcm_chunk).await.is_err() {
            break;
        }
    }

    drop(stdin);
    let _ = reader.await;
    let status = child.wait().await?;
    if !status.success() {
        bail!("ffmpeg MP3 encoder exited with {status}");
    }
    Ok(())
}

pub fn align_frame_bytes(n: usize) -> usize {
    n - (n % FRAME_BYTES)
}

/// Equal-power crossfade (`cos`/`sin` curve) between two equal-length `s16le` PCM slices.
pub fn crossfade_pcm_frames(tail_a: &[u8], head_b: &[u8]) -> Vec<u8> {
    let len = align_frame_bytes(tail_a.len().min(head_b.len()));
    let total_frames = len / FRAME_BYTES;
    if total_frames == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; len];
    for frame in 0..total_frames {
        let t = frame as f32 / total_frames as f32;
        let angle = t * FRAC_PI_2;
        let gain_a = angle.cos();
        let gain_b = angle.sin();

        for ch in 0..CHANNELS {
            let idx = frame * FRAME_BYTES + ch * BYTES_PER_SAMPLE;
            let s_a = i16::from_le_bytes([tail_a[idx], tail_a[idx + 1]]) as f32;
            let s_b = i16::from_le_bytes([head_b[idx], head_b[idx + 1]]) as f32;
            let mixed = (s_a * gain_a + s_b * gain_b)
                .round()
                .clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            let bytes = mixed.to_le_bytes();
            out[idx] = bytes[0];
            out[idx + 1] = bytes[1];
        }
    }
    out
}

pub fn fade_out_pcm(pcm: &[u8]) -> Vec<u8> {
    let len = align_frame_bytes(pcm.len());
    let total_frames = len / FRAME_BYTES;
    if total_frames == 0 {
        return Vec::new();
    }
    let mut out = vec![0u8; len];
    for frame in 0..total_frames {
        let gain = 1.0 - (frame as f32 / total_frames as f32);
        for ch in 0..CHANNELS {
            let idx = frame * FRAME_BYTES + ch * BYTES_PER_SAMPLE;
            let s = i16::from_le_bytes([pcm[idx], pcm[idx + 1]]) as f32;
            let faded = (s * gain).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            let bytes = faded.to_le_bytes();
            out[idx] = bytes[0];
            out[idx + 1] = bytes[1];
        }
    }
    out
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossfade_transitions_from_track_a_to_track_b() {
        let frames = 100;
        let mut a = vec![0u8; frames * FRAME_BYTES];
        let mut b = vec![0u8; frames * FRAME_BYTES];
        for f in 0..frames {
            for ch in 0..CHANNELS {
                let idx = f * FRAME_BYTES + ch * BYTES_PER_SAMPLE;
                a[idx..idx + 2].copy_from_slice(&10_000i16.to_le_bytes());
                b[idx..idx + 2].copy_from_slice(&(-10_000i16).to_le_bytes());
            }
        }
        let mixed = crossfade_pcm_frames(&a, &b);
        let first = i16::from_le_bytes([mixed[0], mixed[1]]);
        let last_idx = (frames - 1) * FRAME_BYTES;
        let last = i16::from_le_bytes([mixed[last_idx], mixed[last_idx + 1]]);
        assert!(first > 9_000);
        assert!(last < -9_000);
    }
}
