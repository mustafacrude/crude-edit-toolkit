//! The two read-only Google Drive calls the app makes itself: one item, and what's in a
//! folder. rclone does the downloading; it isn't used for listing because it leaves out a
//! second file or folder with the same name.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::names::{Kind, Node};

const FILES: &str = "https://www.googleapis.com/drive/v3/files";
const ABOUT: &str = "https://www.googleapis.com/drive/v3/about";
const FOLDER: &str = "application/vnd.google-apps.folder";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";
const FIELDS: &str = "id,name,mimeType,size,md5Checksum,createdTime,modifiedTime,resourceKey,shortcutDetails(targetId,targetMimeType,targetResourceKey),capabilities(canDownload)";
/// Folders read at the same time.
const AT_ONCE: usize = 8;
const TRIES: u32 = 6;
/// Far above any shoot; stops a mistaken link to a whole company drive.
pub const MAX_ITEMS: usize = 200_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApiError {
    /// Not there, or not shared with whoever is asking. Google doesn't say which.
    NotVisible,
    /// The sign-in is no longer accepted.
    SignIn,
    Offline,
    /// The link's target isn't a folder.
    NotAFolder,
    TooBig,
    Stopped,
    Other(String),
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    mime_type: String,
    size: Option<String>,
    md5_checksum: Option<String>,
    created_time: Option<String>,
    modified_time: Option<String>,
    resource_key: Option<String>,
    shortcut_details: Option<Target>,
    capabilities: Option<Capabilities>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    target_id: Option<String>,
    target_resource_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Capabilities {
    can_download: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    #[serde(default)]
    files: Vec<Raw>,
    next_page_token: Option<String>,
    #[serde(default)]
    incomplete_search: bool,
}

/// Milliseconds since 1970 for Google's "2026-12-31T09:48:41.235Z". 0 if it isn't one.
fn millis(time: Option<&str>) -> i64 {
    fn parse(t: &str) -> Option<i64> {
        let n = |range: std::ops::Range<usize>| t.get(range)?.parse::<i64>().ok();
        let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
        let secs = n(11..13)? * 3600 + n(14..16)? * 60 + n(17..19)?;
        let ms = match t.get(19..)?.strip_prefix('.') {
            Some(rest) => {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                format!("{digits:0<3}").get(..3)?.parse().ok()?
            }
            None => 0,
        };
        // Days since 1970 (Howard Hinnant's days_from_civil).
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
        Some((days * 86_400 + secs) * 1000 + ms)
    }
    time.and_then(parse).unwrap_or(0)
}

/// What to call a Google file that has nothing to download.
fn native_name(mime: &str) -> Option<&'static str> {
    Some(match mime.strip_prefix("application/vnd.google-apps.")? {
        "document" => "Google Doc",
        "spreadsheet" => "Google Sheet",
        "presentation" => "Google Slides",
        "form" => "Google Form",
        "drawing" => "Google Drawing",
        "vid" => "Google Vids",
        _ => "Google file",
    })
}

fn kind_of(raw: &Raw) -> Kind {
    if raw.mime_type == FOLDER {
        Kind::Folder
    } else if let Some(what) = native_name(&raw.mime_type) {
        Kind::Native(what)
    } else {
        Kind::File {
            size: raw
                .size
                .as_deref()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0),
            md5: raw.md5_checksum.clone(),
            can_download: raw
                .capabilities
                .as_ref()
                .and_then(|c| c.can_download)
                .unwrap_or(true),
        }
    }
}

fn node_from(raw: &Raw, parent: Option<usize>) -> Node {
    Node {
        id: raw.id.clone(),
        name: raw.name.clone(),
        parent,
        kind: kind_of(raw),
        created_ms: millis(raw.created_time.as_deref()),
        modified_ms: millis(raw.modified_time.as_deref()),
        resource_key: raw.resource_key.clone(),
    }
}

/// Turns Google's answer to a failed call into what it means here.
/// The bool: worth trying again.
fn read_error(status: u16, body: &str) -> (ApiError, bool) {
    #[derive(Deserialize)]
    struct Body {
        error: Detail,
    }
    #[derive(Deserialize)]
    struct Detail {
        #[serde(default)]
        message: String,
        #[serde(default)]
        errors: Vec<Reason>,
    }
    #[derive(Deserialize)]
    struct Reason {
        #[serde(default)]
        reason: String,
    }
    let detail = serde_json::from_str::<Body>(body).ok().map(|b| b.error);
    let reason = detail
        .as_ref()
        .and_then(|d| d.errors.first())
        .map_or("", |r| r.reason.as_str());
    let other = || {
        let said = detail.as_ref().map_or("", |d| d.message.as_str());
        ApiError::Other(format!("Google answered with an error ({status}). {said}"))
    };
    match (status, reason) {
        (401, _) => (ApiError::SignIn, false),
        (404, _) => (ApiError::NotVisible, false),
        (429, _) | (403, "rateLimitExceeded" | "userRateLimitExceeded") => (other(), true),
        (403, "accessNotConfigured") => (
            ApiError::Other(
                "The Google Drive API isn't turned on for this Google project. Whoever made the setup file has to enable it in Google Cloud.".into(),
            ),
            false,
        ),
        (403, "insufficientPermissions" | "insufficientFilePermissions" | "forbidden") => {
            (ApiError::NotVisible, false)
        }
        (500.., _) => (other(), true),
        _ => (other(), false),
    }
}

#[derive(Clone)]
pub struct Api {
    client: reqwest::Client,
    token: Arc<str>,
}

impl Api {
    pub fn new(client: reqwest::Client, token: &str) -> Self {
        Self {
            client,
            token: token.into(),
        }
    }

    async fn get<T: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
        key: Option<(&str, &str)>,
    ) -> Result<T, ApiError> {
        let url = tauri::Url::parse_with_params(url, query)
            .map_err(|e| ApiError::Other(e.to_string()))?;
        let mut last = ApiError::Offline;
        for attempt in 0..TRIES {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400 << attempt)).await;
            }
            let mut request = self
                .client
                .get(url.clone())
                .bearer_auth(&self.token)
                .timeout(Duration::from_secs(60));
            if let Some((id, key)) = key {
                request = request.header("X-Goog-Drive-Resource-Keys", format!("{id}/{key}"));
            }
            let answer = match request.send().await {
                Ok(r) => {
                    let status = r.status().as_u16();
                    r.text().await.map(|body| (status, body))
                }
                Err(e) => Err(e),
            };
            let Ok((status, body)) = answer else {
                last = ApiError::Offline;
                continue;
            };
            if (200..300).contains(&status) {
                return serde_json::from_str(&body).map_err(|_| {
                    ApiError::Other("Google's answer couldn't be read. Try again.".into())
                });
            }
            let (error, again) = read_error(status, &body);
            if !again {
                return Err(error);
            }
            last = error;
        }
        Err(last)
    }

    async fn item(&self, id: &str, key: Option<&str>) -> Result<Raw, ApiError> {
        self.get(
            &format!("{FILES}/{id}"),
            &[("fields", FIELDS), ("supportsAllDrives", "true")],
            key.map(|k| (id, k)),
        )
        .await
    }

    /// The address of the account the token belongs to, for telling someone which one they used.
    pub async fn email(&self) -> Option<String> {
        #[derive(Deserialize)]
        struct About {
            user: User,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct User {
            email_address: String,
        }
        self.get::<About>(ABOUT, &[("fields", "user(emailAddress)")], None)
            .await
            .ok()
            .map(|a| a.user.email_address)
    }

    /// The shared folder itself, following a shortcut to one.
    pub async fn folder(&self, id: &str, key: Option<&str>) -> Result<Node, ApiError> {
        let mut raw = self.item(id, key).await?;
        if let Some(target) = raw.shortcut_details.take() {
            let to = target.target_id.ok_or(ApiError::NotVisible)?;
            raw = self
                .item(&to, target.target_resource_key.as_deref())
                .await?;
        }
        if raw.mime_type != FOLDER {
            return Err(ApiError::NotAFolder);
        }
        let mut node = node_from(&raw, None);
        if node.resource_key.is_none() {
            node.resource_key = key.map(String::from);
        }
        Ok(node)
    }

    /// Everything directly in a folder, with shortcuts followed.
    async fn children(&self, id: &str, key: Option<&str>) -> Result<Vec<Node>, ApiError> {
        let q = format!("'{id}' in parents and trashed=false");
        let fields = format!("nextPageToken,incompleteSearch,files({FIELDS})");
        let mut raws = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut query = vec![
                ("q", q.as_str()),
                ("fields", fields.as_str()),
                ("pageSize", "1000"),
                ("supportsAllDrives", "true"),
                ("includeItemsFromAllDrives", "true"),
            ];
            if let Some(token) = &page_token {
                query.push(("pageToken", token));
            }
            let page: Page = self.get(FILES, &query, key.map(|k| (id, k))).await?;
            if page.incomplete_search {
                // Going on would mean missing files without knowing it.
                return Err(ApiError::Other(
                    "Google sent an incomplete list of this folder. Try again in a few minutes."
                        .into(),
                ));
            }
            raws.extend(page.files);
            if raws.len() > MAX_ITEMS {
                return Err(ApiError::TooBig);
            }
            match page.next_page_token {
                Some(next) => page_token = Some(next),
                None => break,
            }
        }

        let mut nodes = Vec::with_capacity(raws.len());
        for raw in raws {
            let mut node = node_from(&raw, None);
            if raw.mime_type == SHORTCUT {
                let target = raw.shortcut_details.unwrap_or(Target {
                    target_id: None,
                    target_resource_key: None,
                });
                let followed = match &target.target_id {
                    Some(to) => self.item(to, target.target_resource_key.as_deref()).await,
                    None => Err(ApiError::NotVisible),
                };
                match followed {
                    // The shortcut's name and age, the target's contents.
                    Ok(to) if to.mime_type != SHORTCUT => {
                        let mut to = node_from(&to, None);
                        to.name = node.name;
                        to.created_ms = node.created_ms;
                        to.resource_key = to.resource_key.or(target.target_resource_key);
                        node = to;
                    }
                    Ok(_) | Err(ApiError::NotVisible) => node.kind = Kind::BrokenShortcut,
                    Err(e) => return Err(e),
                }
            }
            nodes.push(node);
        }
        Ok(nodes)
    }

    /// Everything below a folder. A folder always comes before its contents.
    pub async fn walk(&self, root: &Node, found: Arc<AtomicUsize>) -> Result<Vec<Node>, ApiError> {
        let turns = Arc::new(Semaphore::new(AT_ONCE));
        let mut nodes: Vec<Node> = Vec::new();
        /// Which node was read, and what's in it.
        type Read = (Option<usize>, Result<Vec<Node>, ApiError>);
        let mut reading: JoinSet<Read> = JoinSet::new();
        let read = |reading: &mut JoinSet<_>, at: Option<usize>, folder: &Node| {
            let (api, turns) = (self.clone(), Arc::clone(&turns));
            let (id, key) = (folder.id.clone(), folder.resource_key.clone());
            reading.spawn(async move {
                let _turn = turns.acquire_owned().await;
                (at, api.children(&id, key.as_deref()).await)
            });
        };
        read(&mut reading, None, root);

        while let Some(done) = reading.join_next().await {
            // Dropping the set on an error stops the other reads.
            let (parent, children) = done.map_err(|_| ApiError::Stopped)?;
            for mut child in children? {
                child.parent = parent;
                if child.kind == Kind::Folder {
                    // A shortcut to a folder this one is inside of would never end.
                    let mut above = parent;
                    let mut looped = child.id == root.id;
                    while let Some(i) = above.filter(|_| !looped) {
                        looped = nodes[i].id == child.id;
                        above = nodes[i].parent;
                    }
                    if looped {
                        child.kind = Kind::Loop;
                    } else {
                        read(&mut reading, Some(nodes.len()), &child);
                    }
                }
                nodes.push(child);
            }
            found.store(nodes.len(), Ordering::Relaxed);
            if nodes.len() > MAX_ITEMS {
                return Err(ApiError::TooBig);
            }
        }
        Ok(nodes)
    }
}

/// Exchanges a saved sign-in, or a request signed by the service account, for a token that
/// works for an hour. Returned to the caller only; never saved or logged.
pub async fn fetch_token(
    client: &reqwest::Client,
    form: &HashMap<&str, String>,
) -> Result<String, ApiError> {
    #[derive(Deserialize)]
    struct Answer {
        access_token: Option<String>,
        error: Option<String>,
    }
    let body = tauri::Url::parse_with_params("https://x.invalid", form)
        .map_err(|e| ApiError::Other(e.to_string()))?
        .query()
        .unwrap_or_default()
        .to_string();
    let answer = client
        .post("https://oauth2.googleapis.com/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(body)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|_| ApiError::Offline)?;
    let status = answer.status().as_u16();
    let text = answer.text().await.map_err(|_| ApiError::Offline)?;
    let answer: Answer = serde_json::from_str(&text).unwrap_or(Answer {
        access_token: None,
        error: None,
    });
    match (answer.access_token, answer.error.as_deref()) {
        (Some(token), _) => Ok(token),
        (None, Some("invalid_grant")) => Err(ApiError::SignIn),
        (None, Some("invalid_client" | "unauthorized_client" | "deleted_client")) => {
            Err(ApiError::Other(
                "Google doesn't recognise the client ID and secret in this setup. Ask whoever sent the setup file for a new one.".into(),
            ))
        }
        (None, _) if status >= 500 => Err(ApiError::Offline),
        (None, code) => Err(ApiError::Other(format!(
            "Google refused the sign-in ({}).",
            code.unwrap_or("no reason given")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_googles_times() {
        assert_eq!(millis(Some("1970-01-01T00:00:00.000Z")), 0);
        assert_eq!(millis(Some("2024-02-29T12:30:15.250Z")), 1_709_209_815_250);
        assert_eq!(millis(Some("2026-12-31T23:59:59Z")), 1_798_761_599_000);
        assert_eq!(millis(Some("nonsense")), 0);
        assert_eq!(millis(None), 0);
    }

    #[test]
    fn errors_say_what_they_mean() {
        let google = |code: u16, reason: &str| {
            read_error(
                code,
                &format!(r#"{{"error":{{"message":"m","errors":[{{"reason":"{reason}"}}]}}}}"#),
            )
        };
        assert_eq!(google(404, "notFound"), (ApiError::NotVisible, false));
        assert_eq!(google(401, "authError"), (ApiError::SignIn, false));
        assert!(google(403, "userRateLimitExceeded").1);
        assert!(google(503, "backendError").1);
        assert!(read_error(502, "<html>Bad gateway</html>").1);
        assert!(!google(400, "badRequest").1);
        assert!(
            matches!(google(403, "accessNotConfigured"), (ApiError::Other(m), false) if m.contains("turned on"))
        );
    }

    #[test]
    fn tells_files_from_google_docs() {
        let raw = |json: &str| kind_of(&serde_json::from_str::<Raw>(json).unwrap());
        assert_eq!(
            raw(r#"{"id":"a","mimeType":"application/vnd.google-apps.spreadsheet"}"#),
            Kind::Native("Google Sheet")
        );
        assert_eq!(
            raw(
                r#"{"id":"a","mimeType":"video/mp4","size":"53687091200","md5Checksum":"x","capabilities":{"canDownload":false}}"#
            ),
            Kind::File {
                size: 53_687_091_200,
                md5: Some("x".into()),
                can_download: false
            }
        );
    }
}
