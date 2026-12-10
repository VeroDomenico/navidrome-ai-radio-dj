use std::path::Path;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

/// Lightweight async HTTP client backed by `/usr/bin/curl` so both HTTP and HTTPS
/// Navidrome, Ollama, and Kokoro endpoints work out of the box on macOS/Linux.
#[derive(Debug, Clone)]
pub struct HttpClient {
    curl_bin: String,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self {
            curl_bin: "curl".to_string(),
        }
    }
}

impl HttpClient {
    pub async fn get_bytes(&self, url: &str, timeout_secs: u64) -> Result<(u16, Vec<u8>)> {
        self.run_curl("GET", url, None, None, None, timeout_secs)
            .await
    }

    pub async fn get_bytes_with_auth(
        &self,
        url: &str,
        bearer_token: Option<&str>,
        timeout_secs: u64,
    ) -> Result<(u16, Vec<u8>)> {
        self.run_curl("GET", url, None, bearer_token, None, timeout_secs)
            .await
    }

    pub async fn get_text(&self, url: &str, timeout_secs: u64) -> Result<(u16, String)> {
        self.get_text_with_auth(url, None, timeout_secs).await
    }

    pub async fn get_text_with_auth(
        &self,
        url: &str,
        bearer_token: Option<&str>,
        timeout_secs: u64,
    ) -> Result<(u16, String)> {
        let (status, bytes) = self
            .get_bytes_with_auth(url, bearer_token, timeout_secs)
            .await?;
        let text = String::from_utf8(bytes).context("HTTP response was not valid UTF-8")?;
        Ok((status, text))
    }

    pub async fn post_json_text(
        &self,
        url: &str,
        json_body: &str,
        timeout_secs: u64,
    ) -> Result<(u16, String)> {
        self.post_json_text_with_auth(url, json_body, None, timeout_secs)
            .await
    }

    pub async fn post_json_text_with_auth(
        &self,
        url: &str,
        json_body: &str,
        bearer_token: Option<&str>,
        timeout_secs: u64,
    ) -> Result<(u16, String)> {
        let (status, bytes) = self
            .run_curl(
                "POST",
                url,
                Some("application/json"),
                bearer_token,
                Some(json_body.as_bytes()),
                timeout_secs,
            )
            .await?;
        let text = String::from_utf8(bytes).context("HTTP response was not valid UTF-8")?;
        Ok((status, text))
    }

    pub async fn post_json_bytes(
        &self,
        url: &str,
        json_body: &str,
        timeout_secs: u64,
    ) -> Result<(u16, Vec<u8>)> {
        self.run_curl(
            "POST",
            url,
            Some("application/json"),
            None,
            Some(json_body.as_bytes()),
            timeout_secs,
        )
        .await
    }

    pub async fn download_to_file(&self, url: &str, dest: &Path, timeout_secs: u64) -> Result<()> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let output = Command::new(&self.curl_bin)
            .args([
                "-sS",
                "-L",
                "--fail-with-body",
                "--max-time",
                &timeout_secs.to_string(),
                "-o",
            ])
            .arg(dest)
            .arg(url)
            .output()
            .await
            .with_context(|| format!("failed to spawn {} for download", self.curl_bin))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("download failed ({url}): {stderr}");
        }
        Ok(())
    }

    async fn run_curl(
        &self,
        method: &str,
        url: &str,
        content_type: Option<&str>,
        bearer_token: Option<&str>,
        body: Option<&[u8]>,
        timeout_secs: u64,
    ) -> Result<(u16, Vec<u8>)> {
        let mut cmd = Command::new(&self.curl_bin);
        cmd.args([
            "-sS",
            "-L",
            "-X",
            method,
            "--max-time",
            &timeout_secs.to_string(),
            "-w",
            "\n%{http_code}",
        ]);
        if let Some(ct) = content_type {
            cmd.args(["-H", &format!("Content-Type: {ct}")]);
        }
        if let Some(tok) = bearer_token {
            cmd.args(["-H", &format!("Authorization: Bearer {tok}")]);
        }
        if body.is_some() {
            cmd.args(["--data-binary", "@-"]);
        }
        cmd.arg(url);

        cmd.stdin(if body.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        });
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {}", self.curl_bin))?;

        if let Some(payload) = body {
            use tokio::io::AsyncWriteExt;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(payload).await?;
                stdin.shutdown().await?;
            }
        }

        let output = child.wait_with_output().await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("HTTP {method} {url} failed: {stderr}");
        }

        let raw = output.stdout;
        let Some(split_pos) = raw.iter().rposition(|&b| b == b'\n') else {
            bail!("unexpected curl output format for {url}");
        };
        let body_bytes = raw[..split_pos].to_vec();
        let code_str = std::str::from_utf8(&raw[split_pos + 1..])?.trim();
        let status: u16 = code_str
            .parse()
            .with_context(|| format!("invalid HTTP status code '{code_str}'"))?;
        Ok((status, body_bytes))
    }
}
