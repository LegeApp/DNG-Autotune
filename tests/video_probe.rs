//! The video module against real clips: two tiny files synthesised with
//! `ffmpeg` (test fixture generation only — the product never runs ffmpeg),
//! one efficiently coded and one wasteful, judged through `ffprobe`; and the
//! probe-unavailable path, which needs neither.

use raw_autotune::video::{Prober, UnanalysedReason, Verdict};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "raw-autotune-video-probe-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn tool_runs(program: &str) -> bool {
    Command::new(program)
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Everything under `dir`: relative path -> (size, mtime). Used to prove a
/// scan created and modified nothing.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, (u64, SystemTime)> {
    walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(Result::ok)
        .map(|entry| {
            let metadata = entry.metadata().expect("metadata");
            (
                entry.path().strip_prefix(dir).unwrap().to_path_buf(),
                (metadata.len(), metadata.modified().expect("mtime")),
            )
        })
        .collect()
}

fn synthesize(path: &Path, codec_args: &[&str]) {
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x240:rate=25")
        .args(["-t", "1"])
        .args(codec_args)
        .arg(path)
        .status()
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed to make {}", path.display());
}

#[test]
fn video_probe_judges_synthesised_clips_and_touches_nothing() {
    if !tool_runs("ffmpeg") || !tool_runs("ffprobe") {
        eprintln!("skipping video_probe clip test: ffmpeg and ffprobe are not both on PATH");
        return;
    }
    let dir = scratch("clips");
    let nested = dir.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let efficient = dir.join("efficient.mp4");
    let wasteful = nested.join("wasteful.avi");
    synthesize(
        &efficient,
        &["-c:v", "libx264", "-b:v", "100k", "-pix_fmt", "yuv420p"],
    );
    synthesize(&wasteful, &["-c:v", "mjpeg", "-q:v", "2"]);
    std::fs::write(dir.join("photo.dng"), b"not a video").unwrap();
    let before = snapshot(&dir);

    let report = Prober::default()
        .scan(std::slice::from_ref(&dir), true)
        .expect("scan");
    assert!(report.probe_available);
    assert_eq!(report.probe_note, None);
    let paths: Vec<&Path> = report.videos.iter().map(|v| v.path.as_path()).collect();
    assert_eq!(paths, [efficient.as_path(), wasteful.as_path()]);

    let first = &report.videos[0];
    assert!(
        matches!(first.verdict, Verdict::Efficient { .. }),
        "{first:?}"
    );
    let facts = first.facts.as_ref().expect("facts");
    assert_eq!(facts.codec, "h264");
    assert_eq!((facts.width, facts.height), (320, 240));

    let second = &report.videos[1];
    assert!(
        matches!(second.verdict, Verdict::WorthReencoding { .. }),
        "{second:?}"
    );
    assert_eq!(second.facts.as_ref().unwrap().codec, "mjpeg");
    assert_eq!(
        (report.efficient, report.worth_reencoding, report.unanalysed),
        (1, 1, 0)
    );

    // Non-recursive sees only the top level.
    let shallow = Prober::default()
        .scan(std::slice::from_ref(&dir), false)
        .unwrap();
    assert_eq!(shallow.videos.len(), 1);

    // The command line: same verdicts, nothing developed, no output folder.
    let out = Command::new(env!("CARGO_BIN_EXE_raw-autotune"))
        .current_dir(&dir)
        .arg(&dir)
        .arg("--video-report")
        .output()
        .expect("run raw-autotune");
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(lines[0].starts_with("efficient "), "{stdout}");
    assert!(lines[1].starts_with("worth re-encoding "), "{stdout}");
    assert_eq!(
        lines[2],
        "2 video(s): 1 worth re-encoding, 1 efficient, 0 unanalysed"
    );

    assert_eq!(snapshot(&dir), before, "the scan changed the source folder");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn video_probe_without_ffprobe_reports_every_video_unanalysed() {
    let dir = scratch("missing-probe");
    for name in ["a.mp4", "b.MOV", "c.mkv"] {
        std::fs::write(dir.join(name), b"not really a video").unwrap();
    }
    std::fs::write(dir.join("notes.txt"), b"x").unwrap();
    let before = snapshot(&dir);
    let prober = Prober {
        program: dir.join("no-such-ffprobe"),
        ..Prober::default()
    };
    let report = prober
        .scan(std::slice::from_ref(&dir), true)
        .expect("a scan without a probe still succeeds");
    assert!(!report.probe_available);
    let note = report.probe_note.as_deref().expect("one statement");
    assert!(note.contains("video probe unavailable"), "{note}");
    assert_eq!(report.videos.len(), 3);
    assert_eq!(report.unanalysed, 3);
    for video in &report.videos {
        assert!(
            matches!(
                video.verdict,
                Verdict::Unanalysed {
                    reason: UnanalysedReason::ProbeUnavailable { .. }
                }
            ),
            "{video:?}"
        );
        assert!(video.line().starts_with("unanalysed"));
        assert!(video.line().ends_with("probe unavailable"));
    }
    // A single probe of a missing program says the same, without a panic.
    let single = prober.probe(&dir.join("a.mp4"));
    assert_eq!(single.verdict.reason(), "probe unavailable");
    assert_eq!(snapshot(&dir), before);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn video_probe_json_report_is_deterministic() {
    let dir = scratch("json");
    for name in ["z.mp4", "a.mp4", "m.webm"] {
        std::fs::write(dir.join(name), b"x").unwrap();
    }
    let prober = Prober {
        program: dir.join("no-such-ffprobe"),
        ..Prober::default()
    };
    let one =
        serde_json::to_string(&prober.scan(std::slice::from_ref(&dir), true).unwrap()).unwrap();
    let two =
        serde_json::to_string(&prober.scan(std::slice::from_ref(&dir), true).unwrap()).unwrap();
    assert_eq!(one, two);
    let a = one.find("a.mp4").unwrap();
    let m = one.find("m.webm").unwrap();
    let z = one.find("z.mp4").unwrap();
    assert!(a < m && m < z, "videos are sorted by path");
    let _ = std::fs::remove_dir_all(&dir);
}
