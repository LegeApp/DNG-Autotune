//! The supported library surface, used the way an embedder would: only the
//! crate-root re-exports, no internal modules.
//!
//! The RAW-backed cases need a camera file. They use `$RAW_AUTOTUNE_TEST_RAW`
//! when set, otherwise the first DNG/ARW under `raw/`, and skip when neither
//! exists (`raw/` is not distributable).

// Start from the default and change fields: how an embedder writes it.
#![allow(clippy::field_reassign_with_default)]

use raw_autotune::{
    BatchEvent, CancelToken, InputJob, JxlSettings, OutputFormat, OutputTarget, Preset, RunOptions,
    process_file, run_jobs, run_options_from_args,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "raw-autotune-black-box-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn find_raw() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RAW_AUTOTUNE_TEST_RAW").map(PathBuf::from) {
        return path.is_file().then_some(path);
    }
    let mut stack = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("raw")];
    let mut found = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| {
                    value.eq_ignore_ascii_case("dng") || value.eq_ignore_ascii_case("arw")
                })
            {
                found.push(path);
            }
        }
    }
    found.sort();
    found.into_iter().next()
}

#[test]
fn options_round_trip_through_json_with_defaults_for_missing_fields() {
    let mut options = RunOptions::default();
    options.format = OutputFormat::Jxl;
    options.jxl.quality = 97;
    options.local_tone = 0.35;
    options.preset = Preset::Standard;
    let json = serde_json::to_string(&options).expect("serializes");
    let back: RunOptions = serde_json::from_str(&json).expect("deserializes");
    assert_eq!(back.format, OutputFormat::Jxl);
    assert_eq!(back.jxl.quality, 97);
    assert_eq!(back.local_tone, 0.35);
    assert_eq!(back.preset, Preset::Standard);
    back.validate().expect("a round-tripped preset validates");

    // A preset need only name what it changes.
    let partial: RunOptions =
        serde_json::from_str(r#"{"format":"jxl","jxl":{"quality":80}}"#).expect("partial");
    assert_eq!(partial.format, OutputFormat::Jxl);
    assert_eq!(partial.jxl.quality, 80);
    assert_eq!(partial.jxl.bit_depth, JxlSettings::archive().bit_depth);
    assert_eq!(partial.jpeg, RunOptions::default().jpeg);
}

#[test]
fn validation_names_the_field_and_its_flag() {
    let mut options = RunOptions::default();
    options.sharpen = 9.0;
    let error = options.validate().expect_err("out of range").to_string();
    assert!(
        error.contains("sharpen") && error.contains("--sharpen"),
        "{error}"
    );

    let mut options = RunOptions::default();
    options.jxl.bit_depth = 12;
    assert!(options.validate().is_err());
}

#[test]
fn flags_build_the_same_options_the_cli_runs_with() {
    let options =
        run_options_from_args(["--format", "jxl", "--jxl-quality", "100", "--hdr", "0.5"])
            .expect("valid flags");
    assert_eq!(options.format, OutputFormat::Jxl);
    assert!(options.jxl.is_lossless());
    assert_eq!(options.hdr, 0.5);
    assert!(run_options_from_args(["--hdr", "0.5", "--local-tone", "0.5"]).is_err());
}

#[test]
fn a_non_raw_input_is_refused_before_anything_is_decoded() {
    let dir = scratch("not-raw");
    let text = dir.join("notes.txt");
    std::fs::write(&text, "not a photo").expect("write");
    let error = process_file(&text, OutputTarget::Dir(dir), &RunOptions::default())
        .expect_err("a text file is not a RAW");
    assert!(error.to_string().contains("RAW"), "{error}");
}

#[test]
fn process_file_writes_every_format_to_the_exact_path() {
    let Some(raw) = find_raw() else {
        eprintln!("skipping process_file_writes_every_format_to_the_exact_path: no RAW");
        return;
    };
    let dir = scratch("process-file");
    for (format, name) in [
        (OutputFormat::Jpeg, "out.jpg"),
        (OutputFormat::Tiff, "out.tif"),
        (OutputFormat::Png, "out.png"),
        (OutputFormat::Jxl, "out.jxl"),
    ] {
        let mut options = RunOptions::default();
        options.format = format;
        let target = dir.join(name);
        let report = process_file(&raw, OutputTarget::File(target.clone()), &options)
            .unwrap_or_else(|error| panic!("{name}: {error:#}"));
        assert!(!report.skipped);
        assert_eq!(report.output.as_deref(), Some(target.as_path()));
        assert!(std::fs::metadata(&target).expect("written").len() > 1000);
    }
    // An existing output is skipped unless overwrite is set.
    let mut options = RunOptions::default();
    options.format = OutputFormat::Jpeg;
    let again = process_file(&raw, OutputTarget::File(dir.join("out.jpg")), &options)
        .expect("skip is not an error");
    assert!(again.skipped);
}

/// Lossless JPEG XL holds the 16-bit render exactly: decoded, it equals the
/// 16-bit TIFF of the same develop sample for sample.
#[test]
fn lossless_jxl_matches_the_tiff_render_exactly() {
    let Some(raw) = find_raw() else {
        eprintln!("skipping lossless_jxl_matches_the_tiff_render_exactly: no RAW");
        return;
    };
    let dir = scratch("lossless");
    let mut options = RunOptions::default();
    options.write_metadata = false;
    options.format = OutputFormat::Tiff;
    process_file(&raw, OutputTarget::File(dir.join("a.tif")), &options).expect("tiff");
    options.format = OutputFormat::Jxl;
    options.jxl.quality = 100;
    process_file(&raw, OutputTarget::File(dir.join("a.jxl")), &options).expect("jxl");

    let tiff = image::open(dir.join("a.tif"))
        .expect("tiff decodes")
        .into_rgb16();
    let bytes = std::fs::read(dir.join("a.jxl")).expect("jxl");
    let jxl = jxl_oxide::JxlImage::read_with_defaults(bytes.as_slice()).expect("jxl parses");
    assert_eq!((jxl.width(), jxl.height()), tiff.dimensions());
    let frame = jxl.render_frame(0).expect("jxl decodes");
    let mut stream = frame.stream();
    let mut samples = vec![0.0_f32; (jxl.width() * jxl.height() * stream.channels()) as usize];
    stream.write_to_buffer(&mut samples);
    assert_eq!(stream.channels(), 3);
    let decoded: Vec<u16> = samples
        .iter()
        .map(|value| (value.clamp(0.0, 1.0) * 65535.0).round() as u16)
        .collect();
    assert_eq!(decoded.as_slice(), tiff.as_raw().as_slice());
}

#[test]
fn run_jobs_reports_events_and_honours_cancellation() {
    let Some(raw) = find_raw() else {
        eprintln!("skipping run_jobs_reports_events_and_honours_cancellation: no RAW");
        return;
    };
    let dir = scratch("run-jobs");
    let mut options = RunOptions::automatic(dir.clone());
    options.format = OutputFormat::Jxl;
    options.summary_path = Some(dir.join("summary.json"));
    let jobs: Vec<InputJob> = (0..3)
        .map(|i| InputJob::with_output(&raw, dir.join(format!("frame{i}.jxl"))))
        .collect();

    let events = Mutex::new(Vec::new());
    let outcome = run_jobs(
        jobs.clone(),
        &options,
        &|event| {
            let name = match event {
                BatchEvent::Planned { .. } => "planned",
                BatchEvent::FileStarted { .. } => "started",
                BatchEvent::FileFinished { result, .. } => {
                    assert!(result.is_ok(), "{:?}", result.err());
                    "finished"
                }
                BatchEvent::FileCancelled { .. } => "cancelled",
                BatchEvent::FileEncodedBefore { .. } => "encoded before",
                BatchEvent::Message { .. } => return,
            };
            events.lock().unwrap().push(name);
        },
        &CancelToken::new(),
    )
    .expect("batch runs");
    let events = events.into_inner().unwrap();
    assert_eq!(events.iter().filter(|e| **e == "started").count(), 3);
    assert_eq!(events.iter().filter(|e| **e == "finished").count(), 3);
    assert_eq!(outcome.exit_code(), 0);
    let summary = outcome.summary.expect("a summary");
    assert_eq!(
        (summary.completed, summary.failed, summary.cancelled),
        (3, 0, 0)
    );
    assert!(dir.join("summary.json").is_file());
    for i in 0..3 {
        assert!(dir.join(format!("frame{i}.jxl")).is_file());
    }

    // Cancelled before it starts: nothing is developed, every file is
    // reported, and the summary counts them.
    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled = Mutex::new(0);
    let mut options = options.clone();
    options.overwrite = true;
    let outcome = run_jobs(
        jobs,
        &options,
        &|event| {
            if let BatchEvent::FileCancelled { .. } = event {
                *cancelled.lock().unwrap() += 1;
            }
        },
        &cancel,
    )
    .expect("a cancelled batch still returns");
    assert_eq!(*cancelled.lock().unwrap(), 3);
    let summary = outcome.summary.expect("a summary");
    assert_eq!((summary.completed, summary.cancelled), (0, 3));
}
