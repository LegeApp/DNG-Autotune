//! The "Advanced options" pane's model: every `raw-autotune` command-line
//! option, generated from the CLI's own clap definition.
//!
//! The pane holds flag values, turns them back into an argument list, and
//! resolves that through [`raw_autotune::run_options_from_args`] — the same
//! parsing, bundle expansion, defaults and validation the command line uses.
//! So a setting here means exactly what the flag means there, a new CLI flag
//! appears here without GUI work, and an invalid combination is rejected
//! with the CLI's own message. A test pins that every CLI argument is either
//! in the pane or on [`MAIN_CONTROLS`].

use std::sync::Arc;

use clap::CommandFactory;
use liminalkit_ui::{Dropdown, ScrollState, TextFieldState};
use raw_autotune::RunOptions;
use raw_autotune::cli::Cli;

/// CLI arguments the pane leaves out, with the reason shown under it. Each
/// is either a main control or meaningless for a GUI batch.
pub const MAIN_CONTROLS: &[(&str, &str)] = &[
    ("inputs", "the browser selection"),
    ("output", "Output folder"),
    ("format", "Output format"),
    ("jpeg_quality", "the quality slider"),
    ("jxl_quality", "the quality slider"),
    ("no_metadata", "Strip metadata"),
    (
        "no_recursive",
        "the folder checkboxes and Include subfolders",
    ),
    ("recursive", "the folder checkboxes and Include subfolders"),
    (
        "overwrite",
        "never: the GUI suffixes a taken name (photo-2.jxl) instead",
    ),
    ("dry_run", "CLI only: it writes no images"),
    ("noise_scan", "CLI only: it writes a profile and no images"),
    (
        "no_history",
        "the GUI always records encodes and asks about earlier ones",
    ),
    (
        "skip_encoded",
        "asked when a batch starts: skip files encoded before, or encode again",
    ),
    (
        "video_report",
        "CLI only: it reports on videos and develops nothing",
    ),
    (
        "video_report_json",
        "CLI only: it reports on videos and develops nothing",
    ),
];

/// What kind of control an argument gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A switch: present or absent.
    Flag,
    /// One of a fixed set of values.
    Choice(Vec<String>),
    /// A number, path or other free value; the string names it.
    Value(String),
}

/// One CLI argument as the pane shows it.
#[derive(Debug, Clone)]
pub struct Spec {
    /// clap's id, e.g. `local_tone`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub id: String,
    /// `--local-tone`.
    pub flag: String,
    /// clap's help text, first paragraph first.
    pub help: String,
    pub kind: Kind,
    /// The CLI default, when it has one.
    pub default: Option<String>,
    /// Hidden from `--help`: diagnostics and compatibility spellings.
    pub hidden: bool,
}

/// A control's current value.
#[derive(Debug)]
pub enum Value {
    Flag(bool),
    Choice(usize),
    Text(TextFieldState),
}

/// The options [`Advanced::resolve`] produced, or the CLI's error.
pub type Resolved = Result<Arc<RunOptions>, String>;

pub struct Advanced {
    pub specs: Vec<Spec>,
    pub values: Vec<Value>,
    /// One per spec; only choice rows use theirs.
    pub dropdowns: Vec<Dropdown>,
    /// The text field with keyboard focus.
    pub focus: Option<usize>,
    pub scroll: ScrollState,
    /// Whether the pane is showing (in place of the browser).
    pub open: bool,
    cache: Option<(Vec<String>, Resolved)>,
}

/// Every CLI argument, in `--help` order with hidden ones last.
pub fn specs() -> Vec<Spec> {
    let command = Cli::command();
    let mut specs: Vec<Spec> = command
        .get_arguments()
        .filter(|arg| !arg.is_positional())
        .filter(|arg| {
            !MAIN_CONTROLS
                .iter()
                .any(|(id, _)| *id == arg.get_id().as_str())
        })
        .filter_map(|arg| {
            let flag = format!("--{}", arg.get_long()?);
            let takes_value = arg.get_action().takes_values();
            let choices: Vec<String> = arg
                .get_possible_values()
                .iter()
                .filter(|value| !value.is_hide_set())
                .map(|value| value.get_name().to_owned())
                .collect();
            let kind = if !takes_value {
                Kind::Flag
            } else if !choices.is_empty() {
                Kind::Choice(choices)
            } else {
                Kind::Value(
                    arg.get_value_names()
                        .and_then(|names| names.first())
                        .map_or_else(|| "VALUE".to_owned(), ToString::to_string),
                )
            };
            let default = takes_value
                .then(|| arg.get_default_values().first())
                .flatten()
                .map(|value| value.to_string_lossy().into_owned());
            let help = arg
                .get_long_help()
                .or_else(|| arg.get_help())
                .map(|help| help.to_string())
                .unwrap_or_default();
            Some(Spec {
                id: arg.get_id().as_str().to_owned(),
                flag,
                help,
                kind,
                default,
                hidden: arg.is_hide_set(),
            })
        })
        .collect();
    // Stable: visible arguments keep their `--help` order.
    specs.sort_by_key(|spec| spec.hidden);
    specs
}

fn default_value(spec: &Spec) -> Value {
    match &spec.kind {
        Kind::Flag => Value::Flag(false),
        Kind::Choice(choices) => Value::Choice(
            spec.default
                .as_ref()
                .and_then(|default| choices.iter().position(|choice| choice == default))
                .unwrap_or(0),
        ),
        Kind::Value(_) => {
            let mut field = TextFieldState::new();
            if let Some(default) = &spec.default {
                field.set_text(default.clone());
            }
            Value::Text(field)
        }
    }
}

impl Advanced {
    pub fn new() -> Self {
        let specs = specs();
        let values = specs.iter().map(default_value).collect();
        let dropdowns = specs.iter().map(|_| Dropdown::new()).collect();
        Self {
            specs,
            values,
            dropdowns,
            focus: None,
            scroll: ScrollState::new(),
            open: false,
            cache: None,
        }
    }

    /// Every control back to the CLI default.
    pub fn reset(&mut self) {
        self.values = self.specs.iter().map(default_value).collect();
        self.focus = None;
    }

    /// The command-line arguments the controls amount to. Only values that
    /// differ from the default are emitted, so two switches that conflict
    /// only when both are given (`--dng-color`/`--no-dng-color`) never do
    /// by accident.
    pub fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for (spec, value) in self.specs.iter().zip(&self.values) {
            match (&spec.kind, value) {
                (Kind::Flag, Value::Flag(true)) => args.push(spec.flag.clone()),
                (Kind::Choice(choices), Value::Choice(index)) => {
                    let Some(choice) = choices.get(*index) else {
                        continue;
                    };
                    if spec.default.as_deref() != Some(choice.as_str()) {
                        args.push(spec.flag.clone());
                        args.push(choice.clone());
                    }
                }
                (Kind::Value(_), Value::Text(field)) => {
                    let text = field.text().trim();
                    if !text.is_empty() && spec.default.as_deref() != Some(text) {
                        args.push(spec.flag.clone());
                        args.push(text.to_owned());
                    }
                }
                _ => {}
            }
        }
        args
    }

    /// How many controls differ from the CLI default.
    pub fn changed(&self) -> usize {
        self.args()
            .iter()
            .filter(|arg| arg.starts_with("--"))
            .count()
    }

    /// The options these controls amount to, through the CLI's parser and
    /// validation. Cached until a control changes.
    pub fn resolve(&mut self) -> Resolved {
        let args = self.args();
        if let Some((cached, resolved)) = &self.cache
            && *cached == args
        {
            return resolved.clone();
        }
        let resolved = resolve_args(&args);
        self.cache = Some((args, resolved.clone()));
        resolved
    }
}

impl Default for Advanced {
    fn default() -> Self {
        Self::new()
    }
}

/// `args` through the CLI. A GUI batch writes no summary unless `--summary`
/// asked for one: the CLI's default summary path is relative to `--output`,
/// which the GUI does not pass.
pub fn resolve_args(args: &[String]) -> Resolved {
    let mut options =
        raw_autotune::run_options_from_args(args).map_err(|error| format!("{error:#}"))?;
    if !args.iter().any(|arg| arg == "--summary") {
        options.summary_path = None;
    }
    Ok(Arc::new(options))
}

/// Short form of a help text for a row: its first sentence.
pub fn short_help(help: &str) -> &str {
    let first = help.split("\n\n").next().unwrap_or(help);
    match first.find(". ") {
        Some(end) => &first[..=end],
        None => first,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The promise the pane makes: every CLI option is either a control here
    /// or deliberately covered by a main control. A new flag fails this test
    /// until it is one or the other — it cannot silently go missing.
    #[test]
    fn every_cli_argument_is_in_the_pane_or_a_main_control() {
        let specs = specs();
        let command = Cli::command();
        for arg in command.get_arguments() {
            let id = arg.get_id().as_str();
            let covered = specs.iter().any(|spec| spec.id == id)
                || MAIN_CONTROLS.iter().any(|(main, _)| *main == id);
            assert!(covered, "CLI argument `{id}` is missing from the GUI");
        }
        // And nothing listed as a main control has gone from the CLI.
        for (id, _) in MAIN_CONTROLS {
            assert!(
                command
                    .get_arguments()
                    .any(|arg| arg.get_id().as_str() == *id),
                "MAIN_CONTROLS names `{id}`, which the CLI no longer has"
            );
        }
    }

    #[test]
    fn untouched_controls_emit_nothing_and_resolve_to_the_cli_defaults() {
        let mut advanced = Advanced::new();
        assert!(advanced.args().is_empty());
        let options = advanced.resolve().expect("defaults must validate");
        let cli = raw_autotune::run_options_from_args(Vec::<String>::new()).expect("cli");
        assert_eq!(options.preset, cli.preset);
        assert_eq!(options.local_tone, cli.local_tone);
        assert_eq!(options.highlight_method, cli.highlight_method);
        assert_eq!(options.jxl, cli.jxl);
        assert_eq!(options.jpeg, cli.jpeg);
        assert_eq!(options.summary_path, None, "no summary unless asked for");
    }

    #[test]
    fn a_changed_control_reaches_the_options() {
        let mut advanced = Advanced::new();
        let local_tone = advanced
            .specs
            .iter()
            .position(|spec| spec.id == "local_tone")
            .expect("--local-tone is a control");
        let Value::Text(field) = &mut advanced.values[local_tone] else {
            panic!("--local-tone takes a value");
        };
        field.set_text("0.5");
        let preset = advanced
            .specs
            .iter()
            .position(|spec| spec.id == "preset")
            .expect("--preset is a control");
        let Kind::Choice(choices) = &advanced.specs[preset].kind else {
            panic!("--preset is a choice");
        };
        let vivid = choices.iter().position(|c| c == "vivid").expect("vivid");
        advanced.values[preset] = Value::Choice(vivid);
        let sidecar = advanced
            .specs
            .iter()
            .position(|spec| spec.id == "sidecar")
            .expect("--sidecar is a control");
        advanced.values[sidecar] = Value::Flag(true);

        // In `--help` order.
        assert_eq!(
            advanced.args(),
            ["--preset", "vivid", "--sidecar", "--local-tone", "0.5"]
        );
        let options = advanced.resolve().expect("valid");
        assert_eq!(options.local_tone, 0.5);
        assert_eq!(options.preset, raw_autotune::Preset::Vivid);
        assert!(options.hue_sat_map.is_some(), "vivid loads its table");
        assert!(options.write_sidecar);
        assert_eq!(advanced.changed(), 3);
    }

    #[test]
    fn an_invalid_value_reports_the_cli_message() {
        let mut advanced = Advanced::new();
        let index = advanced
            .specs
            .iter()
            .position(|spec| spec.id == "sharpen")
            .expect("--sharpen");
        let Value::Text(field) = &mut advanced.values[index] else {
            panic!("--sharpen takes a value");
        };
        field.set_text("9");
        let error = advanced.resolve().expect_err("9 is out of range");
        assert!(error.contains("--sharpen"), "{error}");
        advanced.reset();
        assert!(advanced.resolve().is_ok());
    }

    #[test]
    fn a_summary_is_written_only_when_asked_for() {
        let options =
            resolve_args(&["--summary".to_owned(), "out.json".to_owned()]).expect("valid");
        assert_eq!(
            options.summary_path.as_deref(),
            Some(std::path::Path::new("out.json"))
        );
    }
}
