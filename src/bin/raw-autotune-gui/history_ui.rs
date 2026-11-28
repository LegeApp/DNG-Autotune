//! Encode history in the GUI ([`raw_autotune::history`]).
//!
//! When a batch is queued its files are looked up by content on a history
//! thread (hashing a folder of RAWs is not UI-thread work, and the browser
//! never hashes while it paints thumbnails). Files encoded before are shown
//! in place of the browser, with the date and output path of the earlier
//! encode, and the user chooses: skip them, or encode them again. Every file
//! the batch then writes is recorded, RAW or not, with the job's format and
//! quality.
//!
//! The library's batch keeps history off for the GUI
//! ([`raw_autotune::run_options_from_args`]), so each file is recorded once,
//! here, from the `FileDone` events. A database that cannot be opened is
//! reported once in the status bar and every batch starts as it would have.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};

use liminalkit_raster::Rect;
use liminalkit_text::Align;
use liminalkit_ui::{ScrollState, Tooltip, Ui};
use liminalkit_windowing::Waker;
use raw_autotune::OutputFormat;
use raw_autotune::history::{EncodeRecord, HistoryStore, SourceId, describe};

use crate::jobs::BatchItem;

/// Earlier encodes of a queued batch's files, by source path, sorted.
pub type Priors = Vec<(PathBuf, EncodeRecord)>;

/// The user's answer to "these files were encoded before".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// Start the batch without the files encoded before.
    SkipEncoded,
    /// Start the whole batch, encoding them again.
    EncodeAgain,
    /// Start nothing.
    Back,
}

/// A batch that is queued but not started: waiting for the history check,
/// or for the user's [`Choice`].
#[derive(Debug, Clone)]
pub struct QueuedBatch {
    pub items: Vec<BatchItem>,
    /// Selected JPEGs left out as RAW pairs.
    pub skipped_paired: usize,
    /// Source folders the items come from.
    pub folders: usize,
}

/// What the batch becomes once the user has chosen: `None` starts nothing.
/// Returns the batch to start and how many files were left out as encoded
/// before. Pure, so the decision is tested without a window.
pub fn decide(batch: QueuedBatch, priors: &Priors, choice: Choice) -> Option<(QueuedBatch, usize)> {
    match choice {
        Choice::Back => None,
        Choice::EncodeAgain => Some((batch, 0)),
        Choice::SkipEncoded => {
            let encoded: BTreeSet<&Path> = priors.iter().map(|(path, _)| path.as_path()).collect();
            let before = batch.items.len();
            let items: Vec<BatchItem> = batch
                .items
                .into_iter()
                .filter(|item| !encoded.contains(item.path.as_path()))
                .collect();
            let skipped = before - items.len();
            let folders = items
                .iter()
                .map(|item| item.path.parent().unwrap_or(Path::new("")))
                .collect::<BTreeSet<_>>()
                .len();
            Some((
                QueuedBatch {
                    items,
                    skipped_paired: batch.skipped_paired,
                    folders,
                },
                skipped,
            ))
        }
    }
}

/// One line per earlier encode: `IMG_0412.ARW: encoded before on …`.
pub fn prior_lines(priors: &Priors) -> Vec<String> {
    priors
        .iter()
        .map(|(path, record)| {
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            format!("{name}: {}", describe(record))
        })
        .collect()
}

enum Request {
    Lookup {
        ticket: u64,
        paths: Vec<PathBuf>,
        waker: Waker,
    },
    Record {
        source: PathBuf,
        output: PathBuf,
        format: OutputFormat,
        quality: u8,
    },
}

enum Reply {
    Found {
        ticket: u64,
        priors: Priors,
    },
    /// Shown once in the status bar.
    Note(String),
}

enum State {
    Idle,
    Checking { ticket: u64, batch: QueuedBatch },
    Asking { batch: QueuedBatch, priors: Priors },
}

/// The GUI's side of encode history: a thread that owns the store, and the
/// state of the batch it is checking.
pub struct History {
    requests: Option<Sender<Request>>,
    replies: Receiver<Reply>,
    next_ticket: u64,
    state: State,
    /// The running batch's format and quality, for its records.
    recording: Option<(OutputFormat, u8)>,
    /// The prompt's list.
    pub scroll: ScrollState,
}

impl History {
    /// The user's history. Tests get none, so they never touch it.
    pub fn new() -> Self {
        if cfg!(test) {
            Self::disabled()
        } else {
            Self::spawn(raw_autotune::history::default_database_path())
        }
    }

    /// No history: batches start at once and nothing is recorded.
    pub fn disabled() -> Self {
        let (_, replies) = channel();
        Self {
            requests: None,
            replies,
            next_ticket: 0,
            state: State::Idle,
            recording: None,
            scroll: ScrollState::new(),
        }
    }

    /// History in `database`, opened on the history thread at the first
    /// request.
    pub fn spawn(database: Option<PathBuf>) -> Self {
        let (request_tx, request_rx) = channel::<Request>();
        let (reply_tx, replies) = channel::<Reply>();
        let started = std::thread::Builder::new()
            .name("raw-autotune-history".to_owned())
            .spawn(move || serve(database, request_rx, reply_tx))
            .is_ok();
        Self {
            requests: started.then_some(request_tx),
            replies,
            next_ticket: 0,
            state: State::Idle,
            recording: None,
            scroll: ScrollState::new(),
        }
    }

    /// A batch is queued: checking, or waiting for the user.
    pub fn busy(&self) -> bool {
        !matches!(self.state, State::Idle)
    }

    /// Look `batch`'s files up. `Err` gives the batch back when there is no
    /// history thread to ask: start it as it is.
    pub fn check(&mut self, batch: QueuedBatch, waker: Waker) -> Result<(), QueuedBatch> {
        let Some(requests) = &self.requests else {
            return Err(batch);
        };
        self.next_ticket += 1;
        let ticket = self.next_ticket;
        let paths = batch.items.iter().map(|item| item.path.clone()).collect();
        if requests
            .send(Request::Lookup {
                ticket,
                paths,
                waker,
            })
            .is_err()
        {
            self.requests = None;
            return Err(batch);
        }
        self.state = State::Checking { ticket, batch };
        Ok(())
    }

    /// Drain the history thread's answers. Returns a batch to start now
    /// (nothing in it was encoded before), and a note for the status bar.
    pub fn poll(&mut self) -> (Option<QueuedBatch>, Option<String>) {
        let mut ready = None;
        let mut note = None;
        while let Ok(reply) = self.replies.try_recv() {
            match reply {
                Reply::Note(text) => note = Some(text),
                Reply::Found { ticket, priors } => {
                    let state = std::mem::replace(&mut self.state, State::Idle);
                    self.state = match state {
                        State::Checking {
                            ticket: asked,
                            batch,
                        } if asked == ticket => {
                            if priors.is_empty() {
                                ready = Some(batch);
                                State::Idle
                            } else {
                                self.scroll = ScrollState::new();
                                State::Asking { batch, priors }
                            }
                        }
                        other => other,
                    };
                }
            }
        }
        (ready, note)
    }

    /// The user answered the prompt: the batch to start, and how many files
    /// it leaves out as encoded before.
    pub fn answer(&mut self, choice: Choice) -> Option<(QueuedBatch, usize)> {
        match std::mem::replace(&mut self.state, State::Idle) {
            State::Asking { batch, priors } => decide(batch, &priors, choice),
            other => {
                // A choice can only come from the prompt; a stale one (the
                // check was answered meanwhile) changes nothing.
                self.state = other;
                None
            }
        }
    }

    /// Waiting for the user's choice.
    #[cfg(test)]
    pub fn asking(&self) -> bool {
        matches!(self.state, State::Asking { .. })
    }

    /// Whether the browser area shows the check or the prompt.
    pub fn showing(&self) -> bool {
        self.busy()
    }

    /// A batch starts with this format and quality (the JPEG quality or
    /// JPEG XL score of the slider).
    pub fn start_recording(&mut self, format: OutputFormat, quality: f32) {
        self.recording = Some((format, quality.clamp(1.0, 100.0).round() as u8));
    }

    /// `source` was encoded to `output` by the running batch.
    pub fn record(&self, source: &Path, output: &Path) {
        if let (Some(requests), Some((format, quality))) = (&self.requests, self.recording) {
            let _ = requests.send(Request::Record {
                source: source.to_path_buf(),
                output: output.to_path_buf(),
                format,
                quality,
            });
        }
    }
}

impl Default for History {
    fn default() -> Self {
        Self::new()
    }
}

/// The history thread: opens the store at the first request and answers
/// until the GUI drops its sender. A store that will not open is reported
/// once; lookups then find nothing and records are dropped.
fn serve(database: Option<PathBuf>, requests: Receiver<Request>, replies: Sender<Reply>) {
    let mut store: Option<HistoryStore> = None;
    let mut unavailable = false;
    // The last lookup's waker, to wake the UI for notes about records.
    let mut waker: Option<Waker> = None;
    // What each queued file was identified as when it was queued, so a
    // record needs no second read (and survives the file moving meanwhile).
    let mut queued: HashMap<PathBuf, SourceId> = HashMap::new();
    for request in requests {
        if store.is_none() && !unavailable {
            let opened = database
                .as_deref()
                .ok_or_else(|| "no per-user data directory".to_owned())
                .and_then(|path| HistoryStore::open(path).map_err(|e| format!("{e:#}")));
            match opened {
                Ok(opened) => store = Some(opened),
                Err(message) => {
                    unavailable = true;
                    let _ = replies.send(Reply::Note(format!(
                        "Encode history unavailable: {message}"
                    )));
                }
            }
        }
        match request {
            Request::Lookup {
                ticket,
                paths,
                waker: lookup_waker,
            } => {
                let priors = match &store {
                    Some(store) => {
                        let (ids, priors) = lookup(store, &paths);
                        queued.extend(ids);
                        priors
                    }
                    None => Priors::new(),
                };
                let _ = replies.send(Reply::Found { ticket, priors });
                lookup_waker.wake();
                waker = Some(lookup_waker);
            }
            Request::Record {
                source,
                output,
                format,
                quality,
            } => {
                let Some(store) = &store else { continue };
                let id = match queued.remove(&source) {
                    Some(id) => Ok(id),
                    None => store.identify(&source),
                };
                let recorded = id
                    .and_then(|id| store.record(&EncodeRecord::new(&id, &output, format, quality)));
                if let Err(error) = recorded {
                    let _ = replies.send(Reply::Note(format!(
                        "{} was not recorded in the encode history: {error:#}",
                        source.display()
                    )));
                    if let Some(waker) = &waker {
                        waker.wake();
                    }
                }
            }
        }
    }
}

/// Identify `paths` and find their earlier encodes, sorted by path.
/// Unreadable files are left out: the batch reports them.
fn lookup(store: &HistoryStore, paths: &[PathBuf]) -> (Vec<(PathBuf, SourceId)>, Priors) {
    let ids: Vec<(PathBuf, SourceId)> = paths
        .iter()
        .zip(store.identify_all(paths))
        .filter_map(|(path, id)| Some((path.clone(), id.ok()?)))
        .collect();
    let mut priors: Priors = ids
        .iter()
        .filter_map(|(path, id)| Some((path.clone(), store.find(&id.sha256).ok()??)))
        .collect();
    priors.sort_by(|a, b| a.0.cmp(&b.0));
    (ids, priors)
}

/// Draw the prompt in place of the browser. Returns the user's choice.
pub fn draw(
    ui: &mut Ui,
    area: Rect,
    history: &mut History,
    tooltip: &mut Tooltip,
) -> Option<Choice> {
    let theme = ui.theme;
    ui.painter.fill_rect(area, theme.background);
    let pad = ui.px(12);
    let mut y = area.y + pad;
    let full_w = (area.w - pad * 2).max(0);
    let mut row = |height: i32| {
        let rect = Rect::new(area.x + pad, y, full_w, height);
        y += height;
        rect
    };
    let mut choice = None;
    let History { state, scroll, .. } = history;
    match state {
        State::Idle => {}
        State::Checking { batch, .. } => {
            ui.heading(row(ui.px(30)), "Checking encode history…");
            ui.label(
                row(ui.px(22)),
                &format!(
                    "Looking up {} queued file(s) by content; the batch starts when this is done.",
                    batch.items.len()
                ),
                theme.text_dim,
                Align::Left,
            );
        }
        State::Asking { batch, priors } => {
            ui.heading(
                row(ui.px(30)),
                &format!(
                    "{} of {} queued files were encoded before",
                    priors.len(),
                    batch.items.len()
                ),
            );
            ui.label(
                row(ui.px(22)),
                "Matched by content, so renamed and moved files count too.",
                theme.text_dim,
                Align::Left,
            );
            y += ui.px(6);
            let buttons = Rect::new(area.x + pad, y, full_w, ui.px(32));
            y += ui.px(32) + ui.px(10);
            let gap = ui.px(8);
            let width = ((buttons.w - gap * 2) / 3).clamp(0, ui.px(200));
            let at = |i: i32| Rect::new(buttons.x + i * (width + gap), buttons.y, width, buttons.h);
            let skip = at(0);
            if ui.button(skip, &format!("Skip these {}", priors.len())) {
                choice = Some(Choice::SkipEncoded);
            }
            crate::app::tip_if_hovered(
                ui,
                tooltip,
                skip,
                "Start the batch without the files listed below.",
            );
            let again = at(1);
            if ui.button(again, "Encode all again") {
                choice = Some(Choice::EncodeAgain);
            }
            crate::app::tip_if_hovered(
                ui,
                tooltip,
                again,
                "Start the whole batch. New outputs get new names; earlier ones are kept.",
            );
            if ui.button(at(2), "Back") {
                choice = Some(Choice::Back);
            }

            let list = Rect::new(area.x + pad, y, full_w, (area.bottom() - pad - y).max(0));
            let row_h = ui.px(22);
            let lines = prior_lines(priors);
            let content = lines.len() as i32 * row_h;
            let (_, dy) = ui.input.take_scroll(list);
            if dy != 0.0 {
                scroll.scroll_by(-dy.round() as i32, list.h, content);
            }
            scroll.clamp_to(list.h, content);
            let mut inner = list;
            if ScrollState::max_offset(list.h, content) > 0 {
                inner.w -= ui.px(12);
            }
            let offset = scroll.offset();
            ui.painter.push_clip(inner);
            for (i, (line, (path, record))) in lines.iter().zip(priors.iter()).enumerate() {
                let rect = Rect::new(inner.x, inner.y + i as i32 * row_h - offset, inner.w, row_h);
                if rect.bottom() <= inner.y || rect.y >= inner.bottom() {
                    continue;
                }
                ui.label(rect, line, theme.text, Align::Left);
                crate::app::tip_if_hovered(
                    ui,
                    tooltip,
                    rect,
                    &format!("{}\n{}", path.display(), describe(record)),
                );
            }
            ui.painter.pop_clip();
            crate::app::draw_scrollbar(ui, list, scroll, content);
        }
    }
    choice
}

#[cfg(test)]
mod tests {
    use super::*;
    use raw_autotune::history::HistoryStore;
    use std::time::{Duration, Instant};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "raw-autotune-gui-history-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn batch(paths: &[&Path]) -> QueuedBatch {
        QueuedBatch {
            items: paths
                .iter()
                .map(|path| BatchItem {
                    path: path.to_path_buf(),
                    output_dir: PathBuf::from("out"),
                })
                .collect(),
            skipped_paired: 1,
            folders: 2,
        }
    }

    fn prior(dir: &Path, name: &str) -> EncodeRecord {
        let id = raw_autotune::history::SourceId {
            path: dir.join(name),
            sha256: name.to_owned(),
            size: 1,
            mtime_ns: Some(1),
            hashed: true,
        };
        EncodeRecord::at(
            &id,
            &dir.join("old.jxl"),
            OutputFormat::Jxl,
            90,
            1_793_620_000,
        )
    }

    #[test]
    fn encode_history_choice_skips_only_the_files_encoded_before() {
        let dir = PathBuf::from("/photos");
        let (a, b, c) = (
            dir.join("a/1.arw"),
            dir.join("b/2.arw"),
            dir.join("a/3.jpg"),
        );
        let priors: Priors = vec![(b.clone(), prior(&dir, "2"))];
        let queued = batch(&[&a, &b, &c]);

        let (skipped, count) = decide(queued.clone(), &priors, Choice::SkipEncoded).unwrap();
        assert_eq!(count, 1);
        let kept: Vec<&Path> = skipped.items.iter().map(|i| i.path.as_path()).collect();
        assert_eq!(kept, [a.as_path(), c.as_path()]);
        assert_eq!((skipped.folders, skipped.skipped_paired), (1, 1));

        let (again, count) = decide(queued.clone(), &priors, Choice::EncodeAgain).unwrap();
        assert_eq!((again.items.len(), count, again.folders), (3, 0, 2));

        assert!(decide(queued, &priors, Choice::Back).is_none());
    }

    #[test]
    fn encode_history_prompt_lines_name_the_file_date_and_output() {
        let dir = PathBuf::from("/photos");
        let priors: Priors = vec![(dir.join("IMG_0412.ARW"), prior(&dir, "x"))];
        let lines = prior_lines(&priors);
        let output = std::path::absolute(dir.join("old.jxl")).unwrap();
        assert_eq!(
            lines,
            [format!(
                "IMG_0412.ARW: encoded before on 2026-11-02, saved to {} (JPEG XL, score 90); \
                 that file no longer exists",
                output.display()
            )]
        );
    }

    /// Poll until the check answers, as `tick` would.
    fn settle(history: &mut History) -> (Option<QueuedBatch>, Vec<String>) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut notes = Vec::new();
        loop {
            let (ready, note) = history.poll();
            notes.extend(note);
            if ready.is_some() || matches!(history.state, State::Asking { .. }) {
                return (ready, notes);
            }
            assert!(
                Instant::now() < deadline,
                "the history thread never answered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn encode_history_queued_files_encoded_before_are_shown_renamed_and_recorded() {
        let dir = scratch("queued");
        let database = dir.join("history.sqlite3");
        let source = dir.join("IMG_0412.ARW");
        std::fs::write(&source, b"capture").unwrap();
        let fresh = dir.join("fresh.png");
        std::fs::write(&fresh, b"other").unwrap();

        // A first batch encodes the source; the GUI records it.
        let mut history = History::spawn(Some(database.clone()));
        history.check(batch(&[&source]), Waker::detached()).unwrap();
        assert!(matches!(history.state, State::Checking { .. }));
        assert!(history.showing());
        let (ready, notes) = settle(&mut history);
        assert!(ready.is_some(), "nothing was encoded before");
        assert!(notes.is_empty(), "{notes:?}");
        history.start_recording(OutputFormat::Jxl, 90.0);
        let output = dir.join("IMG_0412.jxl");
        std::fs::write(&output, b"encoded").unwrap();
        history.record(&source, &output);

        // The same content, renamed, is queued with another file. The
        // thread answers in order, so the record has landed by then.
        let renamed = dir.join("renamed.arw");
        std::fs::rename(&source, &renamed).unwrap();
        history
            .check(batch(&[&renamed, &fresh]), Waker::detached())
            .unwrap();
        assert!(settle(&mut history).0.is_none(), "expected the prompt");
        let State::Asking { priors, .. } = &history.state else {
            panic!("expected the prompt");
        };
        assert_eq!(priors.len(), 1);
        assert_eq!(priors[0].0, renamed);
        assert_eq!(
            priors[0].1.output_path,
            std::path::absolute(&output).unwrap()
        );
        assert_eq!(priors[0].1.quality, Some(90));
        assert!(prior_lines(priors)[0].starts_with("renamed.arw: encoded before on "));

        let (batch, skipped) = history.answer(Choice::SkipEncoded).unwrap();
        assert_eq!(skipped, 1);
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].path, fresh);
        assert!(!history.busy());

        // The store holds exactly the one record.
        drop(history);
        let store = HistoryStore::open(&database).unwrap();
        assert_eq!(store.len().unwrap(), 1);
    }

    #[test]
    fn encode_history_unavailable_database_starts_the_batch_with_one_note() {
        let dir = scratch("unavailable");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"a file, not a folder").unwrap();
        let source = dir.join("a.arw");
        std::fs::write(&source, b"capture").unwrap();
        let mut history = History::spawn(Some(blocker.join("history.sqlite3")));
        history.check(batch(&[&source]), Waker::detached()).unwrap();
        let (ready, notes) = settle(&mut history);
        assert_eq!(ready.map(|b| b.items.len()), Some(1));
        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("Encode history unavailable: "));

        // Disabled history hands every batch straight back.
        let mut none = History::disabled();
        assert!(none.requests.is_none());
        assert!(none.check(batch(&[&source]), Waker::detached()).is_err());
    }
}
