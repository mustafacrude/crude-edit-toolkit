//! The hidden rclone that does the downloading. It runs as `rclone rcd`: it listens on this
//! computer only, behind a random password, and takes its orders as small web requests. That
//! keeps Google credentials off command lines, which other programs can read.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::watch;

use crate::jobs::LogFile;
use crate::tools;

const START_LIMIT: Duration = Duration::from_secs(30);

/// `n` random bytes as text, for passwords nobody ever types.
pub fn random_text(n: usize) -> Result<String, String> {
    use ring::rand::SecureRandom;
    let mut bytes = vec![0u8; n];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "This computer couldn't make a random password.".to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// Takes secrets out of text before it's kept, shown or copied: the exact values this app
/// knows, and anything that looks like Google's.
pub fn scrub(line: &str, secrets: &[String]) -> String {
    let mut out = line.to_string();
    for secret in secrets.iter().filter(|s| s.len() >= 6) {
        out = out.replace(secret.as_str(), "<hidden>");
    }
    for start in ["ya29.", "GOCSPX-", "1//0", "Bearer ", "-----BEGIN"] {
        let mut from = 0;
        while let Some(at) = out[from..].find(start).map(|i| i + from) {
            let body = at + start.len();
            let end = if start == "-----BEGIN" {
                out.len()
            } else {
                out[body..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || "-_./+=~".contains(c)))
                    .map_or(out.len(), |i| i + body)
            };
            out.replace_range(at..end, "<hidden>");
            from = at + "<hidden>".len();
        }
    }
    out
}

/// How to reach Google. Always the ordinary way, except in tests, which put a stand-in for
/// Google in between.
#[derive(Clone, Debug, Default)]
pub struct Net {
    pub proxy: Option<String>,
    /// A certificate to trust as well.
    pub ca: Option<PathBuf>,
}

impl Net {
    /// Development builds can be pointed at the stand-in (tests/drive/serve.mjs); a release
    /// build doesn't look.
    pub fn from_env() -> Self {
        if !cfg!(debug_assertions) {
            return Self::default();
        }
        Self {
            proxy: std::env::var("CRUDE_TEST_PROXY").ok(),
            ca: std::env::var_os("CRUDE_TEST_CA").map(PathBuf::from),
        }
    }

    pub fn client(&self) -> Result<reqwest::Client, String> {
        let mut builder = reqwest::Client::builder().connect_timeout(Duration::from_secs(20));
        if let Some(proxy) = &self.proxy {
            builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|e| e.to_string())?);
        }
        if let Some(ca) = &self.ca {
            let pem = std::fs::read(ca).map_err(|e| e.to_string())?;
            let ca = reqwest::Certificate::from_pem(&pem).map_err(|e| e.to_string())?;
            builder = builder.add_root_certificate(ca);
        }
        builder.build().map_err(|e| e.to_string())
    }
}

/// The log of one download. Everything is scrubbed on its way in.
#[derive(Clone, Default)]
pub struct Log {
    file: Arc<Mutex<Option<LogFile>>>,
    secrets: Arc<Mutex<Vec<String>>>,
}

impl Log {
    pub fn hide(&self, secrets: impl IntoIterator<Item = String>) {
        self.secrets.lock().unwrap().extend(secrets);
    }

    pub fn to(file: LogFile) -> Self {
        Self {
            file: Arc::new(Mutex::new(Some(file))),
            ..Self::default()
        }
    }

    pub fn add(&self, line: &str) {
        let line = scrub(line, &self.secrets.lock().unwrap());
        if let Some(file) = self.file.lock().unwrap().as_mut() {
            file.line(&line);
        }
    }
}

pub struct Rclone {
    child: tokio::sync::Mutex<tokio::process::Child>,
    base: String,
    password: String,
    client: reqwest::Client,
}

impl Rclone {
    /// `config` has to exist and be encrypted (see account.rs).
    pub async fn start(
        exe: &Path,
        net: &Net,
        config: &Path,
        config_password: &str,
        log: &Log,
    ) -> Result<Self, String> {
        let password = random_text(32)?;
        log.hide([password.clone(), config_password.to_string()]);
        let mut cmd = tools::async_command(exe);
        // Someone who uses rclone themselves may have it set up this way; none of that is ours.
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_ascii_uppercase();
            if upper.starts_with("RCLONE_") || upper.starts_with("_RCLONE_") {
                cmd.env_remove(&name);
            }
        }
        cmd.args(["rcd", "--rc-addr", "127.0.0.1:0", "--ask-password=false"])
            .args(["--log-level", "INFO", "--config"])
            .arg(config)
            .env("RCLONE_CONFIG_PASS", config_password)
            .env("RCLONE_RC_USER", "toolkit")
            .env("RCLONE_RC_PASS", &password)
            // The app has settled every local name already; rclone must use paths as they are.
            .env("RCLONE_LOCAL_ENCODING", "None")
            // A pulled cable goes quiet rather than failing; notice within a minute, not five.
            .env("RCLONE_TIMEOUT", "60s")
            .env("RCLONE_CONTIMEOUT", "20s");
        if let Some(proxy) = &net.proxy {
            cmd.env("HTTPS_PROXY", proxy).env("NO_PROXY", "");
        }
        if let Some(ca) = &net.ca {
            cmd.env("RCLONE_CA_CERT", ca);
        }
        let mut child =
            tools::spawn(&mut cmd).map_err(|e| format!("Couldn't start rclone: {e}"))?;

        let (found, mut address) = watch::channel(None::<String>);
        let found = Arc::new(found);
        listen(child.stderr.take(), log.clone(), Arc::clone(&found));
        listen(child.stdout.take(), log.clone(), found);
        let base = tokio::time::timeout(START_LIMIT, address.wait_for(Option::is_some))
            .await
            .ok()
            .and_then(|r| r.ok().and_then(|v| v.clone()))
            .ok_or("rclone, the part that downloads, didn't start. An antivirus program may be blocking it.")?;

        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            child: tokio::sync::Mutex::new(child),
            base,
            password,
            client,
        })
    }

    /// Gives rclone an order and waits for the answer. `Err` is rclone's own message.
    pub async fn call(&self, command: &str, body: Value) -> Result<Value, String> {
        let answer = self
            .client
            .post(format!("{}{command}", self.base))
            .basic_auth("toolkit", Some(&self.password))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| "rclone stopped unexpectedly.".to_string())?;
        let ok = answer.status().is_success();
        let text = answer.text().await.unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if ok {
            Ok(value)
        } else {
            Err(value["error"]
                .as_str()
                .unwrap_or("rclone gave no reason")
                .to_string())
        }
    }

    /// Ends it and waits until it's gone.
    pub async fn stop(&self) {
        let _ = self.child.lock().await.kill().await;
    }

    /// Ends it without waiting.
    pub fn kill(&self) {
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
    }
}

/// Keeps what rclone prints, and catches the address it says it's listening on.
fn listen(
    pipe: Option<impl AsyncRead + Unpin + Send + 'static>,
    log: Log,
    found: Arc<watch::Sender<Option<String>>>,
) {
    let Some(pipe) = pipe else { return };
    tauri::async_runtime::spawn(async move {
        let mut lines = BufReader::new(pipe).split(b'\n');
        while let Ok(Some(line)) = lines.next_segment().await {
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end();
            if found.borrow().is_none()
                && let Some(at) = address_in(line)
            {
                let _ = found.send(Some(at));
                continue;
            }
            if !line.is_empty() {
                log.add(line);
            }
        }
    });
}

fn address_in(line: &str) -> Option<String> {
    let rest = &line[line.find("http://127.0.0.1:")?..];
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let address = &rest[..end];
    line.contains("Serving remote control")
        .then(|| format!("{}/", address.trim_end_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_address() {
        assert_eq!(
            address_in(
                "2026/12/31 08:48:40 NOTICE: Serving remote control on http://127.0.0.1:21103/"
            )
            .as_deref(),
            Some("http://127.0.0.1:21103/")
        );
        assert_eq!(address_in("see http://127.0.0.1:53682/auth"), None);
    }

    #[test]
    fn secrets_never_reach_the_log() {
        let path = std::env::temp_dir().join(format!("crude-test-{}.log", random_text(8).unwrap()));
        let log = Log::to(LogFile::create(&path));
        log.hide(["my-client-secret".into(), "".into()]);
        log.add("client_secret=my-client-secret, file.mp4 copied");
        log.add("Authorization: Bearer ya29.a0Af_-x/y then more");
        log.add(r#"{"refresh_token":"1//0gAbC-d_e","x":1}"#);
        log.add("key -----BEGIN PRIVATE KEY-----\\nMIIabc");
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        for secret in ["my-client-secret", "ya29", "a0Af", "0gAbC", "MIIabc"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        for kept in ["file.mp4 copied", "then more", r#","x":1}"#] {
            assert!(text.contains(kept), "{kept} not in {text}");
        }
    }

    #[test]
    fn random_text_is_long_and_different() {
        let (a, b) = (random_text(32).unwrap(), random_text(32).unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
    }
}
