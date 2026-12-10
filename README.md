# Navidrome AI DJ

A portable, headless AI radio station for **Navidrome** written in Rust (`axum`), inspired by Spotify's AI DJ:
- Curates 3–5 song **mini-sets ("blocks")** from your Navidrome library using any **OpenAI-compatible LLM** (`llama-swap`, `vLLM`, `LM Studio`, OpenAI) or **Ollama**.
- Generates optional DJ intros/commentary with **Kokoro TTS** over HTTP (`/v1/audio/speech`), supporting **custom blended voices** (e.g. `af_heart+af_nicole`).
- Mixes tracks, ReplayGain, crossfades, and ducked voiceovers through **FFmpeg** into a continuous live MP3 stream at `/stream.mp3`.
- Lets you toggle voiceovers **Off / Block Intros / Chatty** live, hit **DJ Pivot** for a new vibe, star tracks in Navidrome, save blocks as Navidrome playlists, and auto-scrobble plays back to Navidrome.

---

## Prerequisites

- **Navidrome** server (accessible over HTTP/HTTPS)
- **LLM backend:** An OpenAI-compatible server (`llama-swap`, `vLLM`, `LM Studio`, OpenAI) **or** `ollama`
- **Kokoro-FastAPI** accessible over HTTP (`KOKORO_URL`)
- **FFmpeg** (included in the Docker image, or `brew install ffmpeg` locally)

---

## Quick Start (Docker / Coolify)

1. Copy `.env.example` to `.env` and set your external URLs & credentials:
   ```bash
   cp .env.example .env
   ```
   - `NAVIDROME_URL`, `NAVIDROME_USER`, and `NAVIDROME_PASSWORD` (or `NAVIDROME_API_KEY`)
   - `PUBLIC_BASE_URL` (the LAN/reverse-proxy URL players and Navidrome will use to reach `/stream.mp3`)
   - `LLM_PROVIDER` (`openai` or `ollama`), `LLM_URL`, `LLM_MODEL` (`auto` picks the first model from `/v1/models`)
   - `KOKORO_URL` and `KOKORO_VOICE`

2. Start with Docker Compose:
   ```bash
   docker compose up -d --build
   ```

3. Open the Control UI & tune in:
   - Control UI: `http://<your-host>:8787`
   - Live Audio Stream: `http://<your-host>:8787/stream.mp3`

---

## Quick Start (Native Rust)

```bash
cp .env.example .env
cargo run --release
```

---

## Custom Kokoro Voices

In the Control UI (or `KOKORO_VOICE` in `.env`), use any single Kokoro voice (`af_heart`, `am_michael`, `bm_george`, etc.) or blend multiple voices with `+`:
- `af_heart+af_nicole`
- `am_michael+am_fenrir`
- `af_bella+bf_emma`
- Weighted blends supported by Kokoro-FastAPI, e.g. `af_heart(2)+af_sky(1)`

Switch **DJ Voiceovers** to **Off (Music only)** anytime for pure crossfaded AI curation with zero talking.
