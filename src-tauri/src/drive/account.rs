//! Who the app is to Google: the team's setup (client ID and secret, and a service account
//! for public folders) and this person's own sign-in.
//!
//! All of it lives in one rclone config that belongs to this app, encrypted the way rclone
//! encrypts it. rclone won't encrypt a config it creates itself, so the app writes the file
//! and rclone only ever opens one that is encrypted already. The password is random and kept
//! in Windows Credential Manager or the macOS Keychain.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use crypto_secretbox::aead::Aead;
use crypto_secretbox::{KeyInit, XSalsa20Poly1305};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::api::{self, ApiError};
use super::rclone::{Rclone, random_text};

/// The two rclone remotes in the config.
pub const PUBLIC: &str = "public";
pub const PRIVATE: &str = "private";

const SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const HEADER: &str = "RCLONE_ENCRYPT_V0:";
const NONCE: usize = 24;
/// How long someone has to finish signing in in their browser.
const SIGN_IN_LIMIT: Duration = Duration::from_secs(5 * 60);

/// The team's Google app ("OAuth client", type Desktop).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Client {
    pub id: String,
    pub secret: String,
}

impl Client {
    pub fn new(id: &str, secret: &str) -> Result<Self, String> {
        let (id, secret) = (id.trim(), secret.trim());
        let plain =
            |s: &str| !s.is_empty() && s.len() < 300 && s.chars().all(|c| c.is_ascii_graphic());
        if !plain(id) || !id.ends_with(".apps.googleusercontent.com") {
            return Err(
                "That isn't a Google client ID. It ends with .apps.googleusercontent.com.".into(),
            );
        }
        if !plain(secret) {
            return Err("The client secret is missing, or has a space in it.".into());
        }
        Ok(Self {
            id: id.into(),
            secret: secret.into(),
        })
    }
}

/// The service account that reads public folders, so nobody has to sign in for those.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Robot {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    project_id: String,
    #[serde(default)]
    private_key_id: String,
    private_key: String,
    pub client_email: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    token_uri: String,
}

impl Robot {
    fn new(value: &Value) -> Result<Self, String> {
        const BAD: &str = "The service account key in that file isn't complete. Create a new JSON key in Google Cloud and use that file as it is.";
        let mut robot: Robot = serde_json::from_value(value.clone()).map_err(|_| BAD)?;
        if robot.kind != "service_account"
            || !robot.client_email.ends_with(".gserviceaccount.com")
            || robot.signing_key().is_none()
        {
            return Err(BAD.into());
        }
        // Never whatever address a file asks for: this is where the signed request goes.
        robot.token_uri = TOKEN_URL.into();
        Ok(robot)
    }

    fn signing_key(&self) -> Option<ring::signature::RsaKeyPair> {
        let body: String = self
            .private_key
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .flat_map(|l| l.trim().chars())
            .collect();
        ring::signature::RsaKeyPair::from_pkcs8(&STANDARD.decode(body).ok()?).ok()
    }

    /// The signed request Google exchanges for an hour's access.
    fn assertion(&self, now: u64) -> Result<String, String> {
        const FAILED: &str = "Couldn't use the service account key in this setup.";
        let part = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
        // A little in the past, for computers whose clock runs slightly ahead.
        let start = now.saturating_sub(30);
        let head = part(json!({"alg": "RS256", "typ": "JWT", "kid": self.private_key_id}));
        let claims = part(json!({
            "iss": self.client_email, "scope": SCOPE, "aud": TOKEN_URL,
            "iat": start, "exp": start + 3600,
        }));
        let message = format!("{head}.{claims}");
        let key = self.signing_key().ok_or(FAILED)?;
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            message.as_bytes(),
            &mut signature,
        )
        .map_err(|_| FAILED)?;
        Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    pub async fn token(&self, http: &reqwest::Client) -> Result<String, ApiError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let form = HashMap::from([
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:jwt-bearer".to_string(),
            ),
            ("assertion", self.assertion(now).map_err(ApiError::Other)?),
        ]);
        api::fetch_token(http, &form).await
    }
}

/// Everything that's saved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Account {
    pub client: Option<Client>,
    pub robot: Option<Robot>,
    /// This person's sign-in, as rclone writes it. Never leaves the encrypted config.
    pub token: Option<String>,
}

impl Account {
    /// Adds what's in a setup file. A sign-in made with another Google app stops working,
    /// so it goes when the client changes.
    pub fn merge(&mut self, setup: Setup) {
        if let Some(client) = setup.client {
            if self.client.as_ref() != Some(&client) {
                self.token = None;
            }
            self.client = Some(client);
        }
        if setup.robot.is_some() {
            self.robot = setup.robot;
        }
    }

    /// Values that must never show up in a log.
    pub fn secrets(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(c) = &self.client {
            out.extend([c.id.clone(), c.secret.clone()]);
        }
        if let Some(r) = &self.robot {
            out.extend([r.private_key_id.clone(), r.client_email.clone()]);
        }
        if let Some(token) = self
            .token
            .as_deref()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
        {
            for key in ["access_token", "refresh_token"] {
                out.extend(token[key].as_str().map(String::from));
            }
        }
        out
    }

    /// An hour's access as the person who signed in.
    pub async fn token(&self, http: &reqwest::Client) -> Result<String, ApiError> {
        let refresh = self
            .token
            .as_deref()
            .and_then(|t| serde_json::from_str::<Value>(t).ok())
            .and_then(|t| t["refresh_token"].as_str().map(String::from));
        let (Some(client), Some(refresh)) = (&self.client, refresh) else {
            return Err(ApiError::SignIn);
        };
        let form = HashMap::from([
            ("grant_type", "refresh_token".to_string()),
            ("client_id", client.id.clone()),
            ("client_secret", client.secret.clone()),
            ("refresh_token", refresh),
        ]);
        api::fetch_token(http, &form).await
    }

    fn to_config(&self) -> Result<String, String> {
        let mut out = String::new();
        let mut section = |name: &str, values: &[(&str, &str)]| {
            out.push_str(&format!("[{name}]\ntype = drive\nscope = drive.readonly\n"));
            for (key, value) in values {
                out.push_str(&format!("{key} = {value}\n"));
            }
            out.push('\n');
        };
        if let Some(robot) = &self.robot {
            // On one line: the key's own line breaks are escaped in JSON.
            let key = serde_json::to_string(robot).map_err(|e| e.to_string())?;
            section(PUBLIC, &[("service_account_credentials", &key)]);
        }
        if let Some(client) = &self.client {
            let mut values = vec![
                ("client_id", client.id.as_str()),
                ("client_secret", &client.secret),
            ];
            values.extend(self.token.as_deref().map(|t| ("token", t)));
            section(PRIVATE, &values);
        }
        Ok(out)
    }

    fn from_config(text: &str) -> Self {
        let mut remotes: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut name = String::new();
        for line in text.lines().map(str::trim) {
            if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                name = section.to_string();
            } else if let Some((key, value)) =
                line.split_once('=').filter(|_| !line.starts_with('#'))
            {
                remotes
                    .entry(name.clone())
                    .or_default()
                    .insert(key.trim().into(), value.trim().into());
            }
        }
        let get = |remote: &str, key: &str| {
            remotes
                .get(remote)
                .and_then(|r| r.get(key))
                .filter(|v| !v.is_empty())
                .cloned()
        };
        Self {
            client: get(PRIVATE, "client_id")
                .zip(get(PRIVATE, "client_secret"))
                .map(|(id, secret)| Client { id, secret }),
            robot: get(PUBLIC, "service_account_credentials")
                .and_then(|json| serde_json::from_str(&json).ok()),
            token: get(PRIVATE, "token"),
        }
    }
}

/// What a setup file holds. There is no field for a sign-in, so one can't end up in it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub client: Option<Client>,
    pub robot: Option<Robot>,
}

const SETUP_KIND: &str = "crude-toolkit-google-drive";

impl Setup {
    /// Reads a teammate's setup file, or either of the two files Google Cloud hands out: the
    /// OAuth client's and the service account's.
    pub fn read(text: &str) -> Result<Self, String> {
        const OTHER: &str = "That isn't a Drive setup file. Use the one a teammate sent you, or a JSON file downloaded from Google Cloud.";
        let value: Value =
            serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| OTHER)?;
        let client = |v: &Value, id: &str, secret: &str| {
            Client::new(
                v[id].as_str().unwrap_or_default(),
                v[secret].as_str().unwrap_or_default(),
            )
        };
        if value["kind"] == SETUP_KIND {
            let setup = Self {
                client: (!value["clientId"].is_null())
                    .then(|| client(&value, "clientId", "clientSecret"))
                    .transpose()?,
                robot: value
                    .get("serviceAccount")
                    .filter(|v| !v.is_null())
                    .map(Robot::new)
                    .transpose()?,
            };
            return if setup == Self::default() {
                Err(OTHER.into())
            } else {
                Ok(setup)
            };
        }
        if value.get("web").is_some() {
            return Err("That's a web client. In Google Cloud, create an OAuth client of type Desktop app and use its file.".into());
        }
        if let Some(installed) = value.get("installed") {
            return Ok(Self {
                client: Some(client(installed, "client_id", "client_secret")?),
                robot: None,
            });
        }
        if value["type"] == "service_account" {
            return Ok(Self {
                client: None,
                robot: Some(Robot::new(&value)?),
            });
        }
        Err(OTHER.into())
    }

    /// The file for teammates.
    pub fn write(&self) -> String {
        let value = json!({
            "kind": SETUP_KIND,
            "note": "Private: share only with your team. Import it in Crude's Toolkit under Settings > Google Drive.",
            "clientId": self.client.as_ref().map(|c| &c.id),
            "clientSecret": self.client.as_ref().map(|c| &c.secret),
            "serviceAccount": self.robot,
        });
        serde_json::to_string_pretty(&value).unwrap_or_default()
    }
}

/// Where the config's password is kept.
#[derive(Clone)]
pub enum Vault {
    /// Windows Credential Manager or the macOS Keychain, under this name.
    System(String),
    #[cfg(test)]
    Fixed(String),
}

impl Vault {
    fn entry(service: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(service, "drive-config").map_err(|e| Self::failed(&e))
    }

    fn failed(e: &keyring::Error) -> String {
        let place = if cfg!(windows) {
            "Windows Credential Manager"
        } else {
            "the macOS Keychain"
        };
        // Kinds only: an error can carry the stored value itself.
        let why = match e {
            keyring::Error::NoStorageAccess(_) => "It's locked, or access was refused.",
            _ => "It didn't answer.",
        };
        format!("Couldn't reach {place}, where the Drive setup's password is kept. {why}")
    }

    fn get(&self) -> Result<Option<String>, String> {
        match self {
            Vault::System(service) => match Self::entry(service)?.get_password() {
                Ok(p) => Ok(Some(p)),
                Err(keyring::Error::NoEntry) => Ok(None),
                Err(e) => Err(Self::failed(&e)),
            },
            #[cfg(test)]
            Vault::Fixed(p) => Ok(Some(p.clone())),
        }
    }

    fn get_or_make(&self) -> Result<String, String> {
        if let Some(p) = self.get()? {
            return Ok(p);
        }
        match self {
            Vault::System(service) => {
                let p = random_text(32)?;
                Self::entry(service)?
                    .set_password(&p)
                    .map_err(|e| Self::failed(&e))?;
                Ok(p)
            }
            #[cfg(test)]
            Vault::Fixed(p) => Ok(p.clone()),
        }
    }
}

/// rclone's own way from a password to a key.
fn cipher(password: &str) -> XSalsa20Poly1305 {
    let key: [u8; 32] = Sha256::digest(format!("[{password}][rclone-config]")).into();
    XSalsa20Poly1305::new(&key.into())
}

fn seal(password: &str, text: &str) -> Result<String, String> {
    use ring::rand::SecureRandom;
    const FAILED: &str = "Couldn't encrypt the Drive setup.";
    let mut nonce = [0u8; NONCE];
    ring::rand::SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| FAILED)?;
    let sealed = cipher(password)
        .encrypt(&nonce.into(), text.as_bytes())
        .map_err(|_| FAILED)?;
    let bytes = [&nonce[..], &sealed].concat();
    Ok(format!(
        "# Encrypted rclone configuration File\n\n{HEADER}\n{}",
        STANDARD.encode(bytes)
    ))
}

fn unseal(password: &str, file: &str) -> Option<String> {
    let (_, body) = file.split_once(HEADER)?;
    let body: String = body.split_whitespace().collect();
    let bytes = STANDARD.decode(body).ok()?;
    let (nonce, sealed) = bytes.split_at_checked(NONCE)?;
    let nonce: [u8; NONCE] = nonce.try_into().ok()?;
    let plain = cipher(password).decrypt(&nonce.into(), sealed).ok()?;
    String::from_utf8(plain).ok()
}

/// The encrypted config on disk.
#[derive(Clone)]
pub struct Store {
    pub config: PathBuf,
    pub vault: Vault,
}

impl Store {
    pub fn load(&self) -> Result<Account, String> {
        let file = match std::fs::read_to_string(&self.config) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Account::default()),
            Err(e) => return Err(format!("Couldn't read the Drive setup: {e}")),
        };
        // No password, or not the right one: the file came from another computer or account.
        // It can't be opened again, so it's as if there were no setup.
        Ok(self
            .vault
            .get()?
            .and_then(|p| unseal(&p, &file))
            .map(|text| Account::from_config(&text))
            .unwrap_or_default())
    }

    pub fn save(&self, account: &Account) -> Result<(), String> {
        let failed = |e: std::io::Error| format!("Couldn't save the Drive setup: {e}");
        let sealed = seal(&self.vault.get_or_make()?, &account.to_config()?)?;
        if let Some(dir) = self.config.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        // Write then rename, so a crash never leaves half a file.
        let new = self.config.with_extension("new");
        std::fs::write(&new, sealed).map_err(failed)?;
        std::fs::rename(&new, &self.config).map_err(failed)
    }

    /// The password, for handing to rclone. Only once a config has been saved: rclone would
    /// write a new one unencrypted.
    pub fn password(&self) -> Result<String, String> {
        const NONE: &str = "Google Drive isn't set up on this computer yet.";
        if !self.config.is_file() {
            return Err(NONE.into());
        }
        self.vault.get()?.ok_or_else(|| NONE.into())
    }
}

/// What the browser shows once Google is done. rclone fills in the two cases.
const DONE_PAGE: &str = r#"<!doctype html><html lang="en"><meta charset="utf-8"><title>Crude's Toolkit</title><style>body{font:16px/1.5 system-ui,sans-serif;background:#0b0d10;color:#e8eaed;display:grid;place-content:center;min-height:100vh;margin:0;text-align:center}h1{font-size:24px;margin:0 0 8px}p{margin:0;color:#a7adb5}</style><body><div>{{ if .OK }}<h1>You're signed in</h1><p>Close this tab and go back to Crude's Toolkit.</p>{{ else }}<h1>Sign-in didn't finish</h1><p>Close this tab, go back to Crude's Toolkit and try again.</p>{{ end }}</div></body></html>"#;

/// Signs a person in with Google in their own browser. rclone waits for the answer and
/// saves the sign-in in the config; `open` shows the page.
pub async fn sign_in(
    rclone: &Rclone,
    client: &Client,
    open: impl Fn(&str) -> Result<(), String>,
    stop: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let started = rclone
        .call(
            "config/create",
            json!({
                "name": PRIVATE,
                "type": "drive",
                "parameters": {
                    "scope": "drive.readonly",
                    "client_id": client.id,
                    "client_secret": client.secret,
                    // rclone would open the browser itself, inside the limits the app puts
                    // on its tools.
                    "config_auth_no_browser": "true",
                    "config_template": DONE_PAGE,
                },
                "opt": { "noObscure": true },
                "_async": true,
            }),
        )
        .await?;
    let job = started["jobid"].clone();
    let deadline = tokio::time::Instant::now() + SIGN_IN_LIMIT;
    let mut opened = false;
    let result = loop {
        let status = rclone.call("job/status", json!({"jobid": job})).await?;
        if status["finished"] == true {
            break match status["error"].as_str().filter(|e| !e.is_empty()) {
                None => Ok(()),
                Some(e) => Err(sign_in_error(e)),
            };
        }
        if !opened {
            let status = rclone.call("config/oauthstatus", json!({})).await?;
            if let Some(url) = status["authUrl"].as_str().filter(|u| !u.is_empty()) {
                if !url.starts_with("http://127.0.0.1:") {
                    break Err("rclone gave an unexpected sign-in address.".into());
                }
                open(url)?;
                opened = true;
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
            _ = stop.wait_for(|s| *s) => break Err("Sign-in was cancelled.".into()),
        }
        if tokio::time::Instant::now() > deadline {
            break Err("Sign-in took too long, so it was stopped. Try again.".into());
        }
    };
    if result.is_err() {
        let _ = rclone.call("config/oauthstop", json!({})).await;
    }
    result
}

fn sign_in_error(said: &str) -> String {
    let has = |needle: &str| said.contains(needle);
    if has("access_denied") {
        "Google said access was refused. Try again and choose Allow. If Google said the app is blocked, ask whoever made the setup file.".into()
    } else if has("invalid_client") || has("unauthorized_client") {
        "Google doesn't recognise the client ID and secret in this setup. Ask whoever sent the setup file for a new one.".into()
    } else if has("address already in use") || has("Only one usage of each socket address") {
        "Another program is using the port Google sign-in needs. Close other apps that are signing in to Google, then try again.".into()
    } else {
        "Sign-in didn't finish. Check your internet connection and try again.".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service account key made on the spot, so there's never one in the repo.
    fn test_key() -> &'static str {
        static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        KEY.get_or_init(|| {
            const MAKE: &str = r#"
                const { privateKey } = require("crypto").generateKeyPairSync("rsa", { modulusLength: 2048 });
                console.log(JSON.stringify({ type: "service_account", project_id: "test", private_key_id: "k1",
                  private_key: privateKey.export({ type: "pkcs8", format: "pem" }), client_id: "1",
                  client_email: "robot@test.iam.gserviceaccount.com", token_uri: "https://oauth2.googleapis.com/token" }))"#;
            let out = std::process::Command::new("node").args(["-e", MAKE]).output().expect("node");
            String::from_utf8(out.stdout).unwrap()
        })
    }

    fn robot() -> Robot {
        Robot::new(&serde_json::from_str(test_key()).unwrap()).unwrap()
    }

    fn client() -> Client {
        Client::new("123-abc.apps.googleusercontent.com", "GOCSPX-sssh").unwrap()
    }

    fn signed_in() -> Account {
        Account {
            client: Some(client()),
            robot: Some(robot()),
            token: Some(r#"{"access_token":"ya29.SECRET","refresh_token":"1//REFRESH","expiry":"2026-12-31T09:48:41Z"}"#.into()),
        }
    }

    #[test]
    fn a_setup_file_never_holds_the_sign_in() {
        let account = signed_in();
        let file = Setup {
            client: account.client.clone(),
            robot: account.robot.clone(),
        }
        .write();
        for secret in [
            "ya29",
            "REFRESH",
            "refresh_token",
            "access_token",
            "\"token\"",
        ] {
            assert!(!file.contains(secret), "{secret} is in the setup file");
        }
        let read = Setup::read(&file).unwrap();
        assert_eq!(read.client, account.client);
        assert_eq!(read.robot, account.robot);
        // A sign-in slipped into one is ignored.
        let mut tampered: Value = serde_json::from_str(&file).unwrap();
        tampered["token"] = json!({"refresh_token": "someone else"});
        let mut fresh = Account::default();
        fresh.merge(Setup::read(&tampered.to_string()).unwrap());
        assert_eq!(fresh.token, None);
    }

    #[test]
    fn reads_googles_own_files() {
        let desktop = r#"{"installed":{"client_id":"1-a.apps.googleusercontent.com","client_secret":"GOCSPX-x","redirect_uris":["http://localhost"]}}"#;
        assert_eq!(
            Setup::read(desktop).unwrap().client.unwrap().secret,
            "GOCSPX-x"
        );
        assert!(Setup::read(test_key()).unwrap().robot.is_some());
        let web = desktop.replace("installed", "web");
        assert!(Setup::read(&web).unwrap_err().contains("Desktop app"));
        for other in [
            "",
            "[]",
            "{}",
            "not json",
            r#"{"kind":"crude-toolkit-google-drive"}"#,
        ] {
            assert!(
                Setup::read(other)
                    .unwrap_err()
                    .contains("isn't a Drive setup file"),
                "{other}"
            );
        }
    }

    #[test]
    fn a_robot_key_cant_name_where_it_is_sent() {
        let mut value: Value = serde_json::from_str(test_key()).unwrap();
        value["token_uri"] = json!("https://evil.test/token");
        assert_eq!(Robot::new(&value).unwrap().token_uri, TOKEN_URL);
        value["private_key"] =
            json!("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n");
        assert!(Robot::new(&value).is_err());
    }

    #[test]
    fn the_robots_request_is_signed() {
        let robot = robot();
        let jwt = robot.assertion(1_800_000_000).unwrap();
        let (message, signature) = jwt.rsplit_once('.').unwrap();
        let key = robot.signing_key().unwrap();
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            key.public().as_ref(),
        )
        .verify(
            message.as_bytes(),
            &URL_SAFE_NO_PAD.decode(signature).unwrap(),
        )
        .unwrap();
        let claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(message.split_once('.').unwrap().1)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["scope"], SCOPE);
        assert_eq!(
            claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
            3600
        );
    }

    #[test]
    fn the_config_is_encrypted_and_comes_back() {
        let dir = std::env::temp_dir().join(format!("crude-test-{}", uuid::Uuid::new_v4()));
        let store = Store {
            config: dir.join("drive").join("rclone.conf"),
            vault: Vault::Fixed("a password".into()),
        };
        assert_eq!(store.load().unwrap(), Account::default());
        assert!(
            store.password().is_err(),
            "rclone must not start without a config"
        );
        store.save(&signed_in()).unwrap();
        let file = std::fs::read_to_string(&store.config).unwrap();
        assert!(file.contains(HEADER));
        for secret in ["GOCSPX", "REFRESH", "PRIVATE KEY", "client_id"] {
            assert!(!file.contains(secret), "{secret} is readable on disk");
        }
        assert_eq!(store.load().unwrap(), signed_in());
        // Another password: no setup, rather than an error nobody can fix.
        let other = Store {
            vault: Vault::Fixed("another".into()),
            ..store.clone()
        };
        assert_eq!(other.load().unwrap(), Account::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_client_ends_the_old_sign_in() {
        let mut account = signed_in();
        account.merge(Setup {
            client: Some(client()),
            robot: None,
        });
        assert!(account.token.is_some(), "the same client keeps it");
        account.merge(Setup {
            client: Some(Client::new("9.apps.googleusercontent.com", "x").unwrap()),
            robot: None,
        });
        assert_eq!(account.token, None);
        assert!(account.robot.is_some());
    }

    #[test]
    fn client_ids_are_checked() {
        assert!(Client::new(" 1-a.apps.googleusercontent.com\n", " s ").is_ok());
        assert!(Client::new("hello", "s").is_err());
        assert!(Client::new("1.apps.googleusercontent.com", "").is_err());
        assert!(Client::new("1\ntoken = x.apps.googleusercontent.com", "s").is_err());
    }

    /// Uses the real Credential Manager or Keychain, with an entry of its own.
    #[test]
    #[ignore = "touches this computer's credential store"]
    fn the_system_vault_keeps_a_password() {
        let name = format!("crude-toolkit-test-{}", uuid::Uuid::new_v4());
        let vault = Vault::System(name.clone());
        assert_eq!(vault.get().unwrap(), None);
        let made = vault.get_or_make().unwrap();
        assert_eq!(vault.get_or_make().unwrap(), made);
        Vault::entry(&name).unwrap().delete_credential().unwrap();
        assert_eq!(vault.get().unwrap(), None);
    }
}
