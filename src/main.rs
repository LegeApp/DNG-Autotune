//! The `raw-autotune` command: parse arguments (or run the interactive wizard),
//! then hand the batch to [`raw_autotune::batch::run_batch`] and print what it
//! reports. Everything the command does is available to library callers.

use anyhow::{Context, Result};
use clap::Parser;
use raw_autotune::batch::{self, BatchEvent, CancelToken, Stream};
use raw_autotune::cli::Cli;
use raw_autotune::types;
use raw_autotune::video;
use std::path::PathBuf;
use std::process;

mod interactive;
mod interactive_menu;

fn run() -> Result<i32> {
    // The bare executable, with no arguments, launches the interactive wizard.
    // Any argument at all routes through the flag-based CLI, so every documented
    // batch invocation keeps working unchanged.
    let (input_paths, options) = if std::env::args().len() <= 1 {
        match interactive::run()? {
            // The wizard records encodes as the flag-based command does.
            Some((inputs, mut options)) => {
                options.history = raw_autotune::history::HistoryOptions::note();
                (inputs, options)
            }
            None => return Ok(0),
        }
    } else {
        let cli = Cli::parse();
        if cli.wants_video_report() {
            return run_video_report(&cli);
        }
        let (inputs, options, _) = cli.into_pipeline_options()?;
        (inputs, options)
    };

    run_pipeline(input_paths, options)
}

/// `--video-report`: classify the videos among the inputs, print one line
/// each and a summary, optionally write the JSON, and develop nothing.
fn run_video_report(cli: &Cli) -> Result<i32> {
    let report = video::Prober::default().scan(&cli.inputs, !cli.no_recursive)?;
    if let Some(note) = &report.probe_note {
        eprintln!("note: {note}");
    }
    for entry in &report.videos {
        println!("{}", entry.line());
    }
    println!("{}", report.summary_line());
    if let Some(path) = &cli.video_report_json {
        let json = serde_json::to_string_pretty(&report)?;
        std::fs::write(path, json + "\n")
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(0)
}

fn run_pipeline(input_paths: Vec<PathBuf>, options: types::RunOptions) -> Result<i32> {
    for warning in options.warnings() {
        eprintln!("note: {warning}");
    }
    let outcome = batch::run_batch(
        &input_paths,
        &options,
        &|event| match event {
            BatchEvent::Message {
                stream: Stream::Stdout,
                text,
            } => println!("{text}"),
            BatchEvent::Message {
                stream: Stream::Stderr,
                text,
            } => eprintln!("{text}"),
            _ => {}
        },
        &CancelToken::new(),
    )?;
    Ok(outcome.exit_code())
}

fn main() {
    match run() {
        Ok(code) => process::exit(code),
        Err(error) => {
            eprintln!("fatal: {error:#}");
            process::exit(1);
        }
    }
}
