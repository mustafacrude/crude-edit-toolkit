//! Downloads a shared Google Drive folder exactly as it is in Drive.
//! Design: docs/superpowers/specs/2026-12-31-drive-downloads-design.md
//!
//! A download is a job in the ordinary queue, but it runs here instead of as a tool's steps:
//! the queue deletes unfinished output when a job is cancelled, and a Drive download has to
//! keep every file that finished.

mod account;
mod api;
#[cfg(test)]
mod e2e;
mod link;
mod names;
mod rclone;
mod run;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;
use tokio::sync::watch;

use crate::jobs::{LogFile, Queue, Status};
use crate::settings::SettingsStore;
use crate::tools::Tool;
use account::{Account, Client, Setup, Store, Vault};
use rclone::{Log, Net, Rclone};
use run::{Env, Found, Options, Phase, Preview, Refusal, RefusalKind, Replace, View};

/// The queue's name for these jobs.
pub const MODULE: &str = "drive-folder";
/// How long what was read from Drive is good for. After that it's read again.
const FRESH: Duration = Duration::from_secs(10 * 60);
/// Finished downloads whose details are kept for the screen.
const VIEWS: usize = 20;

/// The folder on screen.
struct Last {
    scan: String,
    link: String,
    at: Instant,
    found: Arc<Found>,
    dest: String,
    dir: PathBuf,
    differs: Vec<Replace>,
}

pub struct Drive {
    store: Store,
    net: Net,
    hashes: Arc<run::Hashes>,
    last: Mutex<Option<Last>>,
    /// Folders already read for jobs that haven't started yet.
    ready: Mutex<HashMap<String, (Instant, Arc<Found>)>>,
    views: Mutex<Vec<View>>,
    scanning: Mutex<Option<watch::Sender<bool>>>,
    signing_in: Mutex<Option<watch::Sender<bool>>>,
    /// Held while rclone has the config open, so nothing else rewrites it.
    config: tokio::sync::Mutex<()>,
}

impl Drive {
    pub fn new(app: &AppHandle, data_dir: &Path) -> Self {
        Self {
            store: Store {
                config: data_dir.join("drive").join("rclone.conf"),
                vault: Vault::System(app.config().identifier.clone()),
            },
            net: Net::from_env(),
            hashes: Arc::default(),
            last: Mutex::default(),
            ready: Mutex::default(),
            views: Mutex::default(),
            scanning: Mutex::default(),
            signing_in: Mutex::default(),
            config: tokio::sync::Mutex::default(),
        }
    }

    fn env(&self, app: &AppHandle) -> Result<Env, String> {
        Ok(Env {
            exe: Tool::Rclone.path(app)?,
            store: self.store.clone(),
            net: self.net.clone(),
            hashes: Arc::clone(&self.hashes),
        })
    }

    fn remember(&self, view: &View) {
        let mut views = self.views.lock().unwrap();
        match views.iter_mut().find(|v| v.job == view.job) {
            Some(old) => *old = view.clone(),
            None => {
                if views.len() == VIEWS {
                    views.remove(0);
                }
                views.push(view.clone());
            }
        }
    }

    /// Changes the saved setup, unless a download is using it.
    async fn change(&self, change: impl FnOnce(&mut Account)) -> Result<AccountView, String> {
        let _config = self.config.try_lock().map_err(|_| IN_USE)?;
        let store = self.store.clone();
        let mut account = blocking(move || store.load()).await??;
        change(&mut account);
        let store = self.store.clone();
        let view = AccountView::of(&account);
        blocking(move || store.save(&account)).await??;
        *self.last.lock().unwrap() = None;
        Ok(view)
    }
}

const IN_USE: &str =
    "A Drive download or sign-in is still going. Wait for it to finish, or cancel it first.";

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())
}

/// What Settings shows. Never the values themselves.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountView {
    /// Private folders can be signed in to.
    client: bool,
    /// Public folders work without signing in.
    robot: bool,
    signed_in: bool,
}

impl AccountView {
    fn of(account: &Account) -> Self {
        Self {
            client: account.client.is_some(),
            robot: account.robot.is_some(),
            signed_in: account.token.is_some(),
        }
    }
}

#[tauri::command]
pub async fn drive_account(drive: State<'_, Drive>) -> Result<AccountView, String> {
    let store = drive.store.clone();
    blocking(move || store.load().map(|a| AccountView::of(&a))).await?
}

/// Picks a setup file (a teammate's, or one of Google's own) and adds what's in it.
#[tauri::command]
pub async fn drive_import_setup(
    app: AppHandle,
    drive: State<'_, Drive>,
) -> Result<Option<AccountView>, String> {
    let picked = blocking(move || {
        app.dialog()
            .file()
            .add_filter("Drive setup file", &["json"])
            .blocking_pick_file()
    })
    .await?;
    let Some(path) = picked.and_then(|f| f.into_path().ok()) else {
        return Ok(None);
    };
    // These files are a few KB; anything big is the wrong file.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        return Err("That file is too big to be a Drive setup file.".into());
    }
    let text = std::fs::read_to_string(&path).map_err(|_| "Couldn't read that file.")?;
    let setup = Setup::read(&text)?;
    drive.change(|account| account.merge(setup)).await.map(Some)
}

#[tauri::command]
pub async fn drive_set_client(
    drive: State<'_, Drive>,
    id: String,
    secret: String,
) -> Result<AccountView, String> {
    let client = Client::new(&id, &secret)?;
    drive
        .change(|account| {
            account.merge(Setup {
                client: Some(client),
                robot: None,
            });
        })
        .await
}

/// Saves the setup file for teammates. Returns where, or None if no place was picked.
#[tauri::command]
pub async fn drive_export_setup(
    app: AppHandle,
    drive: State<'_, Drive>,
) -> Result<Option<String>, String> {
    let store = drive.store.clone();
    let account = blocking(move || store.load()).await??;
    let setup = Setup {
        client: account.client,
        robot: account.robot,
    };
    if setup == Setup::default() {
        return Err("There's no setup on this computer to save yet.".into());
    }
    let picked = blocking(move || {
        app.dialog()
            .file()
            .set_file_name("Crude Toolkit Drive setup.json")
            .add_filter("Drive setup file", &["json"])
            .blocking_save_file()
    })
    .await?;
    let Some(path) = picked.and_then(|f| f.into_path().ok()) else {
        return Ok(None);
    };
    std::fs::write(&path, setup.write()).map_err(|e| format!("Couldn't save it: {e}"))?;
    Ok(Some(path.display().to_string()))
}

/// Opens Google's sign-in in the browser and waits for it.
#[tauri::command]
pub async fn drive_sign_in(app: AppHandle, drive: State<'_, Drive>) -> Result<AccountView, String> {
    let _config = drive.config.try_lock().map_err(|_| IN_USE)?;
    let env = drive.env(&app)?;
    let (stop, mut stopped) = watch::channel(false);
    *drive.signing_in.lock().unwrap() = Some(stop);
    let open = |url: &str| {
        // For trying the app against the stand-in for Google, which has no page to show.
        #[cfg(debug_assertions)]
        if let Ok(file) = std::env::var("CRUDE_TEST_BROWSER") {
            return std::fs::write(file, url).map_err(|e| e.to_string());
        }
        app.opener()
            .open_url(url, None::<&str>)
            .map_err(|_| "Couldn't open your browser.".to_string())
    };
    let result = sign_in(&env, open, &mut stopped).await;
    *drive.signing_in.lock().unwrap() = None;
    result.map(|a| AccountView::of(&a))
}

/// Signs in, leaving the saved setup as it was if that doesn't work out.
async fn sign_in(
    env: &Env,
    open: impl Fn(&str) -> Result<(), String>,
    stop: &mut watch::Receiver<bool>,
) -> Result<Account, String> {
    let before = env.store.load()?;
    let client = before
        .client
        .clone()
        .ok_or("This setup doesn't include Google sign-in. Import one that does.")?;
    let rclone = Rclone::start(
        &env.exe,
        &env.net,
        &env.store.config,
        &env.store.password()?,
        &Log::default(),
    )
    .await?;
    let result = account::sign_in(&rclone, &client, open, stop).await;
    rclone.stop().await;
    let mut after = env.store.load()?;
    if result.is_ok() && after.token.is_some() {
        // Only what belongs there: rclone also saves how the sign-in was asked for.
        after.robot = before.robot;
        after.client = before.client;
        env.store.save(&after)?;
        return Ok(after);
    }
    env.store.save(&before)?;
    Err(result
        .err()
        .unwrap_or_else(|| "Google didn't finish the sign-in. Try again.".into()))
}

#[tauri::command]
pub fn drive_cancel_sign_in(drive: State<Drive>) {
    if let Some(stop) = drive.signing_in.lock().unwrap().as_ref() {
        let _ = stop.send(true);
    }
}

/// Deletes the saved sign-in from this computer. The setup stays.
#[tauri::command]
pub async fn drive_sign_out(drive: State<'_, Drive>) -> Result<AccountView, String> {
    drive.change(|account| account.token = None).await
}

/// Reads the folder a link points at and compares it with what's in `dest`. Asking again for
/// the same link only repeats the comparison, unless `again` is set.
#[tauri::command]
pub async fn drive_scan(
    app: AppHandle,
    drive: State<'_, Drive>,
    link: String,
    dest: String,
    again: bool,
) -> Result<Preview, Refusal> {
    let parsed = link::parse(&link)?;
    if !Path::new(&dest).is_absolute() {
        return Err("Choose a folder to save to.".to_string().into());
    }
    let (stop, mut stopped) = watch::channel(false);
    if let Some(earlier) = drive.scanning.lock().unwrap().replace(stop) {
        let _ = earlier.send(true);
    }
    let known = {
        let last = drive.last.lock().unwrap();
        last.as_ref()
            .filter(|l| !again && l.link == link && l.at.elapsed() < FRESH)
            .map(|l| (l.at, Arc::clone(&l.found)))
    };

    let env = drive.env(&app)?;
    let flag = Arc::new(AtomicBool::new(false));
    let work = async {
        let (at, found) = match known {
            Some(known) => known,
            None => {
                let count = Arc::new(AtomicUsize::new(0));
                let reading = run::find(&env, &parsed, Arc::clone(&count));
                tokio::pin!(reading);
                let mut tick = tokio::time::interval(Duration::from_millis(300));
                let found = loop {
                    tokio::select! {
                        found = &mut reading => break found?,
                        _ = tick.tick() => {
                            let _ = app.emit("drive-scanning", count.load(Ordering::Relaxed));
                        }
                    }
                };
                (Instant::now(), Arc::new(found))
            }
        };
        let (f, h, s, d) = (
            Arc::clone(&found),
            Arc::clone(&env.hashes),
            Arc::clone(&flag),
            PathBuf::from(&dest),
        );
        let plan = blocking(move || run::plan(&f, &d, &h, &s)).await??;
        Ok::<_, Refusal>((at, found, plan))
    };
    let result = tokio::select! {
        r = work => r,
        _ = stopped.wait_for(|s| *s) => Err(Refusal { kind: RefusalKind::Stopped, message: "Stopped.".into() }),
    };
    flag.store(true, Ordering::Relaxed);
    let (at, found, plan) = result?;

    let scan = uuid::Uuid::new_v4().to_string();
    let preview = plan.preview(scan.clone(), &found);
    *drive.last.lock().unwrap() = Some(Last {
        scan,
        link,
        at,
        found,
        dest,
        dir: plan.dir,
        differs: plan.differs.into_iter().map(|(_, r)| r).collect(),
    });
    Ok(preview)
}

#[tauri::command]
pub fn drive_stop_scan(drive: State<Drive>) {
    if let Some(stop) = drive.scanning.lock().unwrap().take() {
        let _ = stop.send(true);
    }
}

/// Queues the download of the folder that was just read. `replace`: also fetch Drive's copy
/// of the local files that differ. Returns the job's ID.
#[tauri::command]
pub fn drive_start(
    drive: State<Drive>,
    queue: State<Arc<Queue>>,
    scan: String,
    replace: bool,
    parallel: u8,
) -> Result<String, String> {
    let last = drive.last.lock().unwrap();
    let last = last
        .as_ref()
        .filter(|l| l.scan == scan)
        .ok_or("The folder on screen is out of date. Check it again.")?;
    let options = Options {
        link: last.link.clone(),
        dest: last.dest.clone(),
        parallel,
        replace: if replace {
            last.differs.clone()
        } else {
            Vec::new()
        },
    };
    let options = serde_json::to_value(options).map_err(|e| e.to_string())?;
    let found = Arc::clone(&last.found);
    let at = last.at;
    queue.add_drive(
        last.found.root.name.clone(),
        last.link.clone(),
        options,
        last.dir.display().to_string(),
        |job| {
            drive.ready.lock().unwrap().insert(job.into(), (at, found));
        },
    )
}

/// The latest state of a download, for a screen that opens after it began.
#[tauri::command]
pub fn drive_view(drive: State<Drive>, job: String) -> Option<View> {
    drive
        .views
        .lock()
        .unwrap()
        .iter()
        .find(|v| v.job == job)
        .cloned()
}

/// Runs a queued Drive job. Returns how it ended and what to tell the person.
pub async fn run_job(
    app: &AppHandle,
    job: &str,
    options: serde_json::Value,
    log: LogFile,
    cancel: watch::Receiver<bool>,
) -> (Status, Option<String>) {
    let drive = app.state::<Drive>();
    let log = Log::to(log);
    let ready = drive.ready.lock().unwrap().remove(job);
    let ready = ready
        .filter(|(at, _)| at.elapsed() < FRESH)
        .map(|(_, found)| found);
    let begin = || -> Result<(Env, Options), String> {
        let options = serde_json::from_value(options)
            .map_err(|_| "This download can't be run again. Paste the link again.")?;
        Ok((drive.env(app)?, options))
    };
    let (env, options) = match begin() {
        Ok(ok) => ok,
        Err(e) => {
            log.add(&e);
            return (Status::Failed, Some(e));
        }
    };
    let limit = app.state::<SettingsStore>().get().speed_limit_mb;
    let queue = app.state::<Arc<Queue>>();
    let show = |view: &View| {
        drive.remember(view);
        let _ = app.emit("drive-updated", view);
        queue.report(job, |j| {
            j.progress = (view.bytes > 0).then(|| view.done_bytes as f64 / view.bytes as f64);
            j.speed = (view.speed > 0).then(|| format!("{}/s", run::size_text(view.speed)));
            j.eta_secs = view.eta_secs.map(|s| s as f64);
        });
    };
    let view = {
        let _config = drive.config.lock().await;
        run::download(&env, job, &options, ready, limit, &log, show, cancel).await
    };
    let (status, message) = ending(&view);
    if let Some(m) = &message {
        log.add(m);
    }
    (status, message)
}

/// The queue's one-line version of how a download went.
fn ending(view: &View) -> (Status, Option<String>) {
    let files = |n: usize| {
        if n == 1 {
            "1 file".to_string()
        } else {
            format!("{n} files")
        }
    };
    match view.phase {
        Phase::Cancelled => (Status::Cancelled, None),
        Phase::Finished if view.failed > 0 => (
            Status::Failed,
            Some(format!(
                "{} of {} couldn't be downloaded. Resume gets only what's missing.",
                view.failed,
                files(view.files)
            )),
        ),
        Phase::Finished => (
            Status::Done,
            (view.skipped > 0).then(|| {
                format!(
                    "Everything that can be downloaded is here. {} skipped; the log says which and why.",
                    if view.skipped == 1 { "1 item was".into() } else { format!("{} items were", view.skipped) }
                )
            }),
        ),
        _ => (
            Status::Failed,
            Some(view.error.clone().unwrap_or_else(|| "The download stopped.".into())),
        ),
    }
}
