//! Looking at a Drive folder, working out what's missing here, and downloading it.
//!
//! Every file is fetched by its Drive ID into the app's own scratch folder beside the
//! others, checked by rclone against Google's checksum, and only then moved to its place
//! with a move that refuses to replace anything. So a file that's already there is never
//! touched, even one that appears while the download runs.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;
use tokio::task::JoinSet;

use super::account::{Account, PRIVATE, PUBLIC, Store};
use super::api::{Api, ApiError, MAX_ITEMS};
use super::link::FolderLink;
pub use super::names::PARTS_DIR;
use super::names::{self, Kind, Local, Node, Placed, Renamed, Rules, State};
use super::rclone::{Log, Net, Rclone};
use crate::guard;

/// What has to stay free on the drive after the download.
const KEEP_FREE: u64 = 500 * 1024 * 1024;
const TICK: Duration = Duration::from_millis(500);
/// Speed is averaged over this.
const SPEED_WINDOW: Duration = Duration::from_secs(8);
const TRIES: u32 = 3;
/// Longest lists sent to the screen. The log always has everything.
const SHOWN: usize = 500;

/// Everything a scan or download needs from outside.
#[derive(Clone)]
pub struct Env {
    pub exe: PathBuf,
    pub store: Store,
    pub net: Net,
    pub hashes: Arc<Hashes>,
}

/// Why a folder couldn't be read, and what the screen should offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    pub kind: RefusalKind,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RefusalKind {
    /// There's no setup file on this computer yet.
    NeedsSetup,
    NeedsSignIn,
    /// Signed in, but this account can't see the folder.
    NoAccess,
    Stopped,
    Other,
}

impl Refusal {
    fn new(kind: RefusalKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl From<String> for Refusal {
    fn from(message: String) -> Self {
        Self::new(RefusalKind::Other, message)
    }
}

impl From<ApiError> for Refusal {
    fn from(e: ApiError) -> Self {
        use RefusalKind::*;
        match e {
            ApiError::SignIn => Self::new(
                NeedsSignIn,
                "Your Google sign-in has expired. Sign in again to go on.",
            ),
            ApiError::NotVisible => Self::new(
                NoAccess,
                "Part of this folder isn't shared with you, or was just removed.",
            ),
            ApiError::Offline => Self::new(
                Other,
                "Couldn't reach Google. Check your internet connection and try again.",
            ),
            ApiError::NotAFolder => Self::new(
                Other,
                "That's a link to a single file. Paste the link of the folder it's in instead.",
            ),
            ApiError::TooBig => Self::new(
                Other,
                format!(
                    "That folder has more than {MAX_ITEMS} things in it. Paste the link of a folder inside it instead."
                ),
            ),
            ApiError::Stopped => Self::new(Stopped, "Stopped."),
            ApiError::Other(m) => Self::new(Other, m),
        }
    }
}

/// A Drive folder and everything in it.
#[derive(Debug)]
pub struct Found {
    pub root: Node,
    pub nodes: Vec<Node>,
    /// The rclone remote that can see it.
    pub remote: &'static str,
}

/// Reads a folder: as the service account if it can see it, otherwise as the person signed in.
pub async fn find(env: &Env, link: &FolderLink, count: Arc<AtomicUsize>) -> Result<Found, Refusal> {
    use RefusalKind::*;
    let account = env.store.load()?;
    if account == Account::default() {
        return Err(Refusal::new(
            NeedsSetup,
            "Google Drive isn't set up on this computer yet. Import the setup file you were sent.",
        ));
    }
    let http = env.net.client()?;
    let key = link.resource_key.as_deref();

    // Why the service account didn't work, for when there's nobody to sign in as.
    let mut robot_failed = None;
    if let Some(robot) = &account.robot {
        let opened = match robot.token(&http).await {
            Ok(token) => {
                let api = Api::new(http.clone(), &token);
                api.folder(&link.id, key).await.map(|root| (api, root))
            }
            Err(ApiError::SignIn) => Err(ApiError::Other(
                "The service account in this setup no longer works. Ask for a new setup file, and check that this computer's date and time are right.".into(),
            )),
            Err(e) => Err(e),
        };
        match opened {
            Ok((api, root)) => {
                let nodes = api.walk(&root, count).await?;
                return Ok(Found {
                    root,
                    nodes,
                    remote: PUBLIC,
                });
            }
            Err(ApiError::NotVisible) => {}
            Err(e @ (ApiError::Offline | ApiError::NotAFolder)) => return Err(e.into()),
            Err(e) => robot_failed = Some(e),
        }
    }

    if account.token.is_none() {
        if let Some(e) = robot_failed {
            return Err(e.into());
        }
        return Err(if account.client.is_some() {
            Refusal::new(
                NeedsSignIn,
                "This folder is private. Sign in with a Google account it's shared with.",
            )
        } else {
            Refusal::new(
                NoAccess,
                "This folder is private, and this setup only covers public ones. Ask for the folder to be shared with \"Anyone with the link\", or for a setup file that includes sign-in.",
            )
        });
    }
    let api = Api::new(http.clone(), &account.token(&http).await?);
    let root = match api.folder(&link.id, key).await {
        Ok(root) => root,
        Err(ApiError::NotVisible) => {
            let who = match api.email().await {
                Some(email) => format!("You're signed in as {email}, and that account"),
                None => "The account you're signed in with".into(),
            };
            return Err(Refusal::new(
                NoAccess,
                format!(
                    "{who} can't open this folder, or the folder no longer exists. Ask its owner to share it with you, or sign in with another account."
                ),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let nodes = api.walk(&root, count).await?;
    Ok(Found {
        root,
        nodes,
        remote: PRIVATE,
    })
}

/// Checksums of local files, so a big file is only read once while the app is open.
#[derive(Default)]
pub struct Hashes(Mutex<HashMap<(PathBuf, u64, i64), String>>);

impl Hashes {
    fn of(&self, path: &Path, size: u64, modified_ms: i64, stop: &AtomicBool) -> Option<String> {
        use md5::{Digest, Md5};
        use std::io::Read;
        let key = (path.to_path_buf(), size, modified_ms);
        if let Some(known) = self.0.lock().unwrap().get(&key) {
            return Some(known.clone());
        }
        let mut file = std::fs::File::open(path).ok()?;
        let mut hash = Md5::new();
        let mut buffer = vec![0u8; 1024 * 1024];
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            match file.read(&mut buffer).ok()? {
                0 => break,
                n => hash.update(&buffer[..n]),
            }
        }
        let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        self.0.lock().unwrap().insert(key, hex.clone());
        Some(hex)
    }
}

/// What's at a path now.
fn look(path: &Path) -> Local {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => Local::File {
            size: m.len(),
            modified_ms: m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64),
        },
        Ok(_) => Local::InTheWay,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Local::Nothing
        }
        Err(_) => Local::InTheWay,
    }
}

/// Something worth telling the person about one item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    /// Its place in the folder.
    pub path: String,
    pub why: String,
}

/// A name that isn't the same here as in Drive.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NameChange {
    /// Its name in Drive.
    pub from: String,
    /// Its place here.
    pub to: String,
    pub why: Renamed,
}

/// A local file the person agreed to replace, as it was when they agreed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Replace {
    pub id: String,
    pub size: u64,
    pub modified_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct FileItem {
    id: String,
    /// Its name in Drive, and the folder there it's in. For [`Get::through_folder`].
    name: String,
    folder: (String, Option<String>),
    keyed: bool,
    only_one: bool,
    size: u64,
    /// Place below the folder, "/" between names.
    local: String,
    path: PathBuf,
}

/// What a download will do, decided before it starts.
#[derive(Debug, Default)]
pub struct Plan {
    /// The folder's place on this computer.
    pub dir: PathBuf,
    folders: Vec<PathBuf>,
    pub missing: Vec<FileItem>,
    pub differs: Vec<(FileItem, Replace)>,
    pub done: usize,
    pub files: usize,
    pub bytes: u64,
    pub skipped: Vec<Note>,
    pub renamed: Vec<NameChange>,
}

/// Compares the folder with what's on this computer. Reads local files, so not on the UI thread.
pub fn plan(
    found: &Found,
    dest: &Path,
    hashes: &Hashes,
    stop: &AtomicBool,
) -> Result<Plan, Refusal> {
    let placed = names::lay_out(&found.nodes, Rules::HERE);
    let dir = dest.join(names::allowed_name(&found.root.name, Rules::HERE));
    let on_disk = |p: &Placed| p.local.split('/').fold(dir.clone(), |d, name| d.join(name));
    // A duplicated or reserved root name can't be told apart by place alone, but the name can.
    let mut plan = Plan {
        dir: dir.clone(),
        ..Plan::default()
    };
    for (node, place) in found.nodes.iter().zip(&placed) {
        if stop.load(Ordering::Relaxed) {
            return Err(ApiError::Stopped.into());
        }
        let mut skip = |why: String| {
            plan.skipped.push(Note {
                path: place.local.clone(),
                why,
            })
        };
        let (size, md5) = match &node.kind {
            Kind::Native(what) => {
                skip(format!(
                    "{what}: it only exists in Google, so there's no file to download"
                ));
                continue;
            }
            Kind::BrokenShortcut => {
                skip("Shortcut to something that's gone or isn't shared with you".into());
                continue;
            }
            Kind::Loop => {
                skip("Shortcut to a folder it's already inside".into());
                continue;
            }
            Kind::File {
                size,
                can_download: false,
                ..
            } => {
                plan.files += 1;
                plan.bytes += size;
                skip(FailKind::Blocked.text().into());
                continue;
            }
            Kind::Folder => {
                plan.folders.push(on_disk(place));
                if let Some(why) = place.renamed {
                    plan.renamed.push(NameChange {
                        from: node.name.clone(),
                        to: place.local.clone(),
                        why,
                    });
                }
                continue;
            }
            Kind::File { size, md5, .. } => (*size, md5.as_deref()),
        };
        if let Some(why) = place.renamed {
            plan.renamed.push(NameChange {
                from: node.name.clone(),
                to: place.local.clone(),
                why,
            });
        }
        plan.files += 1;
        plan.bytes += size;
        let folder = node.parent.map_or(&found.root, |p| &found.nodes[p]);
        let path = on_disk(place);
        let item = FileItem {
            id: node.id.clone(),
            name: node.name.clone(),
            folder: (folder.id.clone(), folder.resource_key.clone()),
            keyed: node.resource_key.is_some(),
            only_one: place.only_one,
            size,
            local: place.local.clone(),
            path: path.clone(),
        };
        let local = look(&path);
        let ours = || match local {
            Local::File { size, modified_ms } => {
                hashes.of(&path, size, modified_ms.unwrap_or(0), stop)
            }
            _ => None,
        };
        match names::compare(size, node.modified_ms, md5, local, ours) {
            State::Missing => plan.missing.push(item),
            State::Done => plan.done += 1,
            State::Differs => {
                let Local::File { size, modified_ms } = local else {
                    unreachable!("only a file can differ")
                };
                let replace = Replace {
                    id: node.id.clone(),
                    size,
                    modified_ms,
                };
                plan.differs.push((item, replace));
            }
            State::InTheWay => plan.skipped.push(Note {
                path: place.local.clone(),
                why: "A folder with this name is in the way on this computer".into(),
            }),
        }
    }
    if stop.load(Ordering::Relaxed) {
        return Err(ApiError::Stopped.into());
    }
    Ok(plan)
}

/// What the screen shows before a download.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub scan: String,
    pub name: String,
    pub dir: String,
    pub public: bool,
    /// Everything in the folder that is a file.
    pub files: usize,
    pub bytes: u64,
    /// What's left to download, without the files that differ.
    pub missing: usize,
    pub missing_bytes: u64,
    pub done: usize,
    pub differs: usize,
    pub differs_bytes: u64,
    /// The first of them.
    pub differing: Vec<String>,
    pub skipped: usize,
    pub skips: Vec<Note>,
    pub renamed: usize,
    pub renames: Vec<NameChange>,
    /// Free where it will be saved, less what has to stay free. None: unknown.
    pub room: Option<u64>,
}

/// Free space where `dir` is, or will be once it's made.
fn free_at(dir: &Path) -> Option<u64> {
    dir.ancestors()
        .find(|d| d.is_dir())
        .and_then(guard::free_space)
}

impl Plan {
    pub fn preview(&self, scan: String, found: &Found) -> Preview {
        let first = |notes: &[Note]| notes.iter().take(SHOWN).cloned().collect();
        Preview {
            scan,
            name: found.root.name.clone(),
            dir: self.dir.display().to_string(),
            public: found.remote == PUBLIC,
            files: self.files,
            bytes: self.bytes,
            missing: self.missing.len(),
            missing_bytes: self.missing.iter().map(|f| f.size).sum(),
            done: self.done,
            differs: self.differs.len(),
            differs_bytes: self.differs.iter().map(|(f, _)| f.size).sum(),
            differing: self
                .differs
                .iter()
                .take(SHOWN)
                .map(|(f, _)| f.local.clone())
                .collect(),
            skipped: self.skipped.len(),
            skips: first(&self.skipped),
            renamed: self.renamed.len(),
            renames: self.renamed.iter().take(SHOWN).cloned().collect(),
            room: free_at(&self.dir).map(|f| f.saturating_sub(KEEP_FREE)),
        }
    }
}

/// What a download was started with. Kept with the job, so Retry and Resume can run it again.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Options {
    pub link: String,
    /// The folder the Drive folder goes in.
    pub dest: String,
    /// Files at once.
    pub parallel: u8,
    /// Local files the person agreed to replace.
    #[serde(default)]
    pub replace: Vec<Replace>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// Reading the folder and comparing it with what's here.
    Checking,
    Downloading,
    Finished,
    Cancelled,
    /// Couldn't go on; Resume picks up from here.
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Active {
    pub path: String,
    pub bytes: u64,
    pub size: u64,
}

/// A download as the screen shows it.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub job: String,
    pub phase: Phase,
    pub name: String,
    pub dir: String,
    /// Files to download this time, and how many are in place.
    pub files: usize,
    pub downloaded: usize,
    pub bytes: u64,
    pub done_bytes: u64,
    /// Bytes per second.
    pub speed: u64,
    pub eta_secs: Option<u64>,
    /// Nothing has arrived for a while: most likely the connection.
    pub waiting: bool,
    pub active: Vec<Active>,
    /// Here already before it started.
    pub already: usize,
    pub skipped: usize,
    pub skips: Vec<Note>,
    pub failed: usize,
    pub failures: Vec<Note>,
    /// Why it stopped early.
    pub error: Option<String>,
    /// The sign-in is the reason, so the screen offers it.
    pub needs_sign_in: bool,
}

impl View {
    pub fn new(job: &str) -> Self {
        Self {
            job: job.into(),
            phase: Phase::Checking,
            name: String::new(),
            dir: String::new(),
            files: 0,
            downloaded: 0,
            bytes: 0,
            done_bytes: 0,
            speed: 0,
            eta_secs: None,
            waiting: false,
            active: Vec::new(),
            already: 0,
            skipped: 0,
            skips: Vec::new(),
            failed: 0,
            failures: Vec::new(),
            error: None,
            needs_sign_in: false,
        }
    }

    fn fail(&mut self, path: &str, why: &str) {
        self.failed += 1;
        if self.failures.len() < SHOWN {
            self.failures.push(Note {
                path: path.into(),
                why: why.into(),
            });
        }
    }
}

/// Why one file couldn't be downloaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailKind {
    Quota,
    Blocked,
    Flagged,
    Gone,
    SignIn,
    DiskFull,
    Offline,
    Busy,
    Damaged,
    Denied,
    Appeared,
    Changed,
    InUse,
    /// rclone itself went away.
    Engine,
    Other,
}

impl FailKind {
    fn text(self) -> &'static str {
        match self {
            Self::Quota => {
                "Google has paused downloads of this file because it was downloaded too often. Try again later; it can take up to a day"
            }
            Self::Blocked => "The owner has turned off downloading for this file",
            Self::Flagged => "Google thinks this file is harmful and won't let it be downloaded",
            Self::Gone => "It isn't in Drive any more, or isn't shared with you",
            Self::SignIn => "Your Google sign-in has expired",
            Self::DiskFull => "The drive is full",
            Self::Offline => "The connection to Google was lost",
            Self::Busy => "Google is limiting how fast files can be downloaded",
            Self::Damaged => "It arrived damaged, so it was thrown away",
            Self::Denied => "The toolkit isn't allowed to write there",
            Self::Appeared => {
                "A file with this name appeared while it was downloading. Yours was left alone"
            }
            Self::Changed => {
                "Your copy changed after you chose to replace it, so it was left alone"
            }
            Self::InUse => {
                "Another app has your copy open. Close it (Premiere, a player) and retry"
            }
            Self::Engine => "rclone, the part that downloads, stopped",
            Self::Other => "It couldn't be downloaded. The log says why",
        }
    }

    /// Worth trying again by itself.
    fn passes(self) -> bool {
        matches!(
            self,
            Self::Offline | Self::Busy | Self::Damaged | Self::Other
        )
    }

    /// Every other file would fail the same way.
    fn ends_it(self) -> bool {
        matches!(
            self,
            Self::SignIn | Self::DiskFull | Self::Offline | Self::Engine
        )
    }
}

/// Reads rclone's own words for what went wrong.
fn read_failure(said: &str) -> FailKind {
    const SAYS: &[(FailKind, &[&str])] = &[
        (FailKind::Engine, &["rclone stopped unexpectedly"]),
        (
            FailKind::Quota,
            &["downloadQuotaExceeded", "download quota for this file"],
        ),
        (FailKind::Flagged, &["cannotDownloadAbusiveFile"]),
        (
            FailKind::Blocked,
            &["cannotDownloadFile", "cannot be downloaded by the user"],
        ),
        (
            FailKind::SignIn,
            &[
                "invalid_grant",
                "empty token",
                "Error 401",
                "authError",
                "Invalid Credentials",
            ],
        ),
        (
            FailKind::DiskFull,
            &[
                "no space left",
                "not enough space on the disk",
                "disk is full",
            ],
        ),
        (
            FailKind::Busy,
            &["ateLimitExceeded", "Error 429", "Error 50", "backendError"],
        ),
        (
            FailKind::Gone,
            &[
                "Error 404",
                "notFound",
                "object not found",
                "insufficientFilePermissions",
            ],
        ),
        (FailKind::Damaged, &["corrupted on transfer"]),
        (
            FailKind::Denied,
            &[
                "Access is denied",
                "ermission denied",
                "read-only file system",
            ],
        ),
        (
            FailKind::Offline,
            &[
                "dial tcp",
                "no such host",
                "connection reset",
                "forcibly closed",
                "timeout",
                "unexpected EOF",
                "EOF",
                "proxyconnect",
                "network is unreachable",
                "server misbehaving",
                "Bad Gateway",
                "connection refused",
                "broken pipe",
                "wsarecv",
                "wsasend",
                "connection lost",
            ],
        ),
    ];
    SAYS.iter()
        .find(|(_, words)| words.iter().any(|w| said.contains(w)))
        .map_or(FailKind::Other, |(kind, _)| *kind)
}

/// Moves a finished file into place. Fails rather than replace anything that's there.
fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
        // The long form, so places deeper than 260 characters work.
        let wide = |p: &Path| -> std::io::Result<Vec<u16>> {
            let full = std::path::absolute(p)?;
            let text = full.as_os_str().to_string_lossy().into_owned();
            let prefix = if text.starts_with(r"\\?\") {
                ""
            } else if text.starts_with(r"\\") {
                r"\\?\UNC"
            } else {
                r"\\?\"
            };
            let rest: Vec<u16> = full.as_os_str().encode_wide().collect();
            // "\\server\share" becomes "\\?\UNC\server\share".
            let rest = if prefix.ends_with("UNC") {
                &rest[1..]
            } else {
                &rest[..]
            };
            Ok(prefix
                .encode_utf16()
                .chain(rest.iter().copied())
                .chain([0])
                .collect())
        };
        let (from, to) = (wide(from)?, wide(to)?);
        // SAFETY: both are NUL-terminated and live through the call. No flags: never replace.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        let (a, b) = (c(from)?, c(to)?);
        // SAFETY: both are NUL-terminated and live through the call.
        if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        // Drives that can't refuse in one step (exFAT, some network drives).
        match error.raw_os_error() {
            Some(libc::ENOTSUP | libc::EINVAL) => move_onto_own(from, to),
            _ => Err(error),
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    move_onto_own(from, to)
}

/// [`move_new`] in two steps: takes the name with an empty file, which fails if anything has it,
/// then moves over that.
#[cfg(any(test, not(windows)))]
fn move_onto_own(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::File::create_new(to)?;
    std::fs::rename(from, to).inspect_err(|_| {
        let _ = std::fs::remove_file(to);
    })
}

/// Marks a file as downloaded, as a browser does, so the system warns before running a program
/// or a document with macros. Not for footage: it needs no warning, and on some drives a Mac
/// would put an extra file beside each. Best effort, as not every drive can keep the mark.
fn mark_from_internet(file: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Held open so it can't be deleted meanwhile (FILE_SHARE_READ | FILE_SHARE_WRITE):
        // writing the mark of a file that's gone would make a new, empty file.
        let Ok(held) = std::fs::File::options()
            .write(true)
            .share_mode(3)
            .open(file)
        else {
            return;
        };
        let date = held.metadata().and_then(|m| m.modified());
        let mut mark = file.as_os_str().to_owned();
        mark.push(":Zone.Identifier");
        let _ = std::fs::write(mark, "[ZoneTransfer]\r\nZoneId=3\r\n");
        // Writing the mark changes the file's date, which has to stay Drive's.
        if let Ok(date) = date {
            let _ = held.set_modified(date);
        }
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let now = UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
        let mark = format!("0081;{now:08x};Crude's Toolkit;");
        if let Ok(path) = std::ffi::CString::new(file.as_os_str().as_bytes()) {
            // SAFETY: the strings are NUL-terminated, and all of it lives through the call.
            unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    c"com.apple.quarantine".as_ptr(),
                    mark.as_ptr().cast(),
                    mark.len(),
                    0,
                    0,
                );
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = file;
}

/// Footage and photos the app itself can't open but that need no warning either.
fn is_footage(path: &Path) -> bool {
    const MORE: &[&str] = &[
        "mxf", "braw", "r3d", "crm", "ari", "arx", "mts", "m2ts", "mpg", "mpeg", "3gp", "insv",
        "lrv", "thm", "sidecar", "w64", "caf", "bwf", "arw", "cr2", "cr3", "nef", "dng", "raf",
        "rw2", "orf", "exr", "dpx", "gif",
    ];
    crate::safe_to_open(path)
        || path
            .extension()
            .is_some_and(|e| MORE.contains(&e.to_string_lossy().to_ascii_lowercase().as_str()))
}

/// Puts a finished file of `size` bytes where it belongs. `agreed`: the local file it may
/// replace.
fn put_in_place(
    part: &Path,
    size: u64,
    to: &Path,
    agreed: Option<&Replace>,
) -> Result<(), FailKind> {
    // Whatever happened to it since it was checked, only a whole file takes a place.
    if std::fs::metadata(part).map(|m| m.len()).ok() != Some(size) {
        return Err(FailKind::Damaged);
    }
    let failed = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::AlreadyExists => FailKind::Appeared,
        std::io::ErrorKind::StorageFull => FailKind::DiskFull,
        // Windows: open in another program.
        _ if e.raw_os_error() == Some(32) && cfg!(windows) => FailKind::InUse,
        std::io::ErrorKind::PermissionDenied if agreed.is_some() => FailKind::InUse,
        std::io::ErrorKind::PermissionDenied => FailKind::Denied,
        _ => FailKind::Other,
    };
    match (agreed, look(to)) {
        (_, Local::Nothing) | (None, _) => move_new(part, to).map_err(failed),
        (Some(agreed), Local::File { size, modified_ms })
            if (size, modified_ms) == (agreed.size, agreed.modified_ms) =>
        {
            std::fs::rename(part, to).map_err(failed)
        }
        (Some(_), _) => Err(FailKind::Changed),
    }
}

/// A file being fetched.
struct Get {
    item: FileItem,
    agreed: Option<Replace>,
    part: PathBuf,
    /// Its progress counter in rclone.
    group: String,
    tries: u32,
}

impl Get {
    /// Fetches the file into the scratch folder. rclone compares it with Google's checksum.
    async fn by_id(&self, rclone: &Rclone, remote: &str) -> Result<(), String> {
        rclone
            .call(
                "backend/command",
                json!({
                    "command": "copyid", "fs": format!("{remote}:"),
                    "arg": [self.item.id, self.part.display().to_string()],
                    "_group": self.group, "_config": config(),
                }),
            )
            .await
            .map(|_| ())
    }

    /// The other way, for old links that need a key: asking by ID alone doesn't send it, but
    /// asking for a name inside its folder does. Only when the name is the only one there.
    async fn through_folder(&self, rclone: &Rclone, remote: &str) -> Result<(), String> {
        let (id, key) = &self.item.folder;
        let mut from = json!({"_name": remote, "root_folder_id": id});
        if let Some(key) = key {
            from["resource_key"] = json!(key);
        }
        let dir = self.part.parent().unwrap_or(Path::new("."));
        rclone
            .call(
                "operations/copyfile",
                json!({
                    "srcFs": from, "srcRemote": names::rclone_name(&self.item.name),
                    "dstFs": dir.display().to_string(),
                    "dstRemote": self.part.file_name().unwrap_or_default().to_string_lossy(),
                    "_group": self.group, "_config": config(),
                }),
            )
            .await
            .map(|_| ())
    }

    async fn run(&self, rclone: &Rclone, remote: &str) -> Result<(), (FailKind, String)> {
        let _ = std::fs::remove_file(&self.part);
        // Look before spending an hour on it; put_in_place looks again at the end.
        if self.agreed.is_none() && look(&self.item.path) != Local::Nothing {
            return Err((FailKind::Appeared, String::new()));
        }
        let mut result = self.by_id(rclone, remote).await;
        if let Err(said) = &result
            && read_failure(said) == FailKind::Gone
            && self.item.only_one
            && (self.item.keyed || self.item.folder.1.is_some())
        {
            result = self.through_folder(rclone, remote).await;
        }
        result.map_err(|said| (read_failure(&said), said))?;
        let (part, size, to, agreed) = (
            self.part.clone(),
            self.item.size,
            self.item.path.clone(),
            self.agreed.clone(),
        );
        tokio::task::spawn_blocking(move || {
            if !is_footage(&to) {
                mark_from_internet(&part);
            }
            put_in_place(&part, size, &to, agreed.as_ref())
        })
        .await
        .unwrap_or(Err(FailKind::Other))
        .map_err(|kind| (kind, String::new()))
    }
}

/// rclone's settings for one file. It's written straight to the scratch name; the app does
/// the final move itself.
fn config() -> serde_json::Value {
    json!({ "Inplace": true, "IgnoreChecksum": false, "LowLevelRetries": 5 })
}

/// Runs a download to the end and says how it went. `show` gets every change; `log` everything worth keeping.
#[allow(clippy::too_many_arguments)]
pub async fn download(
    env: &Env,
    job: &str,
    options: &Options,
    ready: Option<Arc<Found>>,
    limit_mb: f64,
    log: &Log,
    show: impl Fn(&View),
    mut cancel: watch::Receiver<bool>,
) -> View {
    let mut view = View::new(job);
    show(&view);
    let work = steps(
        env,
        options,
        ready,
        limit_mb,
        log,
        &show,
        &mut view,
        cancel.clone(),
    );
    // Bound to a name so it's dropped, and rclone stopped with it, before the clean-up below.
    let ended = {
        tokio::pin!(work);
        tokio::select! {
            r = &mut work => r,
            _ = cancel.wait_for(|c| *c) => Err(Refusal::new(RefusalKind::Stopped, "Cancelled.")),
        }
    };
    if !view.dir.is_empty() {
        tidy(Path::new(&view.dir)).await;
    }
    view.active.clear();
    view.speed = 0;
    view.eta_secs = None;
    view.waiting = false;
    view.phase = match ended {
        Ok(()) => Phase::Finished,
        Err(r) if r.kind == RefusalKind::Stopped => Phase::Cancelled,
        Err(r) => {
            view.needs_sign_in = r.kind == RefusalKind::NeedsSignIn;
            view.error = Some(r.message);
            Phase::Stopped
        }
    };
    show(&view);
    view
}

/// Deletes the app's own unfinished pieces, and the scratch folder if nothing else is in it.
async fn tidy(dir: &Path) {
    let parts = dir.join(PARTS_DIR);
    // Windows can hold on to a file for a moment after the program writing it has gone.
    for _ in 0..20 {
        let mut left = false;
        for entry in std::fs::read_dir(&parts).into_iter().flatten().flatten() {
            if is_part(&entry.file_name().to_string_lossy()) {
                left |= std::fs::remove_file(entry.path()).is_err();
            }
        }
        if !left {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let _ = std::fs::remove_dir(&parts); // only works on an empty folder
}

/// One for each place a file goes: with a shortcut to it, the same file is fetched twice.
fn part_name(id: &str, local: &str) -> String {
    use md5::{Digest, Md5};
    let hex: String = Md5::digest(format!("{id}/{local}"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{hex}.part")
}

fn is_part(name: &str) -> bool {
    name.strip_suffix(".part")
        .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Stops rclone when dropped, however the download ends.
struct Running(Arc<Rclone>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill();
    }
}

#[allow(clippy::too_many_arguments)]
async fn steps(
    env: &Env,
    options: &Options,
    ready: Option<Arc<Found>>,
    limit_mb: f64,
    log: &Log,
    show: &impl Fn(&View),
    view: &mut View,
    cancel: watch::Receiver<bool>,
) -> Result<(), Refusal> {
    let account = env.store.load()?;
    log.hide(account.secrets());

    // 1. What's in Drive, and what's here.
    let found = match ready {
        Some(found) => found,
        None => {
            let link = super::link::parse(&options.link)?;
            Arc::new(find(env, &link, Arc::default()).await?)
        }
    };
    view.name = found.root.name.clone();
    show(view);
    let plan = {
        let stop = Arc::new(AtomicBool::new(false));
        let _stop = StopOnDrop(Arc::clone(&stop));
        let (found, hashes) = (Arc::clone(&found), Arc::clone(&env.hashes));
        let dest = PathBuf::from(&options.dest);
        tokio::task::spawn_blocking(move || plan(&found, &dest, &hashes, &stop))
            .await
            .map_err(|_| "Couldn't compare the folder with what's here.".to_string())??
    };

    let mut todo: VecDeque<(FileItem, Option<Replace>)> = VecDeque::new();
    todo.extend(plan.missing.into_iter().map(|f| (f, None)));
    view.already = plan.done;
    let mut skipped = plan.skipped;
    for (item, now) in plan.differs {
        if options.replace.contains(&now) {
            todo.push_back((item, Some(now)));
        } else {
            skipped.push(Note {
                path: item.local,
                why: "Your copy is different from Drive's, and was kept".into(),
            });
        }
    }
    view.dir = plan.dir.display().to_string();
    view.files = todo.len();
    view.bytes = todo.iter().map(|(f, _)| f.size).sum();
    view.skipped = skipped.len();
    view.skips = skipped.iter().take(SHOWN).cloned().collect();
    log.add(&format!(
        "{} files in Drive. {} to download ({}), {} already here, {} skipped.",
        plan.files,
        view.files,
        size_text(view.bytes),
        view.already,
        view.skipped
    ));
    for change in &plan.renamed {
        log.add(&format!(
            "Name changed: \"{}\" is saved as \"{}\"",
            change.from, change.to
        ));
    }
    for note in &skipped {
        log.add(&format!("Skipped: {} ({})", note.path, note.why));
    }

    // 2. Room for it.
    if let Some(free) = free_at(&plan.dir)
        && view.bytes.saturating_add(KEEP_FREE) > free
        && view.files > 0
    {
        return Err(format!(
            "This won't fit: it needs {} and there's {} free. Free up some space, or choose another drive.",
            size_text(view.bytes + KEEP_FREE),
            size_text(free)
        )
        .into());
    }

    // 3. The folders, empty ones too.
    std::fs::create_dir_all(&plan.dir)
        .map_err(|e| format!("Couldn't create {}: {}", plan.dir.display(), plain_io(&e)))?;
    for folder in &plan.folders {
        // If one can't be made, the files in it say so.
        if let Err(e) = std::fs::create_dir_all(folder) {
            log.add(&format!("Couldn't create {}: {e}", folder.display()));
        }
    }
    view.phase = Phase::Downloading;
    show(view);
    if todo.is_empty() {
        return Ok(());
    }

    // 4. The files.
    let parts = plan.dir.join(PARTS_DIR);
    std::fs::create_dir_all(&parts)
        .map_err(|e| format!("Couldn't create {}: {}", parts.display(), plain_io(&e)))?;
    let rclone = Arc::new(
        Rclone::start(
            &env.exe,
            &env.net,
            &env.store.config,
            &env.store.password()?,
            log,
        )
        .await?,
    );
    let _running = Running(Arc::clone(&rclone));
    if limit_mb > 0.0 {
        rclone
            .call("core/bwlimit", json!({"rate": format!("{limit_mb}M")}))
            .await?;
    }

    let at_once = usize::from(options.parallel.clamp(1, 16));
    /// A file that was fetched, or why it wasn't and what rclone said.
    type Fetched = (Get, Result<(), (FailKind, String)>);
    let mut running: JoinSet<Fetched> = JoinSet::new();
    let mut active: BTreeMap<String, Active> = BTreeMap::new();
    let mut waiting: VecDeque<(Instant, Get)> = VecDeque::new();
    let mut fatal: Option<FailKind> = None;
    let mut meter = Meter::new();
    let mut count = 0usize;
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        while fatal.is_none() && running.len() < at_once {
            let get = if waiting.front().is_some_and(|(at, _)| *at <= Instant::now()) {
                waiting.pop_front().map(|(_, get)| get)
            } else if let Some((item, agreed)) = todo.pop_front() {
                Some(Get {
                    part: parts.join(part_name(&item.id, &item.local)),
                    group: String::new(),
                    item,
                    agreed,
                    tries: 0,
                })
            } else {
                None
            };
            let Some(mut get) = get else { break };
            // Other programs use the drive too, so check again before each file.
            if guard::free_space(&parts)
                .is_some_and(|free| free < get.item.size.saturating_add(KEEP_FREE / 2))
            {
                log.add(&format!("Not enough room left for {}", get.item.local));
                view.fail(&get.item.local, FailKind::DiskFull.text());
                fatal = Some(FailKind::DiskFull);
                break;
            }
            get.tries += 1;
            count += 1;
            get.group = format!("file-{count}");
            active.insert(
                get.group.clone(),
                Active {
                    path: get.item.local.clone(),
                    bytes: 0,
                    size: get.item.size,
                },
            );
            let (rclone, remote) = (Arc::clone(&rclone), found.remote);
            running.spawn(async move {
                let result = get.run(&rclone, remote).await;
                (get, result)
            });
        }
        if running.is_empty() && (fatal.is_some() || (todo.is_empty() && waiting.is_empty())) {
            break;
        }

        tokio::select! {
            Some(done) = running.join_next() => {
                let Ok((get, result)) = done else { continue };
                active.remove(&get.group);
                match result {
                    Ok(()) => {
                        view.downloaded += 1;
                        view.done_bytes += get.item.size;
                        meter.finished(get.item.size);
                    }
                    Err((kind, said)) => {
                        if !said.is_empty() {
                            log.add(&format!("{}: {said}", get.item.local));
                        }
                        if kind.passes() && get.tries < TRIES && fatal.is_none() {
                            let wait = Duration::from_secs(2 * u64::from(get.tries));
                            waiting.push_back((Instant::now() + wait, get));
                        } else {
                            log.add(&format!("Failed: {} ({})", get.item.local, kind.text()));
                            view.fail(&get.item.local, kind.text());
                            if kind.ends_it() {
                                fatal = fatal.or(Some(kind));
                            }
                        }
                    }
                }
            }
            _ = tick.tick() => {
                for (group, file) in &mut active {
                    if let Ok(stats) = rclone.call("core/stats", json!({"group": group, "short": true})).await {
                        // A piece that's fetched twice counts twice, so never past the end.
                        file.bytes = stats["bytes"].as_u64().unwrap_or(0).min(file.size);
                    }
                }
            }
        }

        let partly: u64 = active.values().map(|a| a.bytes).sum();
        let arrived = meter.add(view.done_bytes + partly);
        view.speed = arrived;
        // Once all of a file is here rclone reads it back to check it, which is quiet too.
        view.waiting = meter.quiet() && active.values().any(|a| a.bytes < a.size);
        view.eta_secs =
            (arrived > 0).then(|| view.bytes.saturating_sub(view.done_bytes + partly) / arrived);
        view.active = active.values().cloned().collect();
        let mut shown = view.clone();
        shown.done_bytes += partly;
        show(&shown);
        if *cancel.borrow() {
            return Err(Refusal::new(RefusalKind::Stopped, "Cancelled."));
        }
    }

    let left = todo.len() + waiting.len();
    match fatal {
        None => Ok(()),
        Some(kind) => {
            if left > 0 {
                log.add(&format!("Stopped with {left} more files to go."));
            }
            Err(match kind {
                FailKind::SignIn => ApiError::SignIn.into(),
                FailKind::Offline => "The connection to Google was lost. Files that finished are safe. Check your internet, then choose Resume.".to_string().into(),
                FailKind::DiskFull => "The drive is full. Files that finished are safe. Free up some space, then choose Resume.".to_string().into(),
                _ => "rclone, the part that downloads, stopped unexpectedly. Files that finished are safe. Choose Resume to go on.".to_string().into(),
            })
        }
    }
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn plain_io(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "the toolkit isn't allowed to write there.",
        std::io::ErrorKind::NotFound => "that drive isn't connected.",
        std::io::ErrorKind::StorageFull => "the drive is full.",
        _ => "something with that name is in the way, or the drive can't be written to.",
    }
}

pub fn size_text(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let gb = bytes as f64 / GB;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", (gb * 1024.0).ceil())
    }
}

/// Speed over the last few seconds.
struct Meter {
    seen: VecDeque<(Instant, u64)>,
    last_growth: Instant,
    highest: u64,
}

impl Meter {
    fn new() -> Self {
        Self {
            seen: VecDeque::new(),
            last_growth: Instant::now(),
            highest: 0,
        }
    }

    fn finished(&mut self, size: u64) {
        if size > 0 {
            self.last_growth = Instant::now();
        }
    }

    /// Notes the total so far; returns bytes per second.
    fn add(&mut self, total: u64) -> u64 {
        let now = Instant::now();
        if total > self.highest {
            self.highest = total;
            self.last_growth = now;
        }
        self.seen.push_back((now, total));
        while self.seen.len() > 2 && now.duration_since(self.seen[0].0) > SPEED_WINDOW {
            self.seen.pop_front();
        }
        let (then, before) = self.seen[0];
        let secs = now.duration_since(then).as_secs_f64();
        if secs < 0.4 {
            return 0;
        }
        (total.saturating_sub(before) as f64 / secs) as u64
    }

    fn quiet(&self) -> bool {
        self.last_growth.elapsed() > Duration::from_secs(10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("crude-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn moving_in_two_steps_never_replaces_either() {
        let dir = scratch();
        let (part, to) = (dir.join("a.part"), dir.join("a.mp4"));
        std::fs::write(&part, "from drive").unwrap();
        std::fs::write(&to, "mine").unwrap();
        let refused = move_onto_own(&part, &to).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "mine");
        std::fs::remove_file(&to).unwrap();
        move_onto_own(&part, &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "from drive");
        assert!(!part.exists());
        // If the move fails, the name is given back.
        let gone = dir.join("b.mp4");
        assert!(move_onto_own(&part, &gone).is_err());
        assert!(!gone.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_piece_thrown_away_meanwhile_leaves_nothing_behind() {
        let dir = scratch();
        let (part, to) = (dir.join("a.part"), dir.join("a.exe"));
        // Cancelled just before the mark was written.
        mark_from_internet(&part);
        assert!(!part.exists(), "marking it made an empty file");
        // Not even an agreed replacement goes ahead with less than the whole file.
        std::fs::write(&to, "mine").unwrap();
        let Local::File { size, modified_ms } = look(&to) else {
            panic!()
        };
        let agreed = Replace {
            id: "x".into(),
            size,
            modified_ms,
        };
        assert!(put_in_place(&part, 10, &to, Some(&agreed)).is_err());
        std::fs::write(&part, "").unwrap();
        assert!(put_in_place(&part, 10, &to, Some(&agreed)).is_err());
        assert!(put_in_place(&part, 10, &dir.join("new.exe"), None).is_err());
        assert!(!dir.join("new.exe").exists());
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_finished_file_never_replaces_one() {
        let dir = scratch();
        let (part, to) = (dir.join("a.part"), dir.join("a.mp4"));
        std::fs::write(&part, "from drive").unwrap();
        std::fs::write(&to, "mine").unwrap();
        assert_eq!(put_in_place(&part, 10, &to, None), Err(FailKind::Appeared));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "mine");
        // Agreed to, but it has changed since.
        let Local::File { size, modified_ms } = look(&to) else {
            panic!()
        };
        let agreed = Replace {
            id: "x".into(),
            size,
            modified_ms,
        };
        let stale = Replace {
            size: size + 1,
            ..agreed.clone()
        };
        assert_eq!(
            put_in_place(&part, 10, &to, Some(&stale)),
            Err(FailKind::Changed)
        );
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "mine");
        // Agreed to, and still the same.
        assert_eq!(put_in_place(&part, 10, &to, Some(&agreed)), Ok(()));
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "from drive");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn deep_places_work() {
        let dir = scratch();
        let deep = (0..12).fold(dir.clone(), |d, _| {
            d.join("a folder with quite a long name")
        });
        std::fs::create_dir_all(&deep).unwrap();
        let part = dir.join("a.part");
        std::fs::write(&part, "x").unwrap();
        assert_eq!(
            put_in_place(&part, 1, &deep.join("Cam\u{ff1a} A.mp4"), None),
            Ok(())
        );
        assert!(deep.join("Cam\u{ff1a} A.mp4").is_file());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tidying_only_takes_our_own_pieces() {
        let dir = scratch();
        let parts = dir.join(PARTS_DIR);
        std::fs::create_dir_all(&parts).unwrap();
        std::fs::write(parts.join(part_name("1AbC", "a.mp4")), "x").unwrap();
        std::fs::write(parts.join("holiday.part"), "x").unwrap();
        tidy(&dir).await;
        assert!(!parts.join(part_name("1AbC", "a.mp4")).exists());
        assert!(parts.join("holiday.part").exists());
        std::fs::remove_file(parts.join("holiday.part")).unwrap();
        tidy(&dir).await;
        assert!(!parts.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_what_rclone_says() {
        for (said, kind) in [
            (
                "copy failed: googleapi: Error 403: The download quota for this file has been exceeded., downloadQuotaExceeded",
                FailKind::Quota,
            ),
            (
                "googleapi: Error 403: This file cannot be downloaded by the user., cannotDownloadFile",
                FailKind::Blocked,
            ),
            (
                "couldn't find id: googleapi: Error 404: File not found: x., notFound",
                FailKind::Gone,
            ),
            (
                "couldn't fetch token: invalid_grant: maybe token expired?",
                FailKind::SignIn,
            ),
            (
                "write x: There is not enough space on the disk.",
                FailKind::DiskFull,
            ),
            (
                "Get \"https://www.googleapis.com/\": dial tcp: lookup www.googleapis.com: no such host",
                FailKind::Offline,
            ),
            (
                "googleapi: Error 403: User Rate Limit Exceeded, userRateLimitExceeded",
                FailKind::Busy,
            ),
            (
                "corrupted on transfer: md5 hashes differ",
                FailKind::Damaged,
            ),
            ("something new", FailKind::Other),
        ] {
            assert_eq!(read_failure(said), kind, "{said}");
        }
    }

    #[test]
    fn a_plan_says_what_is_missing_and_what_differs() {
        let dest = scratch();
        let file = |id: &str, name: &str, parent, content: &str| {
            use md5::{Digest, Md5};
            Node {
                id: id.into(),
                name: name.into(),
                parent,
                kind: Kind::File {
                    size: content.len() as u64,
                    md5: Some(
                        Md5::digest(content)
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect(),
                    ),
                    can_download: name != "locked.mp4",
                },
                created_ms: 0,
                modified_ms: 1_000_000,
                resource_key: None,
            }
        };
        let folder = |id: &str, name: &str| Node {
            kind: Kind::Folder,
            ..file(id, name, None, "")
        };
        let found = Found {
            root: folder("root", "Shoot: 1"),
            nodes: vec![
                folder("d", "Day 1"),
                file("a", "have.mp4", Some(0), "same"),
                file("b", "edited.mp4", Some(0), "drive"),
                file("c", "new.mp4", Some(0), "12345"),
                file("e", "locked.mp4", None, "123"),
                folder("empty", "Empty"),
            ],
            remote: PUBLIC,
        };
        let name = names::allowed_name("Shoot: 1", Rules::HERE);
        let day = dest.join(&name).join("Day 1");
        std::fs::create_dir_all(&day).unwrap();
        // Another date but the same contents, and the same size but other contents.
        std::fs::write(day.join("have.mp4"), "same").unwrap();
        std::fs::write(day.join("edited.mp4"), "EDITS").unwrap();
        let plan = plan(&found, &dest, &Hashes::default(), &AtomicBool::new(false)).unwrap();
        assert_eq!(plan.done, 1);
        assert_eq!(plan.differs.len(), 1);
        assert_eq!(plan.differs[0].0.local, "Day 1/edited.mp4");
        assert_eq!(plan.missing.len(), 1);
        assert_eq!(plan.missing[0].local, "Day 1/new.mp4");
        assert_eq!(plan.skipped.len(), 1);
        assert_eq!((plan.files, plan.folders.len()), (4, 2));
        let preview = plan.preview("s".into(), &found);
        assert_eq!((preview.missing_bytes, preview.bytes), (5, 17));
        assert!(preview.room.is_some());
        let _ = std::fs::remove_dir_all(dest);
    }
}
