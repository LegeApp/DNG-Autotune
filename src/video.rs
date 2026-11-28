//! Video files: find them, measure them with `ffprobe`, and say which are
//! worth re-encoding. Classification only — nothing here encodes, and no
//! code path in this crate runs `ffmpeg`.
//!
//! Ported from OpenArc's `video_analyzer` (the archiver this crate absorbs).
//! What changed in the port:
//!
//! * The verdict is a typed [`Verdict`] with an explicit
//!   [`Verdict::Unanalysed`] case. OpenArc's caller treated a failed probe as
//!   "store as-is"; here it is reported as such, with the reason.
//! * `ffprobe` is optional. Without it, [`Prober::scan`] still completes and
//!   every video is unanalysed with [`UnanalysedReason::ProbeUnavailable`];
//!   [`VideoReport::probe_note`] carries the one statement saying so.
//! * Every probe runs under [`PROBE_TIMEOUT`] (OpenArc's 5 s), so a hung
//!   `ffprobe` cannot hang a scan.
//! * ffprobe's JSON writer is parsed instead of its `key=value` lines, and the
//!   video stream's own bitrate is preferred over the container's.
//! * OpenArc's stage-and-wait flow ("encode these yourself, then come back")
//!   is not ported: a video is classified and flagged, never touched.
//!
//! Everything video-related lives in this one module so it can be renamed in
//! one place.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

/// Extensions treated as video, lower case. OpenArc's list.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "avi", "mkv", "webm", "m4v", "3gp", "flv", "wmv", "mts", "m2ts",
];

/// How long one `ffprobe` call may run before it is killed and the file
/// reported as [`UnanalysedReason::TimedOut`]. OpenArc's value: probing reads
/// headers only, so a healthy call finishes in well under a second, and five
/// seconds absorbs a slow network share without letting a wedged process
/// stall the run.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Above this bitrate (kbit/s) a file is worth re-encoding whatever its
/// resolution. 12 Mbit/s is more than a modern encoder needs for 1080p at
/// normal frame rates, so a file above it was written by a real-time camera
/// encoder that traded size for speed.
pub const VERY_HIGH_BITRATE_KBPS: f64 = 12_000.0;

/// Above this many bits per pixel per frame a file is worth re-encoding.
/// Normalizing by pixels and frames is what makes the test fair across
/// resolutions: well-compressed H.264/HEVC sits far below 0.1, while
/// intra-only or lightly compressed streams (MJPEG, phone/camera real-time
/// encodes) land well above it.
pub const HIGH_BITS_PER_PIXEL_PER_FRAME: f64 = 0.12;

/// Above this many MB per minute, scaled by the frame area relative to
/// 1920x1080, a file is worth re-encoding: a large file rate for its
/// resolution "suggests phone/camera source".
pub const HIGH_MB_PER_MINUTE_AT_1080P: f64 = 150.0;

/// A file below both this bitrate (kbit/s) and
/// [`EFFICIENT_BITS_PER_PIXEL_PER_FRAME`] is efficient: moderate bitrate and
/// low density "indicate efficient compression".
pub const MODERATE_BITRATE_KBPS: f64 = 8_000.0;

/// See [`MODERATE_BITRATE_KBPS`].
pub const EFFICIENT_BITS_PER_PIXEL_PER_FRAME: f64 = 0.10;

/// An HEVC stream below this bitrate (kbit/s) is efficient: the codec choice
/// itself "suggests prior optimization".
pub const HEVC_MODERATE_BITRATE_KBPS: f64 = 10_000.0;

/// The frame rate assumed when ffprobe reports none (OpenArc's value).
pub const ASSUMED_FPS: f64 = 30.0;

/// Whether `extension` (without the dot, any case) is a video extension.
#[must_use]
pub fn is_video_extension(extension: &str) -> bool {
    VIDEO_EXTENSIONS
        .iter()
        .any(|video| video.eq_ignore_ascii_case(extension))
}

/// Whether `path` has a video extension. Looks at the name only.
#[must_use]
pub fn is_video(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(is_video_extension)
}

/// What ffprobe measured about a file's first video stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoFacts {
    /// ffprobe's codec name, e.g. `h264`, `hevc`, `mjpeg`.
    pub codec: String,
    /// Frame width in pixels, 0 when not reported.
    pub width: u32,
    /// Frame height in pixels, 0 when not reported.
    pub height: u32,
    /// Duration in seconds, when known.
    pub duration_secs: Option<f64>,
    /// Frames per second; [`ASSUMED_FPS`] when ffprobe reported none.
    pub fps: f64,
    /// Video bitrate in kbit/s: the stream's own, else the container's, else
    /// file size over duration. `None` when none of those is known.
    pub bitrate_kbps: Option<f64>,
    /// Where `bitrate_kbps` came from: `stream`, `container` or `file_size`.
    pub bitrate_source: Option<String>,
    /// Bits per pixel per frame, the density the heuristic judges by.
    pub bits_per_pixel_per_frame: Option<f64>,
    /// File size per minute of duration, in MiB.
    pub mb_per_minute: Option<f64>,
}

/// Why a video has no efficient / worth-re-encoding verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UnanalysedReason {
    /// The probe program could not be run at all (not on PATH, or not
    /// executable). The same for every video in a scan.
    ProbeUnavailable {
        /// The program and the error starting it.
        detail: String,
    },
    /// ffprobe ran and failed on this file (damaged or unsupported).
    ProbeFailed {
        /// ffprobe's own message, trimmed.
        message: String,
    },
    /// ffprobe did not finish within [`PROBE_TIMEOUT`] and was killed.
    TimedOut,
    /// ffprobe found no video stream in the file.
    NoVideoStream,
    /// ffprobe reported neither a bitrate nor a duration to derive one from.
    NoBitrate,
    /// The file could not be read (metadata) before probing.
    Unreadable {
        /// The I/O error.
        message: String,
    },
}

impl std::fmt::Display for UnanalysedReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProbeUnavailable { .. } => write!(f, "probe unavailable"),
            Self::ProbeFailed { message } => write!(f, "ffprobe failed: {message}"),
            Self::TimedOut => write!(f, "ffprobe timed out after {} s", PROBE_TIMEOUT.as_secs()),
            Self::NoVideoStream => write!(f, "no video stream"),
            Self::NoBitrate => write!(f, "no bitrate or duration reported"),
            Self::Unreadable { message } => write!(f, "unreadable: {message}"),
        }
    }
}

/// The verdict on one video.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    /// Already compressed well; re-encoding would gain little.
    Efficient {
        /// Which rule decided, with the measured value.
        reason: String,
    },
    /// Coded wastefully; a re-encode would shrink it substantially.
    WorthReencoding {
        /// Which rule decided, with the measured value.
        reason: String,
    },
    /// Not judged.
    Unanalysed {
        /// Why not.
        reason: UnanalysedReason,
    },
}

impl Verdict {
    /// A short fixed label: `efficient`, `worth re-encoding` or `unanalysed`.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Efficient { .. } => "efficient",
            Self::WorthReencoding { .. } => "worth re-encoding",
            Self::Unanalysed { .. } => "unanalysed",
        }
    }

    /// The reason as a sentence.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Efficient { reason } | Self::WorthReencoding { reason } => reason.clone(),
            Self::Unanalysed { reason } => reason.to_string(),
        }
    }
}

/// One video in a [`VideoReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoEntry {
    /// The file, as found under the scanned inputs.
    pub path: PathBuf,
    /// Size in bytes (0 when it could not be read).
    pub file_size: u64,
    /// What ffprobe measured, when it ran.
    pub facts: Option<VideoFacts>,
    /// The verdict.
    pub verdict: Verdict,
}

impl VideoEntry {
    /// One line for a terminal: verdict, path, the measured facts, reason.
    #[must_use]
    pub fn line(&self) -> String {
        let facts = self.facts.as_ref().map_or_else(String::new, |facts| {
            let mut text = format!("{} {}x{}", facts.codec, facts.width, facts.height);
            if let Some(kbps) = facts.bitrate_kbps {
                text.push_str(&format!(" {:.2} Mbit/s", kbps / 1000.0));
            }
            if let Some(bpppf) = facts.bits_per_pixel_per_frame {
                text.push_str(&format!(" {bpppf:.3} bit/px/frame"));
            }
            format!(" [{text}]")
        });
        format!(
            "{:<17} {}{facts}: {}",
            self.verdict.label(),
            self.path.display(),
            self.verdict.reason()
        )
    }
}

/// The result of [`Prober::scan`]: every video under the inputs, sorted by
/// path, with counts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VideoReport {
    /// The probe program the scan used.
    pub probe_program: PathBuf,
    /// Whether the probe program could be started.
    pub probe_available: bool,
    /// The one statement that the probe was unavailable, when it was.
    pub probe_note: Option<String>,
    /// Videos judged efficient.
    pub efficient: usize,
    /// Videos judged worth re-encoding.
    pub worth_reencoding: usize,
    /// Videos not judged.
    pub unanalysed: usize,
    /// Every video, sorted by path.
    pub videos: Vec<VideoEntry>,
}

impl VideoReport {
    /// The one-line summary the command line prints after the per-file lines.
    #[must_use]
    pub fn summary_line(&self) -> String {
        format!(
            "{} video(s): {} worth re-encoding, {} efficient, {} unanalysed",
            self.videos.len(),
            self.worth_reencoding,
            self.efficient,
            self.unanalysed
        )
    }
}

/// Runs `ffprobe`. The program is injectable so tests (and installs that keep
/// ffprobe off PATH) can name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prober {
    /// The probe program: a name looked up on PATH, or a path.
    pub program: PathBuf,
    /// Per-call limit; [`PROBE_TIMEOUT`] by default.
    pub timeout: Duration,
}

impl Default for Prober {
    fn default() -> Self {
        Self {
            program: PathBuf::from("ffprobe"),
            timeout: PROBE_TIMEOUT,
        }
    }
}

impl Prober {
    /// Whether the probe program can be started (`-version` succeeds).
    /// `Err` carries the reason it cannot.
    pub fn check_available(&self) -> std::result::Result<(), String> {
        match run_with_timeout(&self.program, &["-version".as_ref()], self.timeout) {
            Ok(output) if output.success => Ok(()),
            Ok(output) => Err(format!(
                "`{} -version` failed: {}",
                self.program.display(),
                output.stderr.trim()
            )),
            Err(RunError::Spawn(error)) => Err(format!(
                "could not run `{}`: {error}",
                self.program.display()
            )),
            Err(RunError::TimedOut) => Err(format!(
                "`{} -version` did not answer within {} s",
                self.program.display(),
                self.timeout.as_secs()
            )),
        }
    }

    /// Probe one file and judge it. Never fails: every problem becomes
    /// [`Verdict::Unanalysed`].
    #[must_use]
    pub fn probe(&self, path: &Path) -> VideoEntry {
        let file_size = match std::fs::metadata(path) {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                return VideoEntry {
                    path: path.to_path_buf(),
                    file_size: 0,
                    facts: None,
                    verdict: Verdict::Unanalysed {
                        reason: UnanalysedReason::Unreadable {
                            message: error.to_string(),
                        },
                    },
                };
            }
        };
        let unanalysed = |reason| VideoEntry {
            path: path.to_path_buf(),
            file_size,
            facts: None,
            verdict: Verdict::Unanalysed { reason },
        };
        let args: [&std::ffi::OsStr; 9] = [
            "-v".as_ref(),
            "error".as_ref(),
            "-select_streams".as_ref(),
            "v:0".as_ref(),
            "-show_entries".as_ref(),
            "stream=codec_name,bit_rate,width,height,duration,avg_frame_rate,r_frame_rate:format=duration,bit_rate"
                .as_ref(),
            "-of".as_ref(),
            "json".as_ref(),
            path.as_os_str(),
        ];
        let output = match run_with_timeout(&self.program, &args, self.timeout) {
            Ok(output) => output,
            Err(RunError::Spawn(error)) => {
                return unanalysed(UnanalysedReason::ProbeUnavailable {
                    detail: format!("could not run `{}`: {error}", self.program.display()),
                });
            }
            Err(RunError::TimedOut) => return unanalysed(UnanalysedReason::TimedOut),
        };
        if !output.success {
            let message = output.stderr.trim();
            return unanalysed(UnanalysedReason::ProbeFailed {
                message: if message.is_empty() {
                    "no message".to_owned()
                } else {
                    message.to_owned()
                },
            });
        }
        match facts_from_ffprobe_json(&output.stdout, file_size) {
            Ok(Some(facts)) => {
                let verdict = assess(&facts);
                VideoEntry {
                    path: path.to_path_buf(),
                    file_size,
                    facts: Some(facts),
                    verdict,
                }
            }
            Ok(None) => unanalysed(UnanalysedReason::NoVideoStream),
            Err(error) => unanalysed(UnanalysedReason::ProbeFailed {
                message: format!("unreadable ffprobe output: {error:#}"),
            }),
        }
    }

    /// Find every video under `inputs` (files are taken as given if they are
    /// videos; directories are walked, recursively unless `recursive` is
    /// false), probe each, and report them sorted by path. Writes nothing.
    ///
    /// Fails only when an input does not exist or a directory cannot be
    /// walked; an unavailable probe is reported, not an error.
    pub fn scan(&self, inputs: &[PathBuf], recursive: bool) -> Result<VideoReport> {
        let paths = find_videos(inputs, recursive)?;
        let availability = if paths.is_empty() {
            Ok(())
        } else {
            self.check_available()
        };
        let (probe_available, probe_note) = match &availability {
            Ok(()) => (true, None),
            Err(detail) => (
                false,
                Some(format!(
                    "video probe unavailable ({detail}); every video is reported unanalysed"
                )),
            ),
        };
        let videos: Vec<VideoEntry> = paths
            .iter()
            .map(|path| match &availability {
                Ok(()) => self.probe(path),
                Err(detail) => VideoEntry {
                    path: path.clone(),
                    file_size: std::fs::metadata(path).map_or(0, |m| m.len()),
                    facts: None,
                    verdict: Verdict::Unanalysed {
                        reason: UnanalysedReason::ProbeUnavailable {
                            detail: detail.clone(),
                        },
                    },
                },
            })
            .collect();
        let count = |label: &str| {
            videos
                .iter()
                .filter(|video| video.verdict.label() == label)
                .count()
        };
        Ok(VideoReport {
            probe_program: self.program.clone(),
            probe_available,
            probe_note,
            efficient: count("efficient"),
            worth_reencoding: count("worth re-encoding"),
            unanalysed: count("unanalysed"),
            videos,
        })
    }
}

/// Every video under `inputs`, sorted and deduplicated. A file input is kept
/// only if it is a video; a directory is walked (one level when `recursive`
/// is false).
pub fn find_videos(inputs: &[PathBuf], recursive: bool) -> Result<Vec<PathBuf>> {
    let mut found = BTreeSet::new();
    for input in inputs {
        if input.is_file() {
            if is_video(input) {
                found.insert(input.clone());
            }
            continue;
        }
        if !input.is_dir() {
            bail!(
                "input is neither a file nor a directory: {}",
                input.display()
            );
        }
        let mut walker = WalkDir::new(input).follow_links(false);
        if !recursive {
            walker = walker.max_depth(1);
        }
        for entry in walker {
            let entry = entry.with_context(|| {
                format!("failed while walking input directory {}", input.display())
            })?;
            if entry.file_type().is_file() && is_video(entry.path()) {
                found.insert(entry.path().to_path_buf());
            }
        }
    }
    Ok(found.into_iter().collect())
}

/// Judge measured facts. OpenArc's rules, in OpenArc's order; the first that
/// fires decides.
#[must_use]
pub fn assess(facts: &VideoFacts) -> Verdict {
    let Some(bitrate_kbps) = facts.bitrate_kbps else {
        return Verdict::Unanalysed {
            reason: UnanalysedReason::NoBitrate,
        };
    };
    let bpppf = facts.bits_per_pixel_per_frame.unwrap_or(0.0);
    if bitrate_kbps > VERY_HIGH_BITRATE_KBPS {
        return Verdict::WorthReencoding {
            reason: format!(
                "very high bitrate ({:.2} Mbit/s) suggests unoptimized encoding",
                bitrate_kbps / 1000.0
            ),
        };
    }
    if bpppf > HIGH_BITS_PER_PIXEL_PER_FRAME {
        return Verdict::WorthReencoding {
            reason: format!(
                "high bits per pixel per frame ({bpppf:.3}) indicates inefficient compression"
            ),
        };
    }
    let resolution_factor = f64::from(facts.width) * f64::from(facts.height) / (1920.0 * 1080.0);
    if let Some(mb_per_minute) = facts.mb_per_minute
        && mb_per_minute > HIGH_MB_PER_MINUTE_AT_1080P * resolution_factor
    {
        return Verdict::WorthReencoding {
            reason: format!(
                "large file rate ({mb_per_minute:.1} MB/min) for the resolution suggests a phone/camera encode"
            ),
        };
    }
    if bitrate_kbps < MODERATE_BITRATE_KBPS && bpppf < EFFICIENT_BITS_PER_PIXEL_PER_FRAME {
        return Verdict::Efficient {
            reason: format!(
                "moderate bitrate ({:.2} Mbit/s) and bits per pixel per frame ({bpppf:.3}) indicate efficient compression",
                bitrate_kbps / 1000.0
            ),
        };
    }
    if facts.codec == "hevc" && bitrate_kbps < HEVC_MODERATE_BITRATE_KBPS {
        return Verdict::Efficient {
            reason: "HEVC at a moderate bitrate suggests prior optimization".to_owned(),
        };
    }
    Verdict::Efficient {
        reason: format!(
            "bitrate {:.2} Mbit/s appears reasonably compressed",
            bitrate_kbps / 1000.0
        ),
    }
}

#[derive(Deserialize)]
struct ProbeJson {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    #[serde(default)]
    format: Option<ProbeFormat>,
}

#[derive(Deserialize)]
struct ProbeStream {
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    bit_rate: Option<String>,
    duration: Option<String>,
    avg_frame_rate: Option<String>,
    r_frame_rate: Option<String>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    bit_rate: Option<String>,
    duration: Option<String>,
}

/// Turn `ffprobe -of json` output for `-select_streams v:0` into facts.
/// `Ok(None)` when there is no video stream.
pub fn facts_from_ffprobe_json(json: &str, file_size: u64) -> Result<Option<VideoFacts>> {
    let parsed: ProbeJson = serde_json::from_str(json).context("not ffprobe JSON")?;
    let Some(stream) = parsed.streams.into_iter().next() else {
        return Ok(None);
    };
    let positive = |value: &Option<String>| {
        value
            .as_deref()
            .and_then(|text| text.trim().parse::<f64>().ok())
            .filter(|number| number.is_finite() && *number > 0.0)
    };
    let format = parsed.format.as_ref();
    let duration_secs =
        positive(&stream.duration).or_else(|| format.and_then(|f| positive(&f.duration)));
    let fps = stream
        .avg_frame_rate
        .as_deref()
        .and_then(parse_ratio)
        .or_else(|| stream.r_frame_rate.as_deref().and_then(parse_ratio))
        .unwrap_or(ASSUMED_FPS);
    let (bitrate_kbps, bitrate_source) = if let Some(bits) = positive(&stream.bit_rate) {
        (Some(bits / 1000.0), Some("stream"))
    } else if let Some(bits) = format.and_then(|f| positive(&f.bit_rate)) {
        (Some(bits / 1000.0), Some("container"))
    } else if let Some(duration) = duration_secs.filter(|_| file_size > 0) {
        (
            Some(file_size as f64 * 8.0 / (duration * 1000.0)),
            Some("file_size"),
        )
    } else {
        (None, None)
    };
    let width = stream.width.unwrap_or(0);
    let height = stream.height.unwrap_or(0);
    let pixels = f64::from(width) * f64::from(height);
    let bits_per_pixel_per_frame = bitrate_kbps
        .filter(|_| pixels > 0.0)
        .map(|kbps| kbps * 1000.0 / (pixels * fps));
    let mb_per_minute = duration_secs
        .map(|duration| (file_size as f64 / (1024.0 * 1024.0)) / (duration / 60.0).max(0.01));
    Ok(Some(VideoFacts {
        codec: stream.codec_name.unwrap_or_default(),
        width,
        height,
        duration_secs,
        fps,
        bitrate_kbps,
        bitrate_source: bitrate_source.map(str::to_owned),
        bits_per_pixel_per_frame,
        mb_per_minute,
    }))
}

/// `30000/1001` → 29.97. `None` for `0/0` and other non-rates.
fn parse_ratio(text: &str) -> Option<f64> {
    let (numerator, denominator) = text.split_once('/')?;
    let numerator = numerator.trim().parse::<f64>().ok()?;
    let denominator = denominator.trim().parse::<f64>().ok()?;
    let rate = numerator / denominator;
    (denominator > 0.0 && rate.is_finite() && rate > 0.0).then_some(rate)
}

struct RunOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

enum RunError {
    Spawn(std::io::Error),
    TimedOut,
}

/// Run `program args`, collecting its output, and kill it if it outlives
/// `timeout`. Pipes are drained on their own threads so a chatty child cannot
/// block on a full pipe while we wait.
fn run_with_timeout(
    program: &Path,
    args: &[&std::ffi::OsStr],
    timeout: Duration,
) -> std::result::Result<RunOutput, RunError> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(RunError::Spawn)?;
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= timeout => break None,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(RunError::TimedOut);
    };
    Ok(RunOutput {
        success: status.success(),
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(codec: &str, kbps: f64, secs: f64, w: u32, h: u32, fps: f64, size: u64) -> VideoFacts {
        let json = format!(
            r#"{{"streams":[{{"codec_name":"{codec}","width":{w},"height":{h},
               "avg_frame_rate":"{fps}/1","bit_rate":"{}","duration":"{secs}"}}],
               "format":{{"duration":"{secs}","bit_rate":"{}"}}}}"#,
            kbps * 1000.0,
            kbps * 1000.0
        );
        facts_from_ffprobe_json(&json, size).unwrap().unwrap()
    }

    #[test]
    fn video_probe_heuristic_matches_openarc_cases() {
        // OpenArc's own three cases.
        let wasteful = facts("h264", 20_000.0, 120.0, 1920, 1080, 30.0, 200_000_000);
        assert_eq!(assess(&wasteful).label(), "worth re-encoding");
        let moderate = facts("h264", 3_000.0, 120.0, 1920, 1080, 30.0, 30_000_000);
        assert_eq!(assess(&moderate).label(), "efficient");
        let hevc = facts("hevc", 5_000.0, 120.0, 1920, 1080, 30.0, 50_000_000);
        assert_eq!(assess(&hevc).label(), "efficient");
    }

    #[test]
    fn video_probe_dense_small_stream_is_worth_reencoding() {
        // MJPEG at 320x240: modest absolute bitrate, but ~0.5 bits per pixel
        // per frame.
        let mjpeg = facts("mjpeg", 1_000.0, 2.0, 320, 240, 25.0, 250_000);
        let verdict = assess(&mjpeg);
        assert_eq!(verdict.label(), "worth re-encoding", "{verdict:?}");
        assert!(verdict.reason().contains("bits per pixel"));
    }

    #[test]
    fn video_probe_parses_real_ffprobe_json() {
        // Verbatim `ffprobe -v error -select_streams v:0 -show_entries ...
        // -of json` output (ffprobe 6.x) for a 1 s 320x240 testsrc clip
        // encoded with libx264 at -b:v 100k.
        let json = r#"{
    "programs": [

    ],
    "streams": [
        {
            "codec_name": "h264",
            "width": 320,
            "height": 240,
            "r_frame_rate": "25/1",
            "avg_frame_rate": "25/1",
            "duration": "1.000000",
            "bit_rate": "42096"
        }
    ],
    "format": {
        "duration": "1.000000",
        "bit_rate": "51296"
    }
}"#;
        let facts = facts_from_ffprobe_json(json, 6_412).unwrap().unwrap();
        assert_eq!(facts.codec, "h264");
        assert_eq!((facts.width, facts.height), (320, 240));
        assert_eq!(facts.fps, 25.0);
        assert_eq!(facts.duration_secs, Some(1.0));
        assert_eq!(facts.bitrate_source.as_deref(), Some("stream"));
        assert!((facts.bitrate_kbps.unwrap() - 42.096).abs() < 1e-9);
        let bpppf = facts.bits_per_pixel_per_frame.unwrap();
        assert!((bpppf - 42_096.0 / (320.0 * 240.0 * 25.0)).abs() < 1e-12);
        assert_eq!(assess(&facts).label(), "efficient");
    }

    #[test]
    fn video_probe_bitrate_falls_back_to_container_then_file_size() {
        let container = r#"{"streams":[{"codec_name":"h264","width":10,"height":10,
            "avg_frame_rate":"0/0","r_frame_rate":"30/1"}],
            "format":{"duration":"2.0","bit_rate":"8000"}}"#;
        let facts = facts_from_ffprobe_json(container, 0).unwrap().unwrap();
        assert_eq!(facts.bitrate_source.as_deref(), Some("container"));
        assert_eq!(facts.fps, 30.0, "0/0 is not a rate; r_frame_rate is used");

        let size_only = r#"{"streams":[{"codec_name":"h264"}],"format":{"duration":"2.0"}}"#;
        let facts = facts_from_ffprobe_json(size_only, 1000).unwrap().unwrap();
        assert_eq!(facts.bitrate_source.as_deref(), Some("file_size"));
        assert!((facts.bitrate_kbps.unwrap() - 4.0).abs() < 1e-12);
        assert_eq!(facts.fps, ASSUMED_FPS);

        let nothing = r#"{"streams":[{"codec_name":"h264"}]}"#;
        let facts = facts_from_ffprobe_json(nothing, 1000).unwrap().unwrap();
        assert_eq!(facts.bitrate_kbps, None);
        assert_eq!(
            assess(&facts),
            Verdict::Unanalysed {
                reason: UnanalysedReason::NoBitrate
            }
        );
    }

    #[test]
    fn video_probe_no_stream_and_garbage_are_distinguished() {
        assert_eq!(
            facts_from_ffprobe_json(r#"{"streams":[]}"#, 1).unwrap(),
            None
        );
        assert!(facts_from_ffprobe_json("not json", 1).is_err());
    }

    #[test]
    fn video_probe_extensions_are_case_insensitive() {
        assert!(is_video(Path::new("clip.MP4")));
        assert!(is_video(Path::new("a/b/clip.m2ts")));
        assert!(!is_video(Path::new("photo.dng")));
        assert!(!is_video(Path::new("mp4")));
    }

    #[test]
    fn video_probe_verdict_serializes_with_a_tag() {
        let verdict = Verdict::Unanalysed {
            reason: UnanalysedReason::ProbeUnavailable {
                detail: "x".to_owned(),
            },
        };
        let json = serde_json::to_string(&verdict).unwrap();
        assert_eq!(
            json,
            r#"{"verdict":"unanalysed","reason":{"kind":"probe_unavailable","detail":"x"}}"#
        );
        assert_eq!(verdict.reason(), "probe unavailable");
    }
}
