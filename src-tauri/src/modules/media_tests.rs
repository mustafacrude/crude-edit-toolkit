//! Runs the tools for real: small synthetic clips, planned by the same code the
//! app uses, through the bundled ffmpeg and exiftool, checked with ffprobe.
//! Needs `npm run tools` first, as the build itself does.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use tauri::AppHandle;

use super::{Host, JobInput, PlanContext, find};
use crate::encoders::{Codec, SOFTWARE_H264, SOFTWARE_HEVC};
use crate::errors;
use crate::media::{self, MediaInfo};
use crate::settings::Settings;
use crate::tools::{Tool, command, run};

const LIMIT: Duration = Duration::from_secs(120);

/// Stands in for the app: the tools `npm run tools` fetched, and the CPU encoders,
/// so results don't depend on the graphics card. `CRUDE_TEST_ENCODER=nvenc` runs
/// everything through a graphics card's encoder instead.
struct TestHost;

impl Host for TestHost {
    fn app(&self) -> &AppHandle {
        panic!("this module needs the running app")
    }

    fn settings(&self) -> Settings {
        Settings::default()
    }

    fn tool_path(&self, tool: Tool) -> Result<PathBuf, String> {
        Ok(tool_path(tool))
    }

    fn encoder(&self, codec: Codec) -> String {
        let family = std::env::var("CRUDE_TEST_ENCODER").ok();
        match (codec, family) {
            (Codec::H264, Some(f)) => format!("h264_{f}"),
            (Codec::Hevc, Some(f)) => format!("hevc_{f}"),
            (Codec::H264, None) => SOFTWARE_H264.into(),
            (Codec::Hevc, None) => SOFTWARE_HEVC.into(),
        }
    }
}

fn tool_path(tool: Tool) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let exe = std::env::consts::EXE_SUFFIX;
    if tool == Tool::Exiftool {
        return root.join(format!("resources/exiftool/exiftool{exe}"));
    }
    let triple = if cfg!(windows) {
        "pc-windows-msvc"
    } else {
        "apple-darwin"
    };
    let arch = std::env::consts::ARCH;
    root.join(format!("binaries/{}-{arch}-{triple}{exe}", tool.name()))
}

/// A folder of its own for one test, deleted afterwards. The name has a space,
/// an apostrophe, a percent sign and letters from outside Western alphabets,
/// so every test also checks that file names survive.
///
/// Scratch files go in a plain folder beside it, which hides one known bug: on
/// Windows exiftool can't open its argument file, or start at all, under a folder
/// outside the system code page. The app's own folders are in the user's profile,
/// so image tools fail for a user name like that.
struct Folder(PathBuf, PathBuf);

impl Folder {
    fn new() -> Self {
        let root = dunce::canonicalize(std::env::temp_dir()).unwrap();
        let id = uuid::Uuid::new_v4();
        let dir = root.join(format!("crude é's 100% 日本 {id}"));
        let scratch = root.join(format!("crude-{id}"));
        for d in [&dir, &scratch] {
            std::fs::create_dir_all(d).unwrap();
        }
        Self(dir, scratch)
    }

    /// Makes a file with ffmpeg: `args` are everything between the global options
    /// and the output name.
    fn make(&self, name: &str, args: &str) -> PathBuf {
        let path = self.0.join(name);
        let args: Vec<&str> = args.split_whitespace().collect();
        self.ffmpeg(&args, &path);
        path
    }

    fn ffmpeg(&self, args: &[&str], out: &Path) {
        let done = run(
            command(&tool_path(Tool::Ffmpeg))
                .args(["-hide_banner", "-v", "error", "-y"])
                .args(args)
                .arg(out),
            LIMIT,
        )
        .unwrap();
        assert!(
            done.status.success(),
            "couldn't make {}: {}",
            out.display(),
            String::from_utf8_lossy(&done.stderr)
        );
    }

    /// Plans and runs a module as the queue does, and returns the files it made.
    fn run(&self, module: &str, inputs: &[&Path], options: Value) -> Result<Vec<PathBuf>, String> {
        let module = find(module).unwrap();
        let reserved = Mutex::new(HashSet::new());
        let ctx = PlanContext {
            host: &TestHost,
            reserved: &reserved,
            temp_dir: &self.1,
        };
        let inputs = inputs
            .iter()
            .map(|p| JobInput::parse(&p.display().to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let plan = if module.combines_inputs() {
            module.plan_combined(&ctx, &inputs, &options)?
        } else {
            module.plan(&ctx, &inputs[0], &options)?
        };
        for out in &plan.outputs {
            std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        }
        for step in &plan.steps {
            let done = run(command(&tool_path(step.tool)).args(&step.args), LIMIT)
                .map_err(|e| e.to_string())?;
            if !done.status.success() {
                let log: Vec<String> = String::from_utf8_lossy(&done.stderr)
                    .lines()
                    .map(String::from)
                    .collect();
                eprintln!("{}\n{}", step.command_line(), log.join("\n"));
                let tail = &log[log.len().saturating_sub(40)..];
                return Err(errors::explain(step.tool, done.status.code(), tail, false));
            }
        }
        if let Some(missing) = plan.outputs.iter().find(|o| !o.is_file()) {
            return Err(format!("{} wasn't created", missing.display()));
        }
        Ok(plan.outputs)
    }

    fn run_one(&self, module: &str, input: &Path, options: Value) -> PathBuf {
        let mut made = self.run(module, &[input], options).unwrap();
        assert_eq!(made.len(), 1);
        made.remove(0)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn probe(path: &Path) -> MediaInfo {
    let ffprobe = tool_path(Tool::Ffprobe);
    let mut info = media::probe(&ffprobe, path).unwrap();
    info.vfr = media::sample_vfr(&ffprobe, path, 20);
    info
}

/// Width and height of the first video stream.
fn size(path: &Path) -> (u32, u32) {
    let info = probe(path);
    let v = info.video().next().unwrap();
    (v.width.unwrap(), v.height.unwrap())
}

fn fps(path: &Path) -> f64 {
    probe(path).video().next().unwrap().average_fps().unwrap()
}

#[track_caller]
fn assert_close(actual: f64, expected: f64, within: f64) {
    assert!(
        (actual - expected).abs() <= within,
        "{actual} should be within {within} of {expected}"
    );
}

const VIDEO: &str = "-f lavfi -i testsrc2=s=320x240:r=30:d=2";
const SOUND: &str = "-f lavfi -i sine=440:r=48000:d=2";

/// A plain two-second H.264 clip: `extra` goes before the output name.
fn clip_args(extra: &str) -> String {
    format!("{VIDEO} {SOUND} -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac {extra}")
}

#[test]
fn every_audio_track_survives() {
    let f = Folder::new();
    let obs = f.make(
        "OBS 3 tracks; & $(x).mkv",
        &format!(
            "{VIDEO} {SOUND} {SOUND} {SOUND} -map 0 -map 1 -map 2 -map 3 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a:0 aac -c:a:1 libopus -c:a:2 flac"
        ),
    );
    for module in ["remux", "premiere-safe", "cfr", "proxy"] {
        let out = f.run_one(module, &obs, Value::Null);
        let info = probe(&out);
        assert_eq!(info.audio().count(), 3, "{module}");
        assert!(
            info.audio().all(|a| a.sample_rate_hz() == Some(48000)),
            "{module}"
        );
        assert_close(info.duration.unwrap(), 2.0, 0.1);
        assert_eq!(info.vfr, Some(false), "{module}");
    }
}

#[test]
fn odd_sizes_encode() {
    let f = Folder::new();
    let odd = f.make(
        "odd.mkv",
        &format!("-f lavfi -i testsrc=s=321x241:r=30:d=2 {SOUND} -c:v libx264 -preset ultrafast -pix_fmt yuv444p -c:a aac"),
    );
    for (module, options) in [
        ("premiere-safe", Value::Null),
        ("cfr", Value::Null),
        ("reencode", json!({"encode": {"codec": "hevc"}})),
        ("clip", json!({"ranges": ["0-1"], "cut": "exact"})),
        ("compress", Value::Null),
        ("proxy", Value::Null),
    ] {
        let out = f
            .run(module, &[&odd], options)
            .unwrap_or_else(|e| panic!("{module}: {e}"));
        let (w, h) = size(&out[0]);
        assert!(w % 2 == 0 && h % 2 == 0, "{module} made {w}x{h}");
        if module != "proxy" {
            assert_eq!((w, h), (320, 240), "{module}");
        }
    }
}

/// Frames at uneven times, as a phone or screen recorder writes them.
fn uneven(f: &Folder, name: &str) -> PathBuf {
    f.make(
        name,
        "-f lavfi -i testsrc2=s=320x240:r=30:d=4 -f lavfi -i sine=440:r=48000:d=4 -vf setpts=PTS+0.011*sin(N*1.7)/TB,settb=1/90000 -fps_mode vfr -enc_time_base 1:90000 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac",
    )
}

#[test]
fn uneven_frames_come_out_at_a_sane_steady_rate() {
    let f = Folder::new();
    for name in ["phone.mp4", "phone.mkv"] {
        let phone = uneven(&f, name);
        let info = probe(&phone);
        let v = info.video().next().unwrap();
        eprintln!("{name}: r={:?} avg={:?}", v.r_frame_rate, v.avg_frame_rate);
        assert_eq!(info.vfr, Some(true), "{name}");
        let out = f.run_one("cfr", &phone, Value::Null);
        assert_eq!(probe(&out).vfr, Some(false), "{name}");
        assert_close(fps(&out), 30.0, 0.5);
        assert_close(probe(&out).duration.unwrap(), 4.0, 0.1);
    }
}

#[test]
fn a_video_without_sound_works_everywhere() {
    let f = Folder::new();
    let silent = f.make(
        "без звука.mp4",
        &format!("{VIDEO} -c:v libx264 -preset ultrafast -pix_fmt yuv420p"),
    );
    for (module, options) in [
        ("premiere-safe", Value::Null),
        ("remux", Value::Null),
        ("clip", json!({"ranges": ["0-1 naïve 日本"]})),
        ("strip-metadata", Value::Null),
        ("compress", Value::Null),
        ("frame-grab", json!({"times": ["1"]})),
        ("proxy", Value::Null),
    ] {
        f.run(module, &[&silent], options)
            .unwrap_or_else(|e| panic!("{module}: {e}"));
    }
    f.run("merge", &[&silent, &silent], Value::Null).unwrap();
    assert_eq!(
        f.run("audio-extract", &[&silent], Value::Null).unwrap_err(),
        "This file has no audio."
    );
}

#[test]
fn a_frame_near_the_very_end_can_be_grabbed() {
    let f = Folder::new();
    // The sound runs half a second past the picture.
    let clip = f.make(
        "long sound.mp4",
        &format!(
            "{VIDEO} -f lavfi -i sine=440:r=48000:d=2.5 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac"
        ),
    );
    let made = f
        .run(
            "frame-grab",
            &[&clip],
            json!({"times": ["1", "1.99", "2.3"]}),
        )
        .unwrap();
    assert_eq!(made.len(), 3);
}

#[test]
fn an_mp4_without_a_useful_extension_still_works() {
    let f = Folder::new();
    let plain = f.make("clip.mp4", &clip_args(""));
    for name in ["no extension", "wrong.avi"] {
        let odd = f.0.join(name);
        std::fs::copy(&plain, &odd).unwrap();
        for (module, options) in [
            ("clip", json!({"ranges": ["0-1"]})),
            ("strip-metadata", Value::Null),
        ] {
            let made = f
                .run(module, &[&odd], options)
                .unwrap_or_else(|e| panic!("{module} on {name}: {e}"));
            assert_eq!(made[0].extension().unwrap(), "mp4", "{module} on {name}");
        }
    }
}

fn merged(f: &Folder, inputs: &[&Path], options: Value) -> PathBuf {
    let out = f.run("merge", inputs, options).unwrap().remove(0);
    let decoded = run(
        command(&tool_path(Tool::Ffmpeg))
            .args(["-v", "error", "-i"])
            .arg(&out)
            // In the file's own clock: MKV's rounded times collide in the default one.
            .args(["-map", "0", "-enc_time_base", "demux", "-f", "null", "-"]),
        LIMIT,
    )
    .unwrap();
    let errors = String::from_utf8_lossy(&decoded.stderr);
    assert!(errors.is_empty(), "the merged file is broken: {errors}");
    out
}

#[test]
fn matching_clips_join_losslessly() {
    let f = Folder::new();
    let a = f.make("it's a.mp4", &clip_args("-g 15"));
    let b = f.make("b.mp4", &clip_args("-g 15"));
    let out = merged(&f, &[&a, &b], Value::Null);
    let info = probe(&out);
    assert_close(info.duration.unwrap(), 4.0, 0.15);
    assert_eq!(info.vfr, Some(false));
}

#[test]
fn trimming_the_first_clip_keeps_the_right_streams() {
    let f = Folder::new();
    std::fs::write(f.0.join("s.srt"), "1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
    let srt = f.0.join("s.srt").display().to_string();
    // Subtitles sit between the picture and the sound, so numbering shifts once cut.
    let make = |name: &str| {
        let out = f.0.join(name);
        let mut args: Vec<&str> = VIDEO.split(' ').collect();
        args.extend(SOUND.split(' '));
        args.extend(["-i", &srt]);
        args.extend("-map 0 -map 2 -map 1 -c:v libx264 -preset ultrafast -g 15 -pix_fmt yuv420p -c:a aac -c:s srt".split(' '));
        f.ffmpeg(&args, &out);
        out
    };
    let (a, b) = (make("a.mkv"), make("b.mkv"));
    let out = merged(
        &f,
        &[&a, &b],
        json!({"clips": [{"start": "0", "end": "1"}, {}]}),
    );
    let info = probe(&out);
    assert_eq!((info.video().count(), info.audio().count()), (1, 1));
    assert_close(info.duration.unwrap(), 3.0, 0.2);
}

#[test]
fn clips_with_streams_in_another_order_merge() {
    let f = Folder::new();
    let a = f.make("a.mkv", &clip_args("-map 0 -map 1"));
    let b = f.make("b.mkv", &clip_args("-map 1 -map 0"));
    let out = merged(&f, &[&a, &b], Value::Null);
    let info = probe(&out);
    assert_eq!((info.video().count(), info.audio().count()), (1, 1));
    assert_close(info.duration.unwrap(), 4.0, 0.2);
}

#[test]
fn matching_prores_clips_merge() {
    let f = Folder::new();
    let a = f.make(
        "a.mov",
        &format!("{VIDEO} {SOUND} -c:v prores_ks -profile:v 0 -c:a pcm_s16le"),
    );
    let out = merged(&f, &[&a, &a], Value::Null);
    assert_close(probe(&out).duration.unwrap(), 4.0, 0.2);
}

#[test]
fn mixed_clips_keep_every_audio_track() {
    let f = Folder::new();
    let two = |name: &str, size: &str| {
        f.make(
            name,
            &format!(
                "-f lavfi -i testsrc2=s={size}:r=30:d=2 {SOUND} {SOUND} -map 0 -map 1 -map 2 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac"
            ),
        )
    };
    let (a, b) = (two("a.mp4", "320x240"), two("b.mp4", "640x360"));
    let out = merged(&f, &[&a, &b], Value::Null);
    assert_eq!(probe(&out).audio().count(), 2);
}

#[test]
fn portrait_phone_clips_stay_portrait_when_merged() {
    let f = Folder::new();
    let plain = f.make("plain.mp4", &clip_args(""));
    let turned = f.0.join("turned.mp4");
    f.ffmpeg(
        &[
            "-display_rotation",
            "90",
            "-i",
            &plain.display().to_string(),
            "-c",
            "copy",
        ],
        &turned,
    );
    let other = f.make(
        "other.mp4",
        &format!("-f lavfi -i testsrc2=s=640x360:r=30:d=2 {SOUND} -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac"),
    );
    let out = merged(&f, &[&turned, &other], Value::Null);
    assert_eq!(size(&out), (240, 320));
}

#[test]
fn odd_sized_clips_merge() {
    let f = Folder::new();
    let odd = f.make(
        "odd.mkv",
        &format!("-f lavfi -i testsrc=s=321x241:r=30:d=2 {SOUND} -c:v libx264 -preset ultrafast -pix_fmt yuv444p -c:a aac"),
    );
    let other = f.make("other.mp4", &clip_args(""));
    let out = merged(&f, &[&odd, &other], Value::Null);
    assert_eq!(size(&out), (320, 240));
}

#[test]
fn a_trim_past_the_end_is_explained() {
    let f = Folder::new();
    let a = f.make("a.mp4", &clip_args(""));
    let error = f
        .run(
            "merge",
            &[&a, &a],
            json!({"clips": [{}, {"start": "0:10"}]}),
        )
        .unwrap_err();
    assert!(
        error.contains("File 2") && error.contains("after"),
        "{error}"
    );
}

#[test]
fn compressing_hits_the_size_and_never_grows_the_file() {
    let f = Folder::new();
    let small = f.make("small.mp4", &clip_args(""));
    let before = std::fs::metadata(&small).unwrap().len();
    let out = f.run_one("compress", &small, json!({"target": "10"}));
    let after = std::fs::metadata(&out).unwrap().len();
    eprintln!("compress {before} -> {after}");
    // It already fits, so it shouldn't be blown up towards the limit.
    assert!(after as f64 <= before as f64 * 1.15, "{before} -> {after}");

    let noisy = f.make(
        "noisy.mp4",
        "-f lavfi -i testsrc2=s=1280x720:r=30:d=6 -vf noise=alls=60:allf=t -c:v libx264 -preset ultrafast -crf 18 -pix_fmt yuv420p",
    );
    let out = f.run_one(
        "compress",
        &noisy,
        json!({"target": "custom", "customMb": 1}),
    );
    let after = std::fs::metadata(&out).unwrap().len();
    assert!(after <= 1_000_000, "{after}");
}

#[test]
fn a_cut_off_recording_is_named_as_one() {
    let f = Folder::new();
    let whole = f.make("whole.mp4", &clip_args(""));
    let bytes = std::fs::read(&whole).unwrap();
    let cut = f.0.join("cut off.mp4");
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    let error = f.run("remux", &[&cut], Value::Null).unwrap_err();
    assert!(
        error.contains("cut off") && error.contains("Repair") == cfg!(windows),
        "{error}"
    );
}

#[test]
fn an_empty_file_is_called_empty() {
    let f = Folder::new();
    let empty = f.0.join("empty.mp4");
    std::fs::write(&empty, "").unwrap();
    let error = f.run("remux", &[&empty], Value::Null).unwrap_err();
    assert!(error.starts_with("This file is empty"), "{error}");
}

#[test]
fn a_recording_without_a_length_says_how_to_get_one() {
    let f = Folder::new();
    // What browsers' screen recorders write: a stream with no length in it.
    let live = f.make(
        "screen.webm",
        &format!("{VIDEO} -c:v libvpx -deadline realtime -cpu-used 8 -live 1"),
    );
    let error = f.run("compress", &[&live], Value::Null).unwrap_err();
    assert!(error.contains("Make Premiere-safe"), "{error}");
    let fixed = f.run_one("premiere-safe", &live, Value::Null);
    f.run_one("compress", &fixed, Value::Null);
}

#[test]
fn images_convert_and_strip() {
    let f = Folder::new();
    let photo = f.make(
        "фото %03d.jpg",
        "-f lavfi -i testsrc=s=321x241 -frames:v 1 -update 1",
    );
    f.run_one("strip-image", &photo, Value::Null);
    let webp = f.run_one("webp", &photo, Value::Null);
    assert_eq!(size(&webp), (321, 241));
    let png = f.run_one("png", &webp, Value::Null);
    assert_eq!(size(&png), (321, 241));
}

#[test]
fn a_wide_or_tiny_picture_uses_an_encoder_that_takes_it() {
    let f = Folder::new();
    for size in ["5120x64", "96x96"] {
        let clip = f.make(
            &format!("{size}.mp4"),
            &format!("-f lavfi -i testsrc2=s={size}:r=30:d=1 -c:v libx264 -preset ultrafast -pix_fmt yuv420p"),
        );
        f.run_one("premiere-safe", &clip, Value::Null);
    }
}

#[test]
fn a_last_frame_as_webp_is_a_single_still() {
    let f = Folder::new();
    let clip = f.make("clip.mkv", &clip_args(""));
    let made = f
        .run(
            "frame-grab",
            &[&clip],
            json!({"times": ["1.99"], "format": "webp"}),
        )
        .unwrap();
    let info = probe(&made[0]);
    assert!(info.is_image(), "{:?}", info.format_name);
    assert_eq!(size(&made[0]), (320, 240));
}

#[test]
fn a_file_with_fewer_audio_tracks_merges_with_silence() {
    let f = Folder::new();
    let two = f.make(
        "two.mkv",
        &format!("{VIDEO} {SOUND} {SOUND} -map 0 -map 1 -map 2 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac"),
    );
    let one = f.make("one.mp4", &clip_args(""));
    for order in [[&two, &one], [&one, &two]] {
        let out = merged(&f, &[order[0], order[1]], Value::Null);
        let info = probe(&out);
        assert_eq!(info.audio().count(), 2);
        assert_close(info.duration.unwrap(), 4.0, 0.2);
    }
}
