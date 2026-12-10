use std::path::Path;

use anyhow::{Context, Result, bail};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;
use crate::http_client::HttpClient;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub genre: Option<String>,
    pub genres: Vec<String>,
    pub year: Option<i32>,
    pub duration: u32,
    pub bpm: Option<u32>,
    pub starred: bool,
    pub play_count: u64,
    pub user_rating: Option<u8>,
    pub cover_art: Option<String>,
    pub last_played: Option<String>,
    pub replay_gain_track_db: Option<f32>,
}

#[derive(Debug, Clone)]
pub struct NavidromeClient {
    base_url: String,
    user: String,
    password: Option<String>,
    api_key: Option<String>,
    client_name: String,
    http: HttpClient,
}

impl NavidromeClient {
    pub fn from_config(cfg: &Config, http: HttpClient) -> Self {
        Self {
            base_url: cfg.navidrome_url.clone(),
            user: cfg.navidrome_user.clone(),
            password: cfg.navidrome_password.clone(),
            api_key: cfg.navidrome_api_key.clone(),
            client_name: cfg.navidrome_client_name.clone(),
            http,
        }
    }

    pub fn build_url(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<String> {
        let ep = endpoint.trim_start_matches('/');
        let mut pairs: Vec<(String, String)> = Vec::new();

        if let Some(api_key) = &self.api_key {
            pairs.push(("apiKey".to_string(), api_key.clone()));
        } else {
            let password = self
                .password
                .as_deref()
                .context("Set NAVIDROME_PASSWORD or NAVIDROME_API_KEY")?;
            let salt = random_salt(8);
            let token = md5_hex(format!("{password}{salt}").as_bytes());
            pairs.push(("u".to_string(), self.user.clone()));
            pairs.push(("s".to_string(), salt));
            pairs.push(("t".to_string(), token));
        }

        pairs.push(("v".to_string(), "1.16.1".to_string()));
        pairs.push(("c".to_string(), self.client_name.clone()));
        pairs.push(("f".to_string(), "json".to_string()));

        for (k, v) in params {
            pairs.push(((*k).to_string(), (*v).to_string()));
        }

        let query = pairs
            .into_iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    utf8_percent_encode(&k, NON_ALPHANUMERIC),
                    utf8_percent_encode(&v, NON_ALPHANUMERIC)
                )
            })
            .collect::<Vec<_>>()
            .join("&");

        Ok(format!("{}/rest/{ep}?{query}", self.base_url))
    }

    async fn call_json(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<Value> {
        let url = self.build_url(endpoint, params)?;
        let (status, text) = self.http.get_text(&url, 30).await?;
        if status >= 400 {
            bail!("Navidrome HTTP {status} on {endpoint}: {text}");
        }
        let parsed: Value =
            serde_json::from_str(&text).context("invalid JSON from Navidrome")?;
        let root = parsed
            .get("subsonic-response")
            .context("missing subsonic-response wrapper")?;
        if root.get("status").and_then(Value::as_str) != Some("ok") {
            let msg = root
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown Subsonic error");
            bail!("Navidrome error on {endpoint}: {msg}");
        }
        Ok(root.clone())
    }

    pub async fn ping(&self) -> Result<()> {
        let _ = self.call_json("ping", &[]).await?;
        Ok(())
    }

    pub async fn sync_all_songs(&self) -> Result<Vec<Track>> {
        let mut tracks = Vec::new();
        let page_size = 500usize;
        let mut offset = 0usize;

        loop {
            let offset_s = offset.to_string();
            let count_s = page_size.to_string();
            let root = self
                .call_json(
                    "search3",
                    &[
                        ("query", ""),
                        ("artistCount", "0"),
                        ("albumCount", "0"),
                        ("songCount", &count_s),
                        ("songOffset", &offset_s),
                    ],
                )
                .await?;

            let songs = root
                .get("searchResult3")
                .and_then(|sr| sr.get("song"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            if songs.is_empty() {
                break;
            }

            let fetched = songs.len();
            for song in songs {
                if let Some(track) = parse_song(&song) {
                    tracks.push(track);
                }
            }

            if fetched < page_size {
                break;
            }
            offset += fetched;
        }

        // Merge starred status in case search3 omits starred timestamps on some versions.
        if let Ok(starred_root) = self.call_json("getStarred2", &[]).await {
            if let Some(starred_songs) = starred_root
                .get("starred2")
                .and_then(|s| s.get("song"))
                .and_then(Value::as_array)
            {
                let starred_ids: std::collections::HashSet<&str> = starred_songs
                    .iter()
                    .filter_map(|s| s.get("id").and_then(Value::as_str))
                    .collect();
                for track in &mut tracks {
                    if starred_ids.contains(track.id.as_str()) {
                        track.starred = true;
                    }
                }
            }
        }

        Ok(tracks)
    }

    pub async fn download_song(&self, song_id: &str, dest: &Path) -> Result<()> {
        let url = self.build_url("stream", &[("id", song_id)])?;
        self.http.download_to_file(&url, dest, 120).await
    }

    pub async fn fetch_cover_art(&self, cover_id: &str) -> Result<Vec<u8>> {
        let url = self.build_url("getCoverArt", &[("id", cover_id), ("size", "500")])?;
        let (status, bytes) = self.http.get_bytes(&url, 20).await?;
        if status >= 400 {
            bail!("Navidrome cover art HTTP {status}");
        }
        Ok(bytes)
    }

    pub async fn scrobble(&self, song_id: &str, submission: bool, time_ms: Option<u64>) -> Result<()> {
        let sub_s = if submission { "true" } else { "false" };
        let time_s = time_ms.map(|t| t.to_string());
        let mut params = vec![("id", song_id), ("submission", sub_s)];
        if let Some(ref ts) = time_s {
            params.push(("time", ts.as_str()));
        }
        let _ = self.call_json("scrobble", &params).await?;
        Ok(())
    }

    pub async fn set_starred(&self, song_id: &str, starred: bool) -> Result<()> {
        let endpoint = if starred { "star" } else { "unstar" };
        let _ = self.call_json(endpoint, &[("id", song_id)]).await?;
        Ok(())
    }

    pub async fn create_playlist(&self, name: &str, song_ids: &[String]) -> Result<Option<String>> {
        let mut params: Vec<(&str, &str)> = Vec::with_capacity(1 + song_ids.len());
        params.push(("name", name));
        for id in song_ids {
            params.push(("songId", id.as_str()));
        }
        let root = self.call_json("createPlaylist", &params).await?;
        let id = root
            .get("playlist")
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        Ok(id)
    }

    pub async fn ensure_internet_radio(
        &self,
        name: &str,
        stream_url: &str,
        homepage_url: &str,
    ) -> Result<()> {
        let root = self.call_json("getInternetRadioStations", &[]).await?;
        let stations = root
            .get("internetRadioStations")
            .and_then(|s| s.get("internetRadioStation"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let exists = stations.iter().any(|s| {
            s.get("streamUrl").and_then(Value::as_str) == Some(stream_url)
                || s.get("name").and_then(Value::as_str) == Some(name)
        });
        if exists {
            return Ok(());
        }

        let _ = self
            .call_json(
                "createInternetRadioStation",
                &[
                    ("streamUrl", stream_url),
                    ("name", name),
                    ("homepageUrl", homepage_url),
                ],
            )
            .await?;
        Ok(())
    }
}

fn parse_song(v: &Value) -> Option<Track> {
    let id = v.get("id")?.as_str()?.to_string();
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Unknown Title")
        .to_string();
    let artist = v
        .get("artist")
        .and_then(Value::as_str)
        .unwrap_or("Unknown Artist")
        .to_string();
    let album = v
        .get("album")
        .and_then(Value::as_str)
        .unwrap_or("Unknown Album")
        .to_string();
    let genre = v.get("genre").and_then(Value::as_str).map(ToString::to_string);
    let mut genres: Vec<String> = v
        .get("genres")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|g| g.get("name").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if genres.is_empty() {
        if let Some(ref g) = genre {
            genres.push(g.clone());
        }
    }

    let replay_gain_track_db = v
        .get("replayGain")
        .and_then(|rg| rg.get("trackGain"))
        .and_then(Value::as_f64)
        .map(|x| x as f32);

    Some(Track {
        id,
        title,
        artist,
        album,
        genre,
        genres,
        year: v.get("year").and_then(Value::as_i64).map(|x| x as i32),
        duration: v.get("duration").and_then(Value::as_u64).unwrap_or(0) as u32,
        bpm: v
            .get("bpm")
            .and_then(Value::as_u64)
            .filter(|&b| b > 0)
            .map(|x| x as u32),
        starred: v.get("starred").is_some(),
        play_count: v.get("playCount").and_then(Value::as_u64).unwrap_or(0),
        user_rating: v.get("userRating").and_then(Value::as_u64).map(|x| x as u8),
        cover_art: v
            .get("coverArt")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        last_played: v
            .get("played")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        replay_gain_track_db,
    })
}

fn random_salt(len: usize) -> String {
    const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
        .collect()
}

/// Pure-Rust RFC 1321 MD5 digest for Subsonic token auth (`md5(password + salt)`).
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let j = i * 4;
            *word = u32::from_le_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a
                .wrapping_add(f)
                .wrapping_add(K[i])
                .wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
    }

    #[test]
    fn parse_song_extracts_metadata_and_replay_gain() {
        let json: Value = serde_json::json!({
            "id": "tr-1",
            "title": "Teardrop",
            "artist": "Massive Attack",
            "album": "Mezzanine",
            "genre": "Trip-Hop",
            "genres": [{"name": "Trip-Hop"}, {"name": "Electronic"}],
            "year": 1998,
            "duration": 330,
            "bpm": 77,
            "playCount": 14,
            "starred": "2025-01-01T00:00:00Z",
            "coverArt": "al-1",
            "replayGain": {"trackGain": -4.5}
        });
        let track = parse_song(&json).expect("track should parse");
        assert_eq!(track.id, "tr-1");
        assert_eq!(track.bpm, Some(77));
        assert!(track.starred);
        assert_eq!(track.genres, vec!["Trip-Hop", "Electronic"]);
        assert_eq!(track.replay_gain_track_db, Some(-4.5));
    }
}
