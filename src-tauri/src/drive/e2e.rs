//! Whole downloads with the real rclone, against a stand-in for Google on this computer
//! (tests/drive/). They need node, openssl and the fetched tools, so they're run on request:
//!
//!     npm run test:drive

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use super::account::{Account, Client, Setup, Store, Vault};
use super::link::{self, FolderLink};
use super::rclone::{Log, Net};
use super::run::{self, Env, Found, Options, PARTS_DIR, Phase, Plan, RefusalKind, Replace, View};
use crate::jobs::LogFile;

const FOLDER: &str = "application/vnd.google-apps.folder";
const SHORTCUT: &str = "application/vnd.google-apps.shortcut";
const DOC: &str = "application/vnd.google-apps.document";
const TOKEN: &str = r#"{"access_token":"old","token_type":"Bearer","refresh_token":"refresh-secret","expiry":"2020-01-01T00:00:00Z"}"#;

/// The stand-in, and a computer with the toolkit set up on it.
struct World {
    google: Child,
    to: ChildStdin,
    from: BufReader<ChildStdout>,
    dir: PathBuf,
    env: Env,
}

impl World {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let exe = std::fs::read_dir(root.join("binaries"))
            .expect("run `npm run tools` first")
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("rclone-")
            })
            .expect("rclone in binaries");
        let dir = std::env::temp_dir().join(format!("crude-drive-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("out")).unwrap();
        let mut google = Command::new("node")
            .arg(root.parent().unwrap().join("tests/drive/serve.mjs"))
            .arg(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("node");
        let to = google.stdin.take().unwrap();
        let mut from = BufReader::new(google.stdout.take().unwrap());
        let mut line = String::new();
        from.read_line(&mut line).unwrap();
        let hello: Value = serde_json::from_str(&line).expect("the stand-in for Google starts");
        let env = Env {
            exe,
            store: Store {
                config: dir.join("drive").join("rclone.conf"),
                vault: Vault::Fixed("the config password".into()),
            },
            net: Net {
                proxy: Some(hello["proxy"].as_str().unwrap().into()),
                ca: Some(hello["ca"].as_str().unwrap().into()),
            },
            hashes: Arc::default(),
        };
        let mut account = Account::default();
        account.merge(Setup::read(&hello["robot"].to_string()).unwrap());
        account.merge(Setup {
            client: Some(
                Client::new("1-test.apps.googleusercontent.com", "GOCSPX-client-secret").unwrap(),
            ),
            robot: None,
        });
        env.store.save(&account).unwrap();
        Self {
            google,
            to,
            from,
            dir,
            env,
        }
    }

    fn tell(&mut self, command: Value) -> Value {
        writeln!(self.to, "{command}").unwrap();
        let mut line = String::new();
        self.from.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn folder(&mut self, id: &str, name: &str, parent: &str) {
        self.tell(json!({"add": {"id": id, "name": name, "parent": parent, "mimeType": FOLDER}}));
    }

    fn file(&mut self, id: &str, name: &str, parent: &str, content: &str) {
        self.tell(json!({"add": {"id": id, "name": name, "parent": parent, "content": content}}));
    }

    /// The top folder, shared with anyone or not.
    fn shoot(&mut self, public: bool) {
        self.tell(json!({"add": {"id": "ROOT-FOLDER", "name": "Shoot", "mimeType": FOLDER, "public": public}}));
    }

    fn sign_in(&self) {
        let mut account = self.env.store.load().unwrap();
        account.token = Some(TOKEN.into());
        self.env.store.save(&account).unwrap();
    }

    fn requests(&mut self) -> Vec<Value> {
        self.tell(json!({"requests": true}))
            .as_array()
            .unwrap()
            .clone()
    }

    /// IDs of files whose contents were asked for.
    fn fetched(&mut self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .requests()
            .iter()
            .filter(|r| r["kind"] == "media")
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn out(&self) -> PathBuf {
        self.dir.join("out").join("Shoot")
    }

    /// Every file under the downloaded folder, with "/" between names. Folders end in "/".
    fn tree(&self) -> Vec<String> {
        fn walk(dir: &Path, below: &str, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = format!("{below}{}", e.file_name().to_string_lossy());
                if e.path().is_dir() {
                    out.push(format!("{name}/"));
                    walk(&e.path(), &format!("{name}/"), out);
                } else {
                    out.push(name);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.out(), "", &mut out);
        out.sort();
        out
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.out().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    fn link(&self) -> FolderLink {
        link::parse(&self.url()).unwrap()
    }

    fn url(&self) -> String {
        "https://drive.google.com/drive/folders/ROOT-FOLDER?usp=sharing".into()
    }

    async fn find(&self) -> Found {
        run::find(&self.env, &self.link(), Arc::default())
            .await
            .unwrap_or_else(|e| panic!("{}", e.message))
    }

    async fn plan(&self) -> Plan {
        let found = self.find().await;
        run::plan(
            &found,
            &self.dir.join("out"),
            &self.env.hashes,
            &Default::default(),
        )
        .unwrap_or_else(|e| panic!("{}", e.message))
    }

    async fn download(&self, replace: Vec<Replace>) -> View {
        let (_keep, cancel) = watch::channel(false);
        self.download_until(replace, |_| {}, cancel).await
    }

    async fn download_until(
        &self,
        replace: Vec<Replace>,
        show: impl Fn(&View),
        cancel: watch::Receiver<bool>,
    ) -> View {
        let options = Options {
            link: self.url(),
            dest: self.dir.join("out").display().to_string(),
            parallel: 4,
            replace,
        };
        let log = Log::to(LogFile::create(&self.dir.join("job.log")));
        run::download(&self.env, "job", &options, None, 0.0, &log, show, cancel).await
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("job.log")).unwrap()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.google.kill();
        let _ = self.google.wait();
        if std::thread::panicking() {
            eprintln!(
                "--- job.log\n{}",
                std::fs::read_to_string(self.dir.join("job.log")).unwrap_or_default()
            );
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A folder with one of everything that goes wrong elsewhere.
fn awkward(w: &mut World, public: bool) {
    w.shoot(public);
    w.file("plain", "a [1].mp4", "ROOT-FOLDER", "plain");
    w.file("colon", "Take: 1?.mp4", "ROOT-FOLDER", "colon");
    w.file("wide", "wide\u{ff1a}name.mp4", "ROOT-FOLDER", "wide");
    w.file("dup-b", "dup.mp4", "ROOT-FOLDER", "second one");
    w.file("dup-a", "dup.mp4", "ROOT-FOLDER", "first");
    w.file("nothing", "empty file.txt", "ROOT-FOLDER", "");
    w.folder("day-a", "Day", "ROOT-FOLDER");
    w.folder("day-b", "Day", "ROOT-FOLDER");
    w.file("one", "clip.mp4", "day-a", "day one");
    w.file("two", "clip.mp4", "day-b", "day two");
    w.folder("cam", "Cam: A", "day-b");
    w.file("deep", "x.mp4", "cam", "deep");
    w.folder("empty", "Empty", "ROOT-FOLDER");
    w.tell(
        json!({"add": {"id": "doc", "name": "Notes", "parent": "ROOT-FOLDER", "mimeType": DOC}}),
    );
    w.tell(json!({"add": {"id": "locked", "name": "locked.mp4", "parent": "ROOT-FOLDER", "content": "x", "canDownload": false}}));
    w.tell(json!({"add": {"id": "gone", "name": "gone.mp4", "parent": "ROOT-FOLDER", "mimeType": SHORTCUT, "target": "nowhere"}}));
    w.tell(json!({"add": {"id": "loop", "name": "loop", "parent": "day-a", "mimeType": SHORTCUT, "target": "ROOT-FOLDER"}}));
    w.tell(json!({"add": {"id": "elsewhere", "name": "music.wav", "mimeType": "audio/wav", "content": "la la", "public": public}}));
    w.tell(json!({"add": {"id": "cut", "name": "theme.wav", "parent": "ROOT-FOLDER", "mimeType": SHORTCUT, "target": "elsewhere"}}));
    // Small pages, so more than one is always needed.
    w.tell(json!({"set": {"pageSize": 3}}));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_public_folder_arrives_whole_without_signing_in() {
    let mut w = World::new();
    awkward(&mut w, true);
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.failed, view.downloaded),
        (Phase::Finished, 0, 10),
        "{view:?}"
    );
    let expected: &[&str] = if cfg!(windows) {
        &[
            "Day (2)/",
            "Day (2)/Cam\u{ff1a} A/",
            "Day (2)/Cam\u{ff1a} A/x.mp4",
            "Day (2)/clip.mp4",
            "Day/",
            "Day/clip.mp4",
            "Empty/",
            "Take\u{ff1a} 1\u{ff1f}.mp4",
            "a [1].mp4",
            "dup (2).mp4",
            "dup.mp4",
            "empty file.txt",
            "theme.wav",
            "wide\u{ff1a}name.mp4",
        ]
    } else {
        &[
            "Day (2)/",
            "Day (2)/Cam: A/",
            "Day (2)/Cam: A/x.mp4",
            "Day (2)/clip.mp4",
            "Day/",
            "Day/clip.mp4",
            "Empty/",
            "Take: 1?.mp4",
            "a [1].mp4",
            "dup (2).mp4",
            "dup.mp4",
            "empty file.txt",
            "theme.wav",
            "wide\u{ff1a}name.mp4",
        ]
    };
    let mut expected: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
    expected.sort();
    assert_eq!(w.tree(), expected);
    // The right contents under the right names.
    assert_eq!(
        (w.read("dup.mp4"), w.read("dup (2).mp4")),
        ("first".into(), "second one".into())
    );
    assert_eq!(
        (w.read("Day/clip.mp4"), w.read("Day (2)/clip.mp4")),
        ("day one".into(), "day two".into())
    );
    assert_eq!(w.read("theme.wav"), "la la");
    // Drive's dates come along.
    let modified = std::fs::metadata(w.out().join("dup.mp4"))
        .unwrap()
        .modified()
        .unwrap();
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(secs, 1_796_119_200, "2026-12-01T10:00:00Z");
    // Everything left out is named.
    let mut skipped: Vec<&str> = view.skips.iter().map(|n| n.path.as_str()).collect();
    skipped.sort();
    assert_eq!(skipped, ["Day/loop", "Notes", "gone.mp4", "locked.mp4"]);

    let requests = w.requests();
    assert!(
        requests.iter().all(|r| r["kind"] != "WRITE"),
        "only ever reads"
    );
    assert!(
        requests
            .iter()
            .all(|r| r["who"].is_null() || r["who"] == "robot-token")
    );
    let log = w.log();
    for secret in [
        "GOCSPX",
        "robot-token",
        "PRIVATE KEY",
        "the config password",
        "gserviceaccount",
    ] {
        assert!(!log.contains(secret), "{secret} is in the log:\n{log}");
    }
    assert!(log.contains("Skipped: Notes"));

    // Again: nothing is fetched twice.
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.files, view.already),
        (Phase::Finished, 0, 10)
    );
    assert_eq!(w.fetched(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_private_folder_needs_a_sign_in() {
    let mut w = World::new();
    w.shoot(false);
    w.file("a", "a.mp4", "ROOT-FOLDER", "private");
    let refused = run::find(&w.env, &w.link(), Arc::default())
        .await
        .unwrap_err();
    assert_eq!(refused.kind, RefusalKind::NeedsSignIn);

    w.sign_in();
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.downloaded),
        (Phase::Finished, 1),
        "{view:?}"
    );
    assert_eq!(w.read("a.mp4"), "private");
    assert!(!w.log().contains("refresh-secret"));

    // The sign-in runs out.
    w.tell(json!({"set": {"signInExpired": true}}));
    let refused = run::find(&w.env, &w.link(), Arc::default())
        .await
        .unwrap_err();
    assert_eq!(refused.kind, RefusalKind::NeedsSignIn);
    assert!(refused.message.contains("expired"));

    // Signed in, but not allowed in: says which account.
    w.tell(json!({"set": {"signInExpired": false}}));
    let other = link::parse("https://drive.google.com/drive/folders/NOT-THERE-AT-ALL").unwrap();
    let refused = run::find(&w.env, &other, Arc::default()).await.unwrap_err();
    assert_eq!(refused.kind, RefusalKind::NoAccess);
    assert!(
        refused.message.contains("editor@example.com"),
        "{}",
        refused.message
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn cancel_keeps_what_finished_and_resume_gets_the_rest() {
    let mut w = World::new();
    w.shoot(true);
    w.file("small", "small.mp4", "ROOT-FOLDER", "small");
    let big = "0123456789abcdef".repeat(128 * 1024); // 2 MB
    w.file("big", "big.mp4", "ROOT-FOLDER", &big);
    w.tell(json!({"set": {"throttle": 300_000}}));

    let (stop, cancel) = watch::channel(false);
    let cancelled_at = Mutex::new(None);
    let view = w
        .download_until(
            vec![],
            |v| {
                // Once the small one is in and the big one is under way.
                if v.downloaded == 1
                    && v.active.iter().any(|a| a.bytes > 100_000)
                    && !*stop.borrow()
                {
                    *cancelled_at.lock().unwrap() = Some(Instant::now());
                    let _ = stop.send(true);
                }
            },
            cancel,
        )
        .await;
    let took = cancelled_at
        .lock()
        .unwrap()
        .expect("it was cancelled")
        .elapsed();
    assert!(took < Duration::from_secs(3), "cancelling took {took:?}");
    assert_eq!(view.phase, Phase::Cancelled);
    assert_eq!(w.tree(), ["small.mp4"], "no half files, no scratch folder");

    w.tell(json!({"set": {"throttle": 0}}));
    w.requests();
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.already, view.downloaded),
        (Phase::Finished, 1, 1)
    );
    assert_eq!(w.fetched(), ["big"]);
    assert_eq!(w.read("big.mp4"), big);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_local_file_is_only_replaced_when_agreed() {
    let mut w = World::new();
    w.shoot(true);
    w.file("a", "a.mp4", "ROOT-FOLDER", "drive a");
    w.file("b", "b.mp4", "ROOT-FOLDER", "drive b");
    std::fs::create_dir_all(w.out()).unwrap();
    std::fs::write(w.out().join("a.mp4"), "my edit of a").unwrap();
    std::fs::write(w.out().join("b.mp4"), "my edit of b").unwrap();
    std::fs::write(w.out().join("project.prproj"), "not in Drive").unwrap();

    // Not asked: kept, and said so.
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.files, view.skipped),
        (Phase::Finished, 0, 2)
    );
    assert_eq!(w.read("a.mp4"), "my edit of a");

    // Agreed to both, but one changes before its turn.
    let agreed: Vec<Replace> = w.plan().await.differs.into_iter().map(|(_, r)| r).collect();
    assert_eq!(agreed.len(), 2);
    std::fs::write(w.out().join("b.mp4"), "a newer edit of b, just saved").unwrap();
    let view = w.download(agreed).await;
    assert_eq!((view.downloaded, view.skipped), (1, 1), "{view:?}");
    assert_eq!(w.read("a.mp4"), "drive a");
    assert_eq!(w.read("b.mp4"), "a newer edit of b, just saved");
    assert_eq!(w.read("project.prproj"), "not in Drive");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_file_that_appears_meanwhile_is_kept() {
    let mut w = World::new();
    w.shoot(true);
    w.file("a", "a.mp4", "ROOT-FOLDER", &"x".repeat(400_000));
    w.tell(json!({"set": {"throttle": 200_000}}));
    let mine = w.out().join("a.mp4");
    let (_keep, cancel) = watch::channel(false);
    let view = w
        .download_until(
            vec![],
            |v| {
                if !v.active.is_empty() && !mine.exists() {
                    std::fs::write(&mine, "saved by Premiere").unwrap();
                }
            },
            cancel,
        )
        .await;
    assert_eq!(view.failed, 1);
    assert!(
        view.failures[0].why.contains("Yours was left alone"),
        "{view:?}"
    );
    assert_eq!(w.read("a.mp4"), "saved by Premiere");
    assert_eq!(w.tree(), ["a.mp4"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn one_bad_file_doesnt_stop_the_others() {
    let mut w = World::new();
    w.shoot(true);
    for i in 0..12 {
        w.file(
            &format!("f{i}"),
            &format!("{i}.mp4"),
            "ROOT-FOLDER",
            &format!("file {i}"),
        );
    }
    w.tell(json!({"change": {"id": "f3", "quota": true}}));
    let started = Instant::now();
    let view = w.download(vec![]).await;
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "quota took {:?}",
        started.elapsed()
    );
    assert_eq!(
        (view.phase, view.downloaded, view.failed),
        (Phase::Finished, 11, 1),
        "{view:?}"
    );
    assert_eq!(view.failures[0].path, "3.mp4");
    assert!(
        view.failures[0].why.contains("downloaded too often"),
        "{view:?}"
    );
    // Retry failed: only that one.
    w.tell(json!({"change": {"id": "f3", "quota": false}}));
    w.requests();
    let view = w.download(vec![]).await;
    assert_eq!((view.downloaded, view.failed), (1, 0));
    assert_eq!(w.fetched(), ["f3"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_lost_connection_stops_it_and_resume_carries_on() {
    let mut w = World::new();
    w.shoot(true);
    w.file("small", "small.mp4", "ROOT-FOLDER", "small");
    w.file("big", "big.mp4", "ROOT-FOLDER", &"y".repeat(900_000));
    w.tell(json!({"set": {"throttle": 200_000}}));
    let world = Mutex::new((&mut w.to, &mut w.from, None::<Instant>));
    let options = Options {
        link: "https://drive.google.com/drive/folders/ROOT-FOLDER".into(),
        dest: w.dir.join("out").display().to_string(),
        parallel: 4,
        replace: vec![],
    };
    let log = Log::to(LogFile::create(&w.dir.join("job.log")));
    let (_keep, cancel) = watch::channel(false);
    let view = run::download(
        &w.env,
        "job",
        &options,
        None,
        0.0,
        &log,
        |v| {
            let mut world = world.lock().unwrap();
            if v.active.iter().any(|a| a.bytes > 50_000) && world.2.is_none() {
                for command in [json!({"set": {"offline": true}}), json!({"cut": true})] {
                    writeln!(world.0, "{command}").unwrap();
                    world.1.read_line(&mut String::new()).unwrap();
                }
                world.2 = Some(Instant::now());
            }
        },
        cancel,
    )
    .await;
    let took = world
        .into_inner()
        .unwrap()
        .2
        .expect("the connection was cut")
        .elapsed();
    assert_eq!(view.phase, Phase::Stopped, "{view:?}");
    assert!(
        view.error.as_deref().unwrap().contains("choose Resume"),
        "{view:?}"
    );
    assert!(took < Duration::from_secs(60), "noticing took {took:?}");
    eprintln!("noticed the lost connection after {took:?}");
    assert_eq!(w.tree(), ["small.mp4"]);

    w.tell(json!({"set": {"offline": false, "throttle": 0}}));
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.already, view.downloaded),
        (Phase::Finished, 1, 1),
        "{view:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_folder_that_wont_fit_isnt_started() {
    let mut w = World::new();
    w.shoot(true);
    w.file("small", "small.mp4", "ROOT-FOLDER", "small");
    w.file("huge", "huge.mp4", "ROOT-FOLDER", "huge");
    w.tell(json!({"change": {"id": "huge", "size": 9_000_000_000_000_000_u64}}));
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.downloaded),
        (Phase::Stopped, 0),
        "{view:?}"
    );
    assert!(
        view.error.as_deref().unwrap().contains("won't fit"),
        "{view:?}"
    );
    assert_eq!(w.fetched(), Vec::<String>::new());
    assert!(w.tree().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_big_file_comes_in_pieces_and_arrives_intact() {
    use md5::{Digest, Md5};
    let mut w = World::new();
    w.shoot(true);
    w.tell(json!({"add": {"id": "big", "name": "big.mp4", "parent": "ROOT-FOLDER", "fill": 300 * 1024 * 1024}}));
    let seen = Mutex::new((0_u64, false));
    let (_keep, cancel) = watch::channel(false);
    let view = w
        .download_until(
            vec![],
            |v| {
                let mut seen = seen.lock().unwrap();
                seen.0 = seen
                    .0
                    .max(v.active.iter().map(|a| a.bytes).max().unwrap_or(0));
                seen.1 |= v.waiting;
            },
            cancel,
        )
        .await;
    assert_eq!(
        (view.phase, view.downloaded),
        (Phase::Finished, 1),
        "{view:?}"
    );
    let pieces = w
        .requests()
        .iter()
        .filter(|r| r["kind"] == "media" && !r["range"].is_null())
        .count();
    assert!(pieces > 1, "it came in one piece");
    let content = std::fs::read(w.out().join("big.mp4")).unwrap();
    assert_eq!(content.len(), 300 * 1024 * 1024);
    let right = (0..content.len() as u64 / 4).all(|n| {
        let at = n as usize * 4;
        // JavaScript's numbers lose the last bits of the biggest products; the checksum doesn't.
        let made = (at as f64 * 2_654_435_761.0) as u64 as u32;
        content[at..at + 4] == made.to_le_bytes()
    });
    assert!(
        right,
        "a piece is in the wrong place: {:x}",
        Md5::digest(&content)
    );
    assert!(
        !seen.into_inner().unwrap().1,
        "never called a lost connection"
    );
    assert_eq!(w.tree(), ["big.mp4"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_shared_drive_folder_works_like_any_other() {
    let mut w = World::new();
    w.tell(json!({"add": {"id": "ROOT-FOLDER", "name": "Shoot", "mimeType": FOLDER, "driveId": "TEAM"}}));
    w.tell(json!({"add": {"id": "cam", "name": "Cam", "parent": "ROOT-FOLDER", "mimeType": FOLDER, "driveId": "TEAM"}}));
    w.tell(json!({"add": {"id": "a", "name": "a.mp4", "parent": "cam", "content": "team", "driveId": "TEAM"}}));
    w.sign_in();
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.phase, view.downloaded),
        (Phase::Finished, 1),
        "{view:?}"
    );
    assert_eq!(w.read("Cam/a.mp4"), "team");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn one_file_in_several_places_arrives_whole_in_each() {
    let mut w = World::new();
    w.shoot(true);
    let content = "0123456789abcdef".repeat(12_500);
    w.file("song", "song.wav", "ROOT-FOLDER", &content);
    for n in 1..4 {
        w.tell(json!({"add": {"id": format!("cut-{n}"), "name": format!("cut {n}.wav"), "parent": "ROOT-FOLDER", "mimeType": SHORTCUT, "target": "song"}}));
    }
    // Slow enough that they're all under way together.
    w.tell(json!({"set": {"throttle": 200_000}}));
    let view = w.download(vec![]).await;
    assert_eq!((view.downloaded, view.failed), (4, 0), "{view:?}");
    for name in ["song.wav", "cut 1.wav", "cut 2.wav", "cut 3.wav"] {
        assert!(w.read(name) == content, "{name} isn't whole");
    }
    assert!(!w.log().contains("ERROR"), "they got in each other's way");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn a_drive_folder_named_like_the_scratch_folder_is_kept() {
    let mut w = World::new();
    w.shoot(true);
    w.folder("odd", PARTS_DIR, "ROOT-FOLDER");
    w.file(
        "piece",
        "0123456789abcdef0123456789abcdef.part",
        "odd",
        "keep me",
    );
    let view = w.download(vec![]).await;
    assert_eq!((view.downloaded, view.failed), (1, 0), "{view:?}");
    let kept = w
        .tree()
        .into_iter()
        .filter(|p| p.ends_with(".part"))
        .count();
    assert_eq!(kept, 1, "{:?}", w.tree());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn names_made_to_escape_stay_inside() {
    let mut w = World::new();
    w.tell(json!({"add": {"id": "ROOT-FOLDER", "name": "..", "mimeType": FOLDER, "public": true}}));
    w.folder("up", "..", "ROOT-FOLDER");
    let names = [
        "..",
        ".",
        "../evil.txt",
        r"..\..\evil.txt",
        r"C:\evil.txt",
        "/evil.txt",
        "a/../../evil.txt",
        "x.txt:stream",
        "NUL",
        "con.txt",
        r"\\server\share\evil.txt",
        "line\nbreak.txt",
        "trailing. ",
    ];
    for (n, name) in names.iter().enumerate() {
        w.file(
            &format!("top-{n}"),
            name,
            "ROOT-FOLDER",
            &format!("top {n}"),
        );
        w.file(&format!("sub-{n}"), name, "up", &format!("sub {n}"));
    }
    let before: Vec<_> = std::fs::read_dir(&w.dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    let view = w.download(vec![]).await;
    assert_eq!(
        (view.downloaded, view.failed),
        (names.len() * 2, 0),
        "{view:?}"
    );
    // One folder where it was saved, with every file in it or in the one folder below.
    let out = w.dir.join("out");
    let made: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(made, [PathBuf::from(&view.dir)]);
    assert!(made[0].file_name().is_some(), "it has a name of its own");
    let mut contents = Vec::new();
    let mut dirs = made.clone();
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
            } else {
                contents.push(std::fs::read_to_string(e.path()).unwrap());
            }
        }
    }
    contents.sort();
    let mut expected: Vec<_> = (0..names.len())
        .flat_map(|n| [format!("top {n}"), format!("sub {n}")])
        .collect();
    expected.sort();
    assert_eq!(contents, expected);
    let mut after: Vec<_> = std::fs::read_dir(&w.dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    after.retain(|p| !before.contains(p) && p.file_name().unwrap() != "job.log");
    assert!(after.is_empty(), "outside the folder: {after:?}");
}

/// Browsers mark what they download, so Windows warns before running it. This has to as well.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn programs_are_marked_as_from_the_internet() {
    let mut w = World::new();
    w.shoot(true);
    w.file("exe", "Codec Setup.exe", "ROOT-FOLDER", "MZ");
    w.file("clip", "clip.mp4", "ROOT-FOLDER", "video");
    let view = w.download(vec![]).await;
    assert_eq!((view.downloaded, view.failed), (2, 0), "{view:?}");
    let mark = |name: &str| {
        std::fs::read_to_string(format!("{}:Zone.Identifier", w.out().join(name).display()))
    };
    assert!(
        mark("Codec Setup.exe")
            .unwrap_or_default()
            .contains("ZoneId=3")
    );
    assert!(mark("clip.mp4").is_err(), "footage is left as it is");
    // Marking it doesn't change its date, or the next run would think it's another file.
    let time = |name: &str| {
        std::fs::metadata(w.out().join(name))
            .unwrap()
            .modified()
            .unwrap()
    };
    assert_eq!(time("Codec Setup.exe"), time("clip.mp4"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn old_links_with_a_key_work() {
    let mut w = World::new();
    w.tell(json!({"add": {"id": "ROOT-FOLDER", "name": "Shoot", "mimeType": FOLDER, "public": true, "resourceKey": "0-rootkey"}}));
    w.tell(json!({"add": {"id": "a", "name": "a:1.mp4", "parent": "ROOT-FOLDER", "content": "keyed", "resourceKey": "0-filekey"}}));
    assert!(
        run::find(&w.env, &w.link(), Arc::default()).await.is_err(),
        "not without the key"
    );
    let url = "https://drive.google.com/drive/folders/ROOT-FOLDER?resourcekey=0-rootkey";
    let options = Options {
        link: url.into(),
        dest: w.dir.join("out").display().to_string(),
        parallel: 4,
        replace: vec![],
    };
    let log = Log::to(LogFile::create(&w.dir.join("job.log")));
    let (_keep, cancel) = watch::channel(false);
    let view = run::download(&w.env, "job", &options, None, 0.0, &log, |_| {}, cancel).await;
    assert_eq!(
        (view.phase, view.downloaded),
        (Phase::Finished, 1),
        "{view:?}"
    );
    assert_eq!(
        w.read(if cfg!(windows) {
            "a\u{ff1a}1.mp4"
        } else {
            "a:1.mp4"
        }),
        "keyed"
    );
}

/// Plays the browser: follows rclone's page to Google and comes back as Google would.
fn browser(url: &str, seen: Arc<Mutex<Vec<String>>>, answer: &'static str) {
    let url = url.to_string();
    tokio::spawn(async move {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let first = http.get(&url).send().await.unwrap();
        let google = first.headers()["location"].to_str().unwrap().to_string();
        let page = tauri::Url::parse(&google).unwrap();
        let ask = |key: &str| {
            page.query_pairs()
                .find(|(k, _)| k == key)
                .unwrap()
                .1
                .into_owned()
        };
        let back = format!("{}?state={}&{answer}", ask("redirect_uri"), ask("state"));
        seen.lock().unwrap().push(google);
        let done = http.get(back).send().await.unwrap().text().await.unwrap();
        seen.lock().unwrap().push(done);
    });
}

// One test, because rclone always listens for the answer on the same port.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "end to end: npm run test:drive"]
async fn signing_in_asks_for_reading_only_and_stays_encrypted() {
    let mut w = World::new();
    w.shoot(false);
    let before = w.env.store.load().unwrap();
    let (_keep, mut stop) = watch::channel(false);

    // Refused in the browser: nothing changes.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let result = super::sign_in(
        &w.env,
        |url| {
            browser(url, seen.clone(), "error=access_denied");
            Ok(())
        },
        &mut stop,
    )
    .await;
    assert!(result.unwrap_err().contains("choose Allow"));
    assert_eq!(w.env.store.load().unwrap(), before);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let account = super::sign_in(
        &w.env,
        |url| {
            browser(url, seen.clone(), "code=abc");
            Ok(())
        },
        &mut stop,
    )
    .await
    .unwrap();
    assert!(account.token.as_deref().unwrap().contains("refresh-secret"));
    let seen = seen.lock().unwrap().clone();
    let asked = tauri::Url::parse(&seen[0]).unwrap();
    assert_eq!(asked.host_str(), Some("accounts.google.com"));
    let scope = asked
        .query_pairs()
        .find(|(k, _)| k == "scope")
        .unwrap()
        .1
        .into_owned();
    assert_eq!(scope, "https://www.googleapis.com/auth/drive.readonly");
    assert!(seen[1].contains("You're signed in"), "{}", seen[1]);

    // On disk it's still encrypted, and holds only what belongs there.
    let file = std::fs::read_to_string(&w.env.store.config).unwrap();
    assert!(file.contains("RCLONE_ENCRYPT_V0:") && !file.contains("refresh-secret"));
    assert_eq!(account.robot, before.robot);
    assert_eq!(account.client, before.client);
    assert!(w.find().await.nodes.is_empty(), "the sign-in works");

    // Given up on: stops at once and the earlier sign-in stays.
    let (give_up, mut stop) = watch::channel(false);
    let started = Instant::now();
    let result = super::sign_in(
        &w.env,
        |_| {
            let _ = give_up.send(true);
            Ok(())
        },
        &mut stop,
    )
    .await;
    assert!(result.unwrap_err().contains("cancelled"));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(w.env.store.load().unwrap(), account);
}

#[test]
fn the_scratch_folder_is_never_a_drive_name_by_accident() {
    // Something in Drive called that would share it; only the app's own pieces are deleted.
    assert_eq!(PARTS_DIR, "_unfinished-drive-downloads");
}
