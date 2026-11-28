//! liminalkit front-end: folder browser, wall-to-wall thumbnail grid, fullscreen
//! viewer overlay, batch controls.
//!
//! Immediate mode over [`liminalkit_ui::Ui`]: every frame rebuilds the screen
//! from `StudioApp` state, collects [`Pending`] actions from widget clicks,
//! then applies them after the [`Ui`] borrow ends. Slow work (thumbnail and
//! viewer decoding, batch encoding, folder dialogs) runs on worker threads;
//! results arrive on channels drained in [`StudioApp::tick`], with a
//! [`liminalkit_windowing::Waker`] waking the event loop on arrival so the UI never
//! polls on a timer.
//!
//! Layout: toolbar, drives/places sidebar, a browser grid that fills the whole
//! centre, encode settings. Double-clicking a tile (or Enter on the keyboard
//! cursor) opens the viewer: a liminalview-style overlay where the image is
//! the whole window, with filename chrome and Esc to go back to the browser.
//!
//! Selection spans folders: every sidebar folder has a tri-state checkbox
//! that selects its whole subtree (walked on a background thread), and
//! tiles deselect individual files within a checked folder. A batch
//! snapshots the selection and reports by path, so browsing (and checking
//! more folders for the next batch) carries on while it runs.
//!
//! "RAW files only" narrows every listing (browser, folder walks, batch) to
//! the files the developer can decode; "Include subfolders" makes opening a
//! folder select its whole tree. "Advanced options" swaps the browser for
//! every command-line option ([`crate::advanced`]); RAW files in a batch and
//! RAW previews in the viewer develop with them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use liminalkit_raster::{Bitmap, Painter, RasterKernel, Rect, ScaleFilter, WindowBuffer};
use liminalkit_shell::{Input, KeyInput, MouseButton, Scale};
use liminalkit_text::{Align, TextStyle};
use liminalkit_ui::layout::{columns_per_row, grid_content_height, grid_item, grid_visible_range};
use liminalkit_ui::{CHECKBOX_SIZE, ScrollState, Theme, Tooltip, TooltipStyle, Ui};
use liminalkit_windowing::{CursorShape, PixelApp, Waker};

use raw_autotune::{OutputFormat, RenderOptions};

use crate::advanced::{self, Advanced, Kind, Value};
use crate::fonts::{FACE, font_set};
use crate::history_ui::{self, Choice, History, QueuedBatch};
use crate::jobs::{
    BatchItem, EncodeConfig, FileStamp, ThumbPool, TreeScan, WorkerEvent, WorkerRequest,
    list_folder, paired_raw_jpegs, spawn_batch, spawn_thumb_pool, spawn_tree_scan, spawn_worker,
    thumb_thread_count,
};
use crate::places::{
    Bookmarks, Drive, PhoneEvent, Phones, Root, RowKind, Tree, TreeRow, capacity_summary,
    mounted_drives,
};

// --- layout constants (logical pixels; scaled at draw time) ------------------

const TOOLBAR_H: i32 = 56;
const STATUS_H: i32 = 30;
/// Default side-pane widths; both panes resize by dragging their dividers.
const SIDEBAR_W: i32 = 232;
const SETTINGS_W: i32 = 296;
/// Narrowest usable side panes: sidebar rows keep a label beside their
/// 52px detail, settings keeps its buttons and sliders usable.
const SIDEBAR_MIN_W: i32 = 144;
const SETTINGS_MIN_W: i32 = 200;
/// The browser never squeezes past one tile column plus its scrollbar.
const BROWSER_MIN_W: i32 = 240;
/// Grab half-width around a divider line, each side.
const DIVIDER_GRIP: i32 = 5;
const SIDEBAR_ROW_H: i32 = 26;
/// Square browser tiles, packed edge to edge: no gaps, no tile borders.
const TILE: i32 = 200;
/// Caption strip overlaid on the tile bottom: filename over status.
const TILE_NAME_H: i32 = 24;
const TILE_STATUS_H: i32 = 22;
const ERROR_ROW_H: i32 = 22;
/// Width reserved for a scrollbar where one is showing, so the thumb never
/// paints over the content beside it.
const SCROLLBAR_W: i32 = 12;
/// Two clicks on the same tile within this long open the viewer.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);
/// Viewer zoom limits: 1.0 is fit-to-window.
const VIEWER_ZOOM_MIN: f32 = 1.0;
const VIEWER_ZOOM_MAX: f32 = 8.0;

/// How often the drive list refreshes itself.
const DRIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Decoded tiles kept across folder switches. A 256px tile is ~175 KB, so
/// this holds roughly 1800 of them.
const THUMB_CACHE_BYTES: usize = 320 * 1024 * 1024;

// --- model -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileStatus {
    Pending,
    ThumbFailed(String),
    /// In the running batch, not started yet.
    Queued,
    Encoding,
    Done {
        output: PathBuf,
        bytes: u64,
        /// Set when the output is not a plain encode: the original was
        /// copied unchanged, or the encode was forced lossless.
        note: Option<String>,
    },
    Failed(String),
    /// The batch was cancelled before this file started.
    Cancelled,
    /// A camera JPEG shadowed by a RAW pair: shown and viewable, never
    /// encoded — the RAW develops better.
    Paired,
}

/// The tile caption of a finished file: `copied` when the original went to
/// the output unchanged, `done` for an encode.
fn done_label(note: Option<&str>) -> &'static str {
    match note {
        Some(note) if note.starts_with("copied") || note.starts_with("left in place") => "copied",
        _ => "done",
    }
}

/// Short tile caption for a file's state.
fn status_label(status: &FileStatus) -> &'static str {
    match status {
        FileStatus::Pending => "pending",
        FileStatus::ThumbFailed(_) => "no thumb",
        FileStatus::Queued => "queued",
        FileStatus::Encoding => "encoding…",
        FileStatus::Done { .. } => "done",
        FileStatus::Failed(_) => "failed",
        FileStatus::Cancelled => "cancelled",
        FileStatus::Paired => "paired",
    }
}

struct PhotoEntry {
    path: PathBuf,
    /// Shared with the [`ThumbCache`], so caching costs no copy.
    thumb: Option<Rc<Bitmap>>,
    /// Browsing state only (thumbnail, pairing); batch state lives in
    /// [`BatchState::status`], keyed by path.
    status: FileStatus,
    stamp: FileStamp,
}

/// Decoded browser tiles kept across folder switches, so clicking back into
/// a folder repaints at once instead of re-decoding. Bounded by bytes; the
/// least recently shown tiles go first.
#[derive(Default)]
struct ThumbCache {
    entries: HashMap<PathBuf, CachedThumb>,
    bytes: usize,
    clock: u64,
}

struct CachedThumb {
    bitmap: Rc<Bitmap>,
    stamp: FileStamp,
    used: u64,
}

fn bitmap_bytes(bitmap: &Bitmap) -> usize {
    bitmap.pixels.len() * 4
}

impl ThumbCache {
    fn get(&mut self, path: &Path, stamp: FileStamp) -> Option<Rc<Bitmap>> {
        self.clock += 1;
        let entry = self.entries.get_mut(path)?;
        if entry.stamp != stamp {
            return None;
        }
        entry.used = self.clock;
        Some(Rc::clone(&entry.bitmap))
    }

    fn insert(&mut self, path: PathBuf, stamp: FileStamp, bitmap: Rc<Bitmap>) {
        self.clock += 1;
        self.bytes += bitmap_bytes(&bitmap);
        let cached = CachedThumb {
            bitmap,
            stamp,
            used: self.clock,
        };
        if let Some(old) = self.entries.insert(path, cached) {
            self.bytes -= bitmap_bytes(&old.bitmap);
        }
        if self.bytes > THUMB_CACHE_BYTES {
            self.evict(THUMB_CACHE_BYTES * 3 / 4);
        }
    }

    /// Drop least recently used tiles until the cache fits `target` bytes.
    fn evict(&mut self, target: usize) {
        let mut order: Vec<(u64, PathBuf)> = self
            .entries
            .iter()
            .map(|(path, entry)| (entry.used, path.clone()))
            .collect();
        order.sort_unstable_by_key(|(used, _)| *used);
        for (_, path) in order {
            if self.bytes <= target {
                break;
            }
            if let Some(entry) = self.entries.remove(&path) {
                self.bytes -= bitmap_bytes(&entry.bitmap);
            }
        }
    }
}

/// How much of a folder's tree is selected, for its sidebar checkbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderCheck {
    Empty,
    Partial,
    Full,
}

/// The multi-folder selection: photo paths grouped by folder. Paths, not
/// indices, so a re-scan or re-sort never moves the selection to the wrong
/// files, and folders other than the open one keep their picks. Folder
/// checkboxes work on whole subtrees; the map's path order keeps every
/// subtree contiguous, so subtree queries are a range scan.
#[derive(Debug, Default)]
struct Selection {
    by_folder: BTreeMap<PathBuf, BTreeSet<PathBuf>>,
    /// Selectable (non-paired) photos in a folder's whole subtree, for
    /// folders whose subtree has been walked, so a folder knows when it is
    /// fully selected. Unknown subtrees read as partly selected.
    tree_totals: HashMap<PathBuf, usize>,
    /// The folder the selection came from implicitly, by opening it. Until
    /// the user picks anything themselves, opening another folder replaces
    /// it — the single-folder workflow. Any explicit change clears this.
    implicit: Option<PathBuf>,
}

fn folder_of(path: &Path) -> &Path {
    path.parent().unwrap_or_else(|| Path::new(""))
}

impl Selection {
    fn contains(&self, path: &Path) -> bool {
        self.by_folder
            .get(folder_of(path))
            .is_some_and(|files| files.contains(path))
    }

    fn insert(&mut self, path: PathBuf) {
        self.implicit = None;
        self.by_folder
            .entry(folder_of(&path).to_path_buf())
            .or_default()
            .insert(path);
    }

    fn remove(&mut self, path: &Path) {
        self.implicit = None;
        let dir = folder_of(path);
        if let Some(files) = self.by_folder.get_mut(dir) {
            files.remove(path);
            if files.is_empty() {
                self.by_folder.remove(dir);
            }
        }
    }

    fn toggle(&mut self, path: &Path) {
        if self.contains(path) {
            self.remove(path);
        } else {
            self.insert(path.to_path_buf());
        }
    }

    fn replace_folder(&mut self, dir: &Path, files: Vec<PathBuf>) {
        if files.is_empty() {
            self.by_folder.remove(dir);
        } else {
            self.by_folder
                .insert(dir.to_path_buf(), files.into_iter().collect());
        }
    }

    /// The selected folders at or below `dir`.
    fn subtree<'a>(
        &'a self,
        dir: &'a Path,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a BTreeSet<PathBuf>)> + 'a {
        self.by_folder
            .range::<Path, _>((Bound::Included(dir), Bound::Unbounded))
            .take_while(move |(folder, _)| folder.starts_with(dir))
    }

    /// Selected photos at or below `dir`.
    fn in_tree(&self, dir: &Path) -> usize {
        self.subtree(dir).map(|(_, files)| files.len()).sum()
    }

    /// Deselect everything at or below `dir`.
    fn clear_tree(&mut self, dir: &Path) {
        self.implicit = None;
        let folders: Vec<PathBuf> = self.subtree(dir).map(|(f, _)| f.clone()).collect();
        for folder in folders {
            self.by_folder.remove(&folder);
        }
    }

    /// Select everything a recursive walk found, replacing whatever was
    /// selected under its root.
    fn select_tree(&mut self, scan: TreeScan) {
        self.clear_tree(&scan.root);
        for (folder, files) in scan.folders {
            self.replace_folder(&folder, files);
        }
        self.tree_totals.extend(scan.totals);
    }

    fn clear(&mut self) {
        self.implicit = None;
        self.by_folder.clear();
    }

    /// Keep only the selected photos `keep` accepts. Subtree totals were
    /// counted under the old rule, so they are forgotten: folders read as
    /// partly selected until walked again.
    fn retain(&mut self, keep: impl Fn(&Path) -> bool) {
        for files in self.by_folder.values_mut() {
            files.retain(|path| keep(path));
        }
        self.by_folder.retain(|_, files| !files.is_empty());
        self.tree_totals.clear();
    }

    /// Opening `dir` selects its photos when nothing was picked explicitly:
    /// an untouched auto-selection follows the open folder. Returns whether
    /// it did.
    fn adopt_implicitly(&mut self, dir: &Path, files: Vec<PathBuf>) -> bool {
        if self.implicit.is_none() && !self.by_folder.is_empty() {
            return false;
        }
        if let Some(previous) = self.implicit.take() {
            self.by_folder.remove(&previous);
        }
        self.replace_folder(dir, files);
        self.implicit = Some(dir.to_path_buf());
        true
    }

    /// A plain listing of `dir` found `count` selectable photos; with no
    /// subfolders, that is its whole tree.
    fn note_listing(&mut self, dir: &Path, count: usize, has_subfolders: bool) {
        if !has_subfolders {
            self.tree_totals.insert(dir.to_path_buf(), count);
        }
    }

    fn file_count(&self) -> usize {
        self.by_folder.values().map(BTreeSet::len).sum()
    }

    fn folder_count(&self) -> usize {
        self.by_folder.len()
    }

    /// Selected photos directly inside `dir`.
    fn in_folder(&self, dir: &Path) -> usize {
        self.by_folder.get(dir).map_or(0, BTreeSet::len)
    }

    fn folder_check(&self, dir: &Path) -> FolderCheck {
        self.check_with(dir, self.in_tree(dir))
    }

    /// [`Self::folder_check`] for a caller that already counted the
    /// selected photos in `dir`'s tree.
    fn check_with(&self, dir: &Path, selected: usize) -> FolderCheck {
        if selected == 0 {
            FolderCheck::Empty
        } else if self
            .tree_totals
            .get(dir)
            .is_some_and(|&total| selected >= total)
        {
            FolderCheck::Full
        } else {
            FolderCheck::Partial
        }
    }

    fn folders(&self) -> impl Iterator<Item = (&PathBuf, &BTreeSet<PathBuf>)> {
        self.by_folder.iter()
    }
}

/// "12 selected" or "4 folders selected · 312 photos".
fn selection_summary(files: usize, folders: usize) -> String {
    match (files, folders) {
        (0, _) => "nothing selected".to_owned(),
        (files, 0 | 1) => format!("{files} selected"),
        (files, folders) => format!("{folders} folders selected · {files} photos"),
    }
}

#[derive(Default)]
struct BatchState {
    total: usize,
    finished: usize,
    running: bool,
    errors: Vec<(PathBuf, String)>,
    /// Files in flight, in start order: the batch encodes several at once.
    working: Vec<PathBuf>,
    /// Selected files skipped as RAW-shadowed JPEG pairs.
    skipped_paired: usize,
    /// Queued files left out because they were encoded before.
    skipped_encoded: usize,
    /// Per-file batch state by path, so tiles show it in whichever folder
    /// is open. Cleared when the next batch starts.
    status: HashMap<PathBuf, FileStatus>,
    done: usize,
    /// Files the batch never started because it was cancelled.
    cancelled: usize,
    cancel: Option<Arc<AtomicBool>>,
    cancelling: bool,
    /// Source folders the batch draws from.
    folders: usize,
    /// Set when the batch starts; `None` until the first batch.
    started: Option<Instant>,
    /// Wall time, frozen when the batch finishes.
    elapsed: Option<Duration>,
    input_bytes: u64,
    output_bytes: u64,
}

impl BatchState {
    fn elapsed(&self) -> Duration {
        self.elapsed
            .or_else(|| self.started.map(|at| at.elapsed()))
            .unwrap_or_default()
    }

    /// Estimated time left, once at least one file has finished.
    fn remaining(&self) -> Option<Duration> {
        if !self.running || self.finished == 0 || self.finished >= self.total {
            return None;
        }
        let left = (self.total - self.finished) as u32;
        Some(self.elapsed() / self.finished as u32 * left)
    }
}

/// How a report line is coloured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Dim,
    Good,
    Alarm,
}

/// The batch report under the progress meter: live progress while running,
/// then elapsed time, counts and sizes once finished. Empty before the
/// first batch; replaced when the next one starts.
fn batch_report(batch: &BatchState) -> Vec<(String, Tone)> {
    let mut lines = Vec::new();
    if batch.started.is_none() {
        return lines;
    }
    let elapsed = batch.elapsed();
    if batch.running {
        if let Some(working) = working_summary(&batch.working) {
            lines.push((format!("Working on {working}"), Tone::Dim));
        }
        let mut timing = format!("Elapsed {}", format_duration(elapsed));
        if let Some(left) = batch.remaining() {
            timing.push_str(&format!(" · ~{} left", format_duration(left)));
        }
        lines.push((timing, Tone::Dim));
        if batch.cancelling {
            lines.push(("Stopping after the files in flight…".to_owned(), Tone::Dim));
        }
        return lines;
    }
    if batch.total == 0 {
        if batch.skipped_paired > 0 {
            lines.push((
                format!(
                    "Nothing to encode: {} selected JPEG(s) are RAW pairs",
                    batch.skipped_paired
                ),
                Tone::Dim,
            ));
        }
        if batch.skipped_encoded > 0 {
            lines.push((
                format!(
                    "Nothing to encode: {} file(s) skipped as encoded before",
                    batch.skipped_encoded
                ),
                Tone::Dim,
            ));
        }
        return lines;
    }
    let failed = batch.errors.len();
    let verb = if batch.cancelled > 0 {
        "Cancelled after"
    } else {
        "Finished in"
    };
    let tone = if failed > 0 { Tone::Alarm } else { Tone::Good };
    lines.push((format!("{verb} {}", format_duration(elapsed)), tone));
    let mut counts = format!("{} done · {failed} failed", batch.done);
    if batch.skipped_paired > 0 {
        counts.push_str(&format!(" · {} skipped (RAW pair)", batch.skipped_paired));
    }
    if batch.skipped_encoded > 0 {
        counts.push_str(&format!(
            " · {} skipped (encoded before)",
            batch.skipped_encoded
        ));
    }
    if batch.cancelled > 0 {
        counts.push_str(&format!(" · {} cancelled", batch.cancelled));
    }
    if batch.folders > 1 {
        counts.push_str(&format!(" · {} folders", batch.folders));
    }
    lines.push((counts, Tone::Dim));
    if batch.done > 0 {
        let done = batch.done as u64;
        let per_photo = elapsed / batch.done as u32;
        lines.push((
            format!(
                "Avg {} per photo · {} each",
                format_bytes(batch.output_bytes / done),
                format_duration(per_photo)
            ),
            Tone::Dim,
        ));
        if batch.input_bytes > 0 {
            let percent = batch.output_bytes as f64 * 100.0 / batch.input_bytes as f64;
            lines.push((
                format!(
                    "Total {} from {} ({percent:.0}%)",
                    format_bytes(batch.output_bytes),
                    format_bytes(batch.input_bytes)
                ),
                Tone::Dim,
            ));
        }
    }
    lines
}

/// `0.8 s`, `12 s`, `3m 12s`, `1h 05m`.
fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1} s")
    } else if secs < 60.0 {
        format!("{secs:.0} s")
    } else if secs < 3600.0 {
        let whole = secs as u64;
        format!("{}m {:02}s", whole / 60, whole % 60)
    } else {
        let whole = secs as u64;
        format!("{}h {:02}m", whole / 3600, (whole % 3600) / 60)
    }
}

/// Decimal byte sizes, as file managers show them: `2.4 MB`.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The grid geometry the last browser frame laid out, kept so arrow-key
/// navigation can step by row and reveal the cursor afterwards, and so the
/// visible tiles' thumbnails can jump the queue.
#[derive(Debug, Clone, Copy)]
struct GridGeom {
    columns: usize,
    tile_h: i32,
    viewport_h: i32,
    /// Index range of the tiles on screen.
    visible: (usize, usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DialogKind {
    Source,
    Output,
}

struct DialogResult {
    kind: DialogKind,
    picked: Option<PathBuf>,
}

/// Actions collected while drawing, applied once the [`Ui`] borrow ends.
enum Pending {
    OpenFolder(PathBuf),
    /// A phone row: import its new files into this folder, then browse it.
    ImportPhone(PathBuf),
    /// "Rescan drives" also looks for phones again.
    RescanPhones,
    TileClick(usize),
    ToggleSelect(usize),
    OpenViewer(usize),
    CloseViewer,
    ViewerStep(i32),
    PickSource,
    PickOutput,
    StartBatch,
    CancelBatch,
    SelectAll,
    SelectNone,
    /// A sidebar folder checkbox: select the whole folder, or clear it.
    ToggleFolder(PathBuf),
    /// Clear the selection in every folder.
    ClearSelection,
    /// The answer to "these files were encoded before".
    History(Choice),
}

pub struct StudioApp {
    text: liminalkit_text::TextCache,
    kernel: RasterKernel,
    input: Input,
    waker: Waker,

    source_dir: Option<PathBuf>,
    files: Vec<PhotoEntry>,
    selection: Selection,
    thumb_cache: ThumbCache,
    /// Recursive folder-checkbox walks in flight, by root, with their
    /// cancel flags.
    tree_scans: HashMap<PathBuf, Arc<AtomicBool>>,
    /// A one-off message for the status bar (a walk that hit its limits).
    notice: Option<String>,
    /// Bumped on every folder open, so thumbnail prioritisation knows the
    /// visible range belongs to a new listing.
    folder_epoch: u64,
    /// The `(epoch, first, last)` visible range last pushed to the front of
    /// the thumbnail queue.
    prioritized: Option<(u64, usize, usize)>,
    /// Keyboard cursor in the grid; also what the viewer shows.
    cursor: Option<usize>,
    /// Last tile click, for double-click detection, with the implicit
    /// selection as it was before that click.
    last_click: Option<(usize, Instant, Option<PathBuf>)>,
    viewer_open: bool,
    viewer_index: Option<usize>,
    viewer_image: Option<Bitmap>,
    viewer_dims: Option<(u32, u32)>,
    viewer_loading: bool,
    viewer_error: Option<String>,
    /// The autotune setting the shown image was developed with, so toggling
    /// autotune re-develops instead of showing a stale image.
    viewer_autotune: bool,
    /// The advanced arguments the shown RAW was developed with, for the same
    /// reason.
    viewer_args: Vec<String>,
    viewer_zoom: f32,
    /// Pan offset in physical pixels from the centred position.
    viewer_pan: (i32, i32),
    /// Cursor position on the previous frame while panning, if panning.
    viewer_pan_from: Option<(i32, i32)>,
    tooltip: Tooltip,
    grid_geom: GridGeom,
    /// Side-pane widths in logical pixels, changed by divider drags.
    sidebar_w: f32,
    settings_w: f32,
    /// An in-progress divider drag, if the button is held on one.
    divider_drag: Option<DividerDrag>,
    /// Last browser frame's divider bands, for the hover cursor. `None`
    /// while the viewer owns the window.
    divider_geom: Option<DividerGeom>,

    autotune: bool,
    format: OutputFormat,
    quality: f32,
    /// List, walk and batch RAW files only.
    raw_only: bool,
    /// Opening a folder selects its whole tree, not just its own photos.
    include_subfolders: bool,
    /// Every command-line option, for RAW development.
    advanced: Advanced,
    /// "Strip metadata": drop EXIF/XMP from the outputs.
    strip_metadata: bool,
    /// A batch drawing from several folders mirrors their structure under
    /// the output folder instead of mixing them.
    mirror_folders: bool,
    output_dir: PathBuf,
    batch: BatchState,
    /// Encode history: checks queued batches, records finished files.
    history: History,

    drives: Vec<Drive>,
    /// Connected phones and the running import, if any.
    phones: Phones,
    /// Home, Desktop and media folders, resolved once.
    places: Vec<Root>,
    bookmarks: Bookmarks,
    tree: Tree,
    drives_refreshed: Instant,

    grid_scroll: ScrollState,
    sidebar_scroll: ScrollState,
    error_scroll: ScrollState,

    request_tx: Sender<WorkerRequest>,
    thumb_pool: ThumbPool,
    /// Batches report on the worker event channel, through the forwarder.
    event_tx: Sender<WorkerEvent>,
    /// Worker events, forwarded from the worker's own channel by a thread
    /// that also wakes the event loop, so `tick` only drains when told.
    event_rx: Receiver<WorkerEvent>,
    worker_rx: Option<Receiver<WorkerEvent>>,
    forward_tx: Option<Sender<WorkerEvent>>,
    dialog_rx: Receiver<DialogResult>,
    dialog_tx: Sender<DialogResult>,
    dialog_open: bool,

    modifiers: liminalkit_shell::Modifiers,
    pending_title: Option<String>,
    exit: bool,
    // Hold the worker thread handle so it joins on exit; never polled.
    #[allow(dead_code)]
    worker: Option<std::thread::JoinHandle<()>>,
    // Thumbnail pool handles, held for the same reason.
    #[allow(dead_code)]
    thumb_workers: Vec<std::thread::JoinHandle<()>>,
    /// The running (or last) batch thread, joined once it reports done.
    batch_thread: Option<std::thread::JoinHandle<()>>,
}

impl StudioApp {
    pub fn new() -> Self {
        let (request_tx, worker_rx, pool_tx, worker) = spawn_worker();
        let event_tx = pool_tx.clone();
        let (thumb_pool, thumb_workers) = spawn_thumb_pool(pool_tx, thumb_thread_count());
        let (forward_tx, event_rx) = channel::<WorkerEvent>();
        let (dialog_tx, dialog_rx) = channel::<DialogResult>();
        Self {
            text: liminalkit_text::TextCache::new(font_set()),
            kernel: RasterKernel::new(),
            input: Input::new(),
            waker: Waker::detached(),
            source_dir: None,
            files: Vec::new(),
            selection: Selection::default(),
            thumb_cache: ThumbCache::default(),
            tree_scans: HashMap::new(),
            notice: None,
            folder_epoch: 0,
            prioritized: None,
            cursor: None,
            last_click: None,
            viewer_open: false,
            viewer_index: None,
            viewer_image: None,
            viewer_dims: None,
            viewer_loading: false,
            viewer_error: None,
            viewer_autotune: true,
            viewer_args: Vec::new(),
            viewer_zoom: VIEWER_ZOOM_MIN,
            viewer_pan: (0, 0),
            viewer_pan_from: None,
            tooltip: Tooltip::new(),
            grid_geom: GridGeom {
                columns: 1,
                tile_h: 1,
                viewport_h: 1,
                visible: (0, 0),
            },
            sidebar_w: SIDEBAR_W as f32,
            settings_w: SETTINGS_W as f32,
            divider_drag: None,
            divider_geom: None,
            autotune: true,
            format: OutputFormat::Jxl,
            // The CLI's JPEG XL default: visually transparent at normal
            // viewing, which is what a RAW archive wants.
            quality: f32::from(raw_autotune::JxlSettings::archive().quality),
            raw_only: false,
            include_subfolders: false,
            advanced: Advanced::new(),
            strip_metadata: false,
            mirror_folders: true,
            output_dir: default_output_dir(),
            batch: BatchState::default(),
            history: History::new(),
            drives: mounted_drives(),
            phones: Phones::new(raw_autotune::phone::default_import_base()),
            places: user_places(),
            bookmarks: Bookmarks::load(bookmark_file()),
            tree: Tree::new(),
            drives_refreshed: Instant::now(),
            grid_scroll: ScrollState::new(),
            sidebar_scroll: ScrollState::new(),
            error_scroll: ScrollState::new(),
            request_tx,
            thumb_pool,
            event_tx,
            event_rx,
            worker_rx: Some(worker_rx),
            forward_tx: Some(forward_tx),
            dialog_rx,
            dialog_tx,
            dialog_open: false,
            modifiers: liminalkit_shell::Modifiers::default(),
            pending_title: None,
            exit: false,
            worker: Some(worker),
            thumb_workers,
            batch_thread: None,
        }
    }

    fn selected_count(&self) -> usize {
        self.selection.file_count()
    }

    /// Select every photo in the open folder (an explicit pick).
    fn select_all(&mut self) {
        for entry in &self.files {
            self.selection.insert(entry.path.clone());
        }
    }

    /// Deselect the open folder; other folders keep their picks.
    fn select_none(&mut self) {
        for entry in &self.files {
            self.selection.remove(&entry.path);
        }
    }

    fn refresh_phones(&mut self) {
        let waker = self.waker.clone();
        self.phones.refresh(move || waker.wake());
    }

    fn open_folder(&mut self, dir: PathBuf) {
        let listing = list_folder(&dir, self.raw_only);
        // RAW+JPEG pairs: the JPEG is shown but never encoded, so it starts
        // deselected with its pairing visible on the tile.
        let selectable = listing.selectable();
        let has_subfolders = !listing.subfolders.is_empty();
        self.selection
            .note_listing(&dir, selectable.len(), has_subfolders);
        let adopted = self.selection.adopt_implicitly(&dir, selectable);
        // "Include subfolders": an opened folder that took the selection
        // takes its whole tree, through the same walk its sidebar checkbox
        // runs.
        if adopted && has_subfolders && self.include_subfolders {
            self.scan_tree(&dir);
        }
        let cache = &mut self.thumb_cache;
        self.files = listing
            .photos
            .into_iter()
            .map(|(path, stamp)| {
                let status = if listing.paired.contains(&path) {
                    FileStatus::Paired
                } else {
                    FileStatus::Pending
                };
                let thumb = cache.get(&path, stamp);
                PhotoEntry {
                    path,
                    thumb,
                    status,
                    stamp,
                }
            })
            .collect();
        self.tree.reveal(&dir);
        self.source_dir = Some(dir.clone());
        self.cursor = if self.files.is_empty() { None } else { Some(0) };
        self.last_click = None;
        self.viewer_open = false;
        self.viewer_index = None;
        self.viewer_image = None;
        self.viewer_dims = None;
        self.viewer_error = None;
        self.viewer_loading = false;
        self.viewer_zoom = VIEWER_ZOOM_MIN;
        self.viewer_pan = (0, 0);
        self.viewer_pan_from = None;
        self.grid_scroll = ScrollState::new();
        self.folder_epoch += 1;
        self.prioritized = None;
        self.pending_title = Some(format!("raw-autotune — {}", dir.display()));
        // Queue thumbnails for every tile the cache could not fill, dropping
        // any still queued for the previous folder. The first frame moves
        // the visible tiles to the front of the queue.
        self.thumb_pool.clear();
        self.thumb_pool.request_all(
            self.files
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.thumb.is_none())
                .map(|(index, entry)| (index, entry.path.clone())),
        );
    }

    /// A sidebar folder checkbox, recursive through the folder tree: a fully
    /// selected tree clears; an empty or partly selected one selects every
    /// photo in it (RAW-paired JPEGs excepted, as when opening a folder)
    /// once a background walk has listed them. Clicking a folder still
    /// being walked cancels the walk.
    fn toggle_folder(&mut self, dir: &Path) {
        self.notice = None;
        if let Some(cancel) = self.tree_scans.remove(dir) {
            cancel.store(true, Ordering::Relaxed);
            return;
        }
        if self.selection.folder_check(dir) == FolderCheck::Full {
            self.selection.clear_tree(dir);
            return;
        }
        self.scan_tree(dir);
    }

    /// Walk `dir`'s tree on a background thread; the result selects it.
    fn scan_tree(&mut self, dir: &Path) {
        if self.tree_scans.contains_key(dir) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        match spawn_tree_scan(
            dir.to_path_buf(),
            self.event_tx.clone(),
            Arc::clone(&cancel),
            self.raw_only,
        ) {
            Ok(()) => {
                self.tree_scans.insert(dir.to_path_buf(), cancel);
            }
            Err(message) => self.notice = Some(message),
        }
    }

    /// "RAW files only" changed: drop non-RAW picks when it came on, cancel
    /// walks counted under the old rule, and re-list the open folder.
    fn raw_only_changed(&mut self) {
        for cancel in self.tree_scans.values() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.tree_scans.clear();
        if self.raw_only {
            self.selection.retain(crate::jobs::is_raw);
        }
        if let Some(dir) = self.source_dir.clone() {
            self.open_folder(dir);
        }
    }

    /// "Include subfolders" came on: the open folder takes its whole tree,
    /// as if it had just been opened.
    fn include_subfolders_changed(&mut self) {
        if self.include_subfolders
            && let Some(dir) = self.source_dir.clone()
        {
            self.scan_tree(&dir);
        }
    }

    /// The RAW develop settings for a batch or the viewer: the advanced
    /// options with the main controls applied on top.
    fn raw_options(&mut self) -> Result<raw_autotune::RunOptions, String> {
        let mut options = (*self.advanced.resolve()?).clone();
        options.format = self.format;
        let quality = self.quality.clamp(1.0, 100.0).round() as u8;
        options.jxl.quality = quality;
        options.jpeg.quality = quality;
        options.write_metadata = !self.strip_metadata;
        options.output_dir = self.output_dir.clone();
        // Output names are claimed before the develop (suffixed when taken),
        // so the library writes into its claim rather than skipping it.
        options.overwrite = true;
        Ok(options)
    }

    /// Move the thumbnails of the tiles on screen (plus a row either side)
    /// to the front of the pool's queue, once per new visible range.
    fn prioritize_visible(&mut self) {
        let (first, last) = self.grid_geom.visible;
        let key = (self.folder_epoch, first, last);
        if first >= last || self.prioritized == Some(key) {
            return;
        }
        self.prioritized = Some(key);
        let columns = self.grid_geom.columns.max(1);
        let from = first.saturating_sub(columns);
        let to = (last + columns).min(self.files.len());
        let wanted: Vec<PathBuf> = self
            .files
            .get(from..to)
            .unwrap_or(&[])
            .iter()
            .filter(|entry| {
                entry.thumb.is_none() && !matches!(entry.status, FileStatus::ThumbFailed(_))
            })
            .map(|entry| entry.path.clone())
            .collect();
        self.thumb_pool.prioritize(&wanted);
    }

    fn open_viewer(&mut self, index: usize) {
        if index >= self.files.len() {
            return;
        }
        self.viewer_open = true;
        self.request_viewer(index);
    }

    fn request_viewer(&mut self, index: usize) {
        let Some(entry) = self.files.get(index) else {
            return;
        };
        self.cursor = Some(index);
        self.viewer_zoom = VIEWER_ZOOM_MIN;
        self.viewer_pan = (0, 0);
        self.viewer_pan_from = None;
        let path = entry.path.clone();
        let args = self.advanced.args();
        // Reopening the image already shown is a no-op, not a re-develop —
        // unless autotune or the advanced options changed since it was
        // developed.
        if self.viewer_index == Some(index)
            && self.viewer_image.is_some()
            && self.viewer_autotune == self.autotune
            && self.viewer_args == args
        {
            return;
        }
        // RAW previews develop with the advanced options; when those do not
        // validate, with the automatic profile (the pane shows the error).
        let render = self
            .raw_options()
            .ok()
            .map(|options| Arc::new(RenderOptions::from_run_options(&options)));
        self.viewer_index = Some(index);
        self.viewer_image = None;
        self.viewer_dims = None;
        self.viewer_error = None;
        self.viewer_loading = true;
        self.viewer_autotune = self.autotune;
        self.viewer_args = args;
        let _ = self.request_tx.send(WorkerRequest::Preview {
            index,
            path,
            autotune: self.autotune,
            render,
        });
    }

    fn toggle_select(&mut self, index: usize) {
        let Some(entry) = self.files.get(index) else {
            return;
        };
        self.selection.toggle(&entry.path);
        self.cursor = Some(index);
    }

    /// A folder picker on its own thread: `rfd` blocks, and the event loop
    /// must keep painting underneath. The result arrives on `dialog_rx` and
    /// wakes the loop, mirroring image-viewer's dialog worker pattern.
    fn open_dialog(&mut self, kind: DialogKind) {
        if self.dialog_open {
            return;
        }
        self.dialog_open = true;
        let start = match kind {
            DialogKind::Source => self.source_dir.clone(),
            DialogKind::Output => Some(self.output_dir.clone()),
        };
        let title = match kind {
            DialogKind::Source => "Choose source folder",
            DialogKind::Output => "Choose output folder",
        };
        let sender = self.dialog_tx.clone();
        let waker = self.waker.clone();
        std::thread::Builder::new()
            .name("raw-autotune-dialog".to_owned())
            .spawn(move || {
                let mut dialog = rfd::FileDialog::new().set_title(title);
                if let Some(dir) = start {
                    dialog = dialog.set_directory(dir);
                }
                let picked = dialog.pick_folder();
                let _ = sender.send(DialogResult { kind, picked });
                waker.wake();
            })
            .ok();
    }

    /// Snapshot the selection — every folder — into a batch and start it on
    /// its own thread. The previous batch's report and tile states clear.
    fn start_batch(&mut self) {
        if self.batch.running || self.history.busy() {
            return;
        }
        // A JPEG whose RAW is in the same batch is skipped — the RAW always
        // develops better — even if the JPEG was re-selected by hand. Pairs
        // are judged within the selection, so no folder is re-read here.
        let selected: Vec<PathBuf> = self
            .selection
            .folders()
            .flat_map(|(_, files)| files.iter().cloned())
            .collect();
        let paired = paired_raw_jpegs(&selected);
        let dirs: Vec<&Path> = self
            .selection
            .folders()
            .map(|(dir, _)| dir.as_path())
            .collect();
        let mirror = self.mirror_folders && dirs.len() > 1;
        let root = if mirror { common_ancestor(&dirs) } else { None };
        let mut items = Vec::new();
        let mut folders = 0;
        for (dir, files) in self.selection.folders() {
            let output_dir = if mirror {
                self.output_dir
                    .join(mirrored_subfolder(dir, root.as_deref()))
            } else {
                self.output_dir.clone()
            };
            let before = items.len();
            items.extend(
                files
                    .iter()
                    .filter(|path| !paired.contains(*path))
                    .map(|path| BatchItem {
                        path: path.clone(),
                        output_dir: output_dir.clone(),
                    }),
            );
            if items.len() > before {
                folders += 1;
            }
        }
        let skipped_paired = selected.len() - items.len();
        let queued = QueuedBatch {
            items,
            skipped_paired,
            folders,
        };
        // Earlier encodes are looked up (by content, off the UI thread) now
        // that files are queued; the batch starts once that answers.
        if queued.items.is_empty() {
            self.launch_batch(queued, 0);
        } else if let Err(queued) = self.history.check(queued, self.waker.clone()) {
            self.launch_batch(queued, 0);
        }
    }

    /// Start a queued batch (see [`Self::start_batch`]).
    fn launch_batch(&mut self, queued: QueuedBatch, skipped_encoded: usize) {
        let QueuedBatch {
            items,
            skipped_paired,
            folders,
        } = queued;
        self.batch = BatchState {
            total: items.len(),
            running: !items.is_empty(),
            skipped_paired,
            skipped_encoded,
            folders,
            status: items
                .iter()
                .map(|item| (item.path.clone(), FileStatus::Queued))
                .collect(),
            started: Some(Instant::now()),
            ..BatchState::default()
        };
        if items.is_empty() {
            self.batch.elapsed = Some(Duration::ZERO);
            return;
        }
        let raw = match self.raw_options() {
            Ok(options) => Arc::new(options),
            Err(message) => {
                self.batch.running = false;
                self.batch.elapsed = Some(Duration::ZERO);
                self.batch.status.clear();
                self.batch
                    .errors
                    .push((PathBuf::from("Advanced options"), message));
                return;
            }
        };
        let config = EncodeConfig {
            format: self.format,
            quality: self.quality,
            autotune: self.autotune,
            strip_metadata: self.strip_metadata,
            raw,
        };
        self.history.start_recording(config.format, config.quality);
        let cancel = Arc::new(AtomicBool::new(false));
        match spawn_batch(
            items,
            config,
            self.event_tx.clone(),
            Arc::clone(&cancel),
            Some(self.thumb_pool.lanes()),
        ) {
            Ok(handle) => {
                self.batch.cancel = Some(cancel);
                self.batch_thread = Some(handle);
            }
            Err(message) => {
                self.batch.running = false;
                self.batch.elapsed = Some(Duration::ZERO);
                self.batch.status.clear();
                self.batch.errors.push((PathBuf::from("batch"), message));
            }
        }
    }

    fn handle_worker_event(&mut self, event: WorkerEvent) {
        match event {
            // Answers are matched by path as well as row: a decode already
            // running when the folder switched reports for the old folder.
            WorkerEvent::ThumbDone { index, path, image } => {
                if let Some(entry) = self.files.get_mut(index).filter(|e| e.path == path) {
                    let bitmap = Rc::new(image);
                    entry.thumb = Some(Rc::clone(&bitmap));
                    if matches!(entry.status, FileStatus::ThumbFailed(_)) {
                        entry.status = FileStatus::Pending;
                    }
                    self.thumb_cache.insert(path, entry.stamp, bitmap);
                }
            }
            WorkerEvent::ThumbFailed {
                index,
                path,
                message,
            } => {
                if let Some(entry) = self.files.get_mut(index).filter(|e| e.path == path) {
                    // A later ThumbDone for the same index clears this; a
                    // pairing mark is never a thumbnail verdict.
                    if entry.thumb.is_none() && !matches!(entry.status, FileStatus::Paired) {
                        entry.status = FileStatus::ThumbFailed(message);
                    }
                }
            }
            WorkerEvent::PreviewDone { index, path, image } => {
                if self.viewer_index == Some(index)
                    && self.files.get(index).is_some_and(|e| e.path == path)
                {
                    self.viewer_dims = Some((image.width, image.height));
                    self.viewer_image = Some(image);
                    self.viewer_loading = false;
                }
            }
            WorkerEvent::PreviewFailed {
                index,
                path,
                message,
            } => {
                if self.viewer_index == Some(index)
                    && self.files.get(index).is_some_and(|e| e.path == path)
                {
                    self.viewer_error = Some(message);
                    self.viewer_loading = false;
                }
            }
            WorkerEvent::FileStarted { path } => {
                self.batch.status.insert(path.clone(), FileStatus::Encoding);
                self.batch.working.push(path);
            }
            WorkerEvent::FileDone {
                path,
                output,
                input_bytes,
                output_bytes,
                note,
            } => {
                self.batch.working.retain(|p| *p != path);
                self.batch.finished += 1;
                self.batch.done += 1;
                self.batch.input_bytes += input_bytes;
                self.batch.output_bytes += output_bytes;
                // The history is of encodes: a file copied unchanged was not
                // encoded, and "encoded before" would be untrue of it.
                if done_label(note.as_deref()) == "done" {
                    self.history.record(&path, &output);
                }
                self.batch.status.insert(
                    path,
                    FileStatus::Done {
                        output,
                        bytes: output_bytes,
                        note,
                    },
                );
            }
            WorkerEvent::FileError { path, message } => {
                self.batch.working.retain(|p| *p != path);
                self.batch.finished += 1;
                self.batch
                    .status
                    .insert(path.clone(), FileStatus::Failed(message.clone()));
                self.batch.errors.push((path, message));
            }
            WorkerEvent::TreeScanned(scan) => {
                // A walk the user cancelled (by clicking again) is dropped.
                if self.tree_scans.remove(&scan.root).is_none() {
                    return;
                }
                if scan.truncated {
                    let found: usize = scan.folders.iter().map(|(_, files)| files.len()).sum();
                    self.notice = Some(format!(
                        "{} is too large to select whole: selected the first {found} photos",
                        scan.root.display()
                    ));
                }
                self.selection.select_tree(scan);
            }
            WorkerEvent::BatchFinished { cancelled } => {
                self.batch.running = false;
                self.batch.working.clear();
                self.batch.cancelled = cancelled;
                self.batch.cancel = None;
                self.batch.cancelling = false;
                self.batch.elapsed = Some(self.batch.elapsed());
                for status in self.batch.status.values_mut() {
                    if *status == FileStatus::Queued {
                        *status = FileStatus::Cancelled;
                    }
                }
                // The thread sent this as its last act, so this join is
                // immediate.
                if let Some(handle) = self.batch_thread.take() {
                    let _ = handle.join();
                }
            }
        }
    }

    fn apply(&mut self, action: Pending) {
        match action {
            // Batch state is keyed by path, so browsing mid-batch is safe.
            Pending::OpenFolder(dir) => self.open_folder(dir),
            Pending::ImportPhone(folder) => {
                let waker = self.waker.clone();
                self.notice = Some(match self.phones.import(&folder, move || waker.wake()) {
                    Ok(message) | Err(message) => message,
                });
            }
            Pending::RescanPhones => self.refresh_phones(),
            Pending::TileClick(index) => {
                // A single click toggles selection; the second click of a
                // double-click toggles back, so opening the viewer never
                // (de)selects the tile.
                let now = Instant::now();
                let double = matches!(&self.last_click, Some((last, at, _))
                    if *last == index && now.duration_since(*at) <= DOUBLE_CLICK);
                if double {
                    let implicit = self.last_click.take().and_then(|(_, _, implicit)| implicit);
                    self.toggle_select(index);
                    // The two clicks cancel out, so an untouched
                    // auto-selection stays untouched (and still follows the
                    // next folder opened).
                    self.selection.implicit = implicit;
                    self.open_viewer(index);
                } else {
                    self.last_click = Some((index, now, self.selection.implicit.clone()));
                    self.toggle_select(index);
                }
            }
            Pending::ToggleSelect(index) => self.toggle_select(index),
            Pending::OpenViewer(index) => self.open_viewer(index),
            Pending::CloseViewer => {
                self.viewer_open = false;
                self.viewer_pan_from = None;
            }
            Pending::ViewerStep(delta) => {
                if let Some(next) = step_index(self.viewer_index, self.files.len(), delta)
                    && (Some(next) != self.viewer_index || self.viewer_image.is_none())
                {
                    self.request_viewer(next);
                }
            }
            Pending::PickSource => self.open_dialog(DialogKind::Source),
            Pending::PickOutput => self.open_dialog(DialogKind::Output),
            Pending::StartBatch => self.start_batch(),
            Pending::CancelBatch => {
                if let Some(cancel) = &self.batch.cancel {
                    cancel.store(true, Ordering::Relaxed);
                    self.batch.cancelling = true;
                }
            }
            Pending::SelectAll => self.select_all(),
            Pending::SelectNone => self.select_none(),
            Pending::ToggleFolder(dir) => self.toggle_folder(&dir),
            Pending::ClearSelection => {
                self.notice = None;
                self.selection.clear();
            }
            Pending::History(choice) => {
                if let Some((queued, skipped)) = self.history.answer(choice) {
                    self.launch_batch(queued, skipped);
                }
            }
        }
    }
}

/// The deepest folder containing every folder in `dirs`; `None` when they
/// share none (different drives).
fn common_ancestor(dirs: &[&Path]) -> Option<PathBuf> {
    let (first, rest) = dirs.split_first()?;
    let mut root: &Path = first;
    for dir in rest {
        while !dir.starts_with(root) {
            root = root.parent()?;
        }
    }
    Some(root.to_path_buf())
}

/// Where a source folder's outputs go when the folder structure is kept:
/// its path below the selection's common ancestor, so the output folder
/// mirrors the source tree. Without a common ancestor the whole path is
/// used, drive letter first (`D/Photos/Trip`).
fn mirrored_subfolder(dir: &Path, root: Option<&Path>) -> PathBuf {
    if let Some(relative) = root.and_then(|root| dir.strip_prefix(root).ok()) {
        return relative.to_path_buf();
    }
    dir.components()
        .filter_map(|component| match component {
            Component::Prefix(prefix) => Some(
                prefix
                    .as_os_str()
                    .to_string_lossy()
                    .chars()
                    .filter(|c| c.is_alphanumeric())
                    .collect::<String>()
                    .into(),
            ),
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .filter(|part: &std::ffi::OsString| !part.is_empty())
        .collect()
}

impl Default for StudioApp {
    fn default() -> Self {
        Self::new()
    }
}

impl PixelApp for StudioApp {
    fn attach(&mut self, waker: Waker) {
        self.waker = waker.clone();
        self.refresh_phones();
        // Forward worker events to the UI channel, waking the loop on each
        // one so frames happen when there is something new to draw.
        if let (Some(rx), Some(tx)) = (self.worker_rx.take(), self.forward_tx.take()) {
            std::thread::Builder::new()
                .name("raw-autotune-events".to_owned())
                .spawn(move || {
                    for event in rx {
                        let _ = tx.send(event);
                        waker.wake();
                    }
                })
                .ok();
        }
    }

    fn tick(&mut self) {
        while let Ok(event) = self.event_rx.try_recv() {
            self.handle_worker_event(event);
        }
        let (ready, note) = self.history.poll();
        if let Some(note) = note {
            self.notice = Some(note);
        }
        if let Some(queued) = ready {
            self.launch_batch(queued, 0);
        }
        while let Ok(result) = self.dialog_rx.try_recv() {
            self.dialog_open = false;
            match (result.kind, result.picked) {
                (DialogKind::Source, Some(dir)) => self.open_folder(dir),
                (DialogKind::Output, Some(dir)) => {
                    self.output_dir = dir;
                }
                (_, None) => {}
            }
        }
        if self.drives_refreshed.elapsed() >= DRIVE_REFRESH_INTERVAL {
            self.drives_refreshed = Instant::now();
            self.drives = mounted_drives();
            self.refresh_phones();
        }
        match self.phones.poll() {
            Some(PhoneEvent::Imported { folder, summary }) => {
                self.notice = Some(summary);
                // The phone row is the folder's root: open it to show the
                // imported tree under it, and browse the folder.
                self.tree.expand(&folder);
                self.open_folder(folder);
            }
            Some(PhoneEvent::Failed { message }) => {
                self.notice = Some(format!("Phone import failed: {message}"));
            }
            None => {}
        }
    }

    fn poll_title(&mut self) -> Option<String> {
        self.pending_title.take()
    }

    /// While a batch runs, the elapsed clock and time-left estimate tick
    /// once a second even when no file finishes in between.
    fn animation_interval(&self) -> Option<Duration> {
        self.batch.running.then_some(Duration::from_secs(1))
    }

    fn should_exit(&self) -> bool {
        self.exit
    }

    fn on_key(&mut self, key: &KeyInput) {
        self.input.key(key.clone());
    }

    fn on_modifiers(&mut self, modifiers: liminalkit_shell::Modifiers) {
        self.modifiers = modifiers;
        self.input.modifiers_changed(modifiers);
    }

    fn on_cursor(&mut self, x: f32, y: f32) {
        self.input.cursor_moved(x, y);
    }

    fn on_cursor_left(&mut self) {
        self.input.cursor_left();
    }

    fn on_mouse(&mut self, button: MouseButton, pressed: bool) {
        self.input.mouse(button, pressed);
    }

    fn on_scroll(&mut self, dx: f32, dy: f32) {
        self.input.scrolled(dx, dy);
    }

    fn cursor_shape(&self) -> CursorShape {
        // The viewer owns the whole window, so no divider is grabbable there.
        if self.viewer_open {
            return CursorShape::Default;
        }
        if self.divider_drag.is_some() {
            return CursorShape::ResizeHorizontal;
        }
        match (self.input.cursor(), &self.divider_geom) {
            (Some(cursor), Some(geom)) if geom.hovered(cursor).is_some() => {
                CursorShape::ResizeHorizontal
            }
            _ => CursorShape::Default,
        }
    }

    fn render(&mut self, buffer: &mut WindowBuffer, scale: Scale) {
        let mut pending = Vec::new();
        let raw_only_before = self.raw_only;
        let include_before = self.include_subfolders;
        let advanced_error = self.advanced.resolve().err();
        let selected_count = self.selected_count();
        let folder_count = self.selection.folder_count();
        let status = status_line(
            self.source_dir.as_deref(),
            self.files.len(),
            selected_count,
            folder_count,
            &self.batch,
        ) + &activity_note(
            self.thumb_pool.queued(),
            self.tree_scans.len(),
            self.notice.as_deref(),
        );
        {
            let Self {
                text,
                kernel,
                input,
                source_dir,
                files,
                selection,
                cursor,
                viewer_open,
                viewer_index,
                viewer_image,
                viewer_dims,
                viewer_loading,
                viewer_error,
                viewer_zoom,
                viewer_pan,
                viewer_pan_from,
                tooltip,
                grid_geom,
                sidebar_w,
                settings_w,
                divider_drag,
                divider_geom,
                autotune,
                format,
                quality,
                raw_only,
                include_subfolders,
                advanced,
                strip_metadata,
                mirror_folders,
                output_dir,
                batch,
                history,
                drives,
                phones,
                places,
                bookmarks,
                tree,
                tree_scans,
                grid_scroll,
                sidebar_scroll,
                error_scroll,
                modifiers,
                exit,
                ..
            } = &mut *self;
            let theme = app_theme(scale);
            let mut ui = Ui::new(Painter::new(buffer), text, input, theme, scale, kernel);
            ui.painter.clear(theme.background);
            let full = Rect::new(0, 0, ui.painter.width(), ui.painter.height());
            if *viewer_open {
                // The viewer owns the whole window, so the browser underneath
                // is neither drawn nor clickable while it is open.
                *divider_geom = None;
                draw_viewer(
                    &mut ui,
                    full,
                    files,
                    *viewer_index,
                    viewer_image,
                    *viewer_dims,
                    *viewer_loading,
                    viewer_error,
                    *autotune,
                    viewer_zoom,
                    viewer_pan,
                    viewer_pan_from,
                    tooltip,
                    &mut pending,
                );
            } else {
                let (toolbar, below) = full.split_top(ui.px(TOOLBAR_H));
                let (statusbar, body) = below.split_bottom(ui.px(STATUS_H));
                // Divider presses are claimed before the panes draw, so a
                // grabbed divider never also fires the widget underneath.
                update_dividers(
                    &mut ui,
                    body,
                    sidebar_w,
                    settings_w,
                    divider_drag,
                    divider_geom,
                );
                let (sidebar, rest) = body.split_left(scale.pxf(*sidebar_w));
                let (settings, browser) = rest.split_right(scale.pxf(*settings_w));

                draw_toolbar(
                    &mut ui,
                    toolbar,
                    source_dir,
                    selected_count,
                    folder_count,
                    batch,
                    tooltip,
                    &mut pending,
                );
                draw_sidebar(
                    &mut ui,
                    sidebar,
                    drives,
                    &phones.roots(),
                    places,
                    bookmarks,
                    tree,
                    source_dir,
                    selection,
                    tree_scans,
                    sidebar_scroll,
                    tooltip,
                    &mut pending,
                );
                if advanced.open {
                    draw_advanced(
                        &mut ui,
                        browser,
                        advanced,
                        advanced_error.as_deref(),
                        tooltip,
                    );
                } else if history.showing() {
                    if let Some(choice) = history_ui::draw(&mut ui, browser, history, tooltip) {
                        pending.push(Pending::History(choice));
                    }
                } else {
                    draw_browser(
                        &mut ui,
                        browser,
                        files,
                        selection,
                        (selected_count, folder_count),
                        batch,
                        cursor,
                        grid_scroll,
                        grid_geom,
                        tooltip,
                        &mut pending,
                    );
                }
                let advanced_changed = advanced.changed();
                draw_settings(
                    &mut ui,
                    settings,
                    SettingsState {
                        autotune,
                        format,
                        quality,
                        raw_only,
                        include_subfolders,
                        advanced_open: &mut advanced.open,
                        advanced_changed,
                        advanced_error: advanced_error.as_deref(),
                        strip_metadata,
                        mirror_folders,
                    },
                    output_dir,
                    batch,
                    selected_count,
                    folder_count,
                    error_scroll,
                    tooltip,
                    &mut pending,
                );
                draw_status_bar(&mut ui, statusbar, &status, tooltip);
                // The divider under the cursor, or the one being dragged,
                // lights up over its resting edge line so the grabbable
                // edges advertise themselves.
                let hot = divider_drag.map(|drag| drag.divider).or_else(|| {
                    ui.input
                        .cursor()
                        .and_then(|cursor| divider_geom.as_ref()?.hovered(cursor))
                });
                match hot {
                    Some(Divider::Sidebar) => {
                        ui.painter.vline(
                            sidebar.right() - ui.scale.hairline(),
                            sidebar.y,
                            sidebar.h,
                            theme.accent,
                        );
                    }
                    Some(Divider::Settings) => {
                        ui.painter
                            .vline(settings.x, settings.y, settings.h, theme.accent);
                    }
                    None => {}
                }
            }

            // Keyboard: arrows move the grid cursor (or step the viewer),
            // Enter opens the viewer, Space toggles, Ctrl+A selects all,
            // Ctrl+Q quits, Esc closes the viewer.
            let columns = grid_geom.columns.max(1) as i32;
            // With the advanced pane up, its text fields own the keyboard.
            let browsing = !advanced.open;
            for key in ui.input.take_keys() {
                if !browsing && !*viewer_open {
                    if matches!(key, KeyInput::Character('q') | KeyInput::Character('Q'))
                        && modifiers.accel()
                    {
                        *exit = true;
                    }
                    continue;
                }
                match key {
                    KeyInput::Character('q') | KeyInput::Character('Q') if modifiers.accel() => {
                        *exit = true;
                    }
                    KeyInput::Escape if *viewer_open => {
                        pending.push(Pending::CloseViewer);
                    }
                    KeyInput::Left if *viewer_open => pending.push(Pending::ViewerStep(-1)),
                    KeyInput::Right if *viewer_open => pending.push(Pending::ViewerStep(1)),
                    KeyInput::Up if *viewer_open => pending.push(Pending::ViewerStep(-1)),
                    KeyInput::Down if *viewer_open => pending.push(Pending::ViewerStep(1)),
                    KeyInput::Left if !*viewer_open => {
                        move_browser_cursor(cursor, grid_scroll, grid_geom, files.len(), -1);
                    }
                    KeyInput::Right if !*viewer_open => {
                        move_browser_cursor(cursor, grid_scroll, grid_geom, files.len(), 1);
                    }
                    KeyInput::Up if !*viewer_open => {
                        move_browser_cursor(cursor, grid_scroll, grid_geom, files.len(), -columns);
                    }
                    KeyInput::Down if !*viewer_open => {
                        move_browser_cursor(cursor, grid_scroll, grid_geom, files.len(), columns);
                    }
                    KeyInput::Enter if !*viewer_open => {
                        let index = (*cursor).unwrap_or(0);
                        if index < files.len() {
                            pending.push(Pending::OpenViewer(index));
                        }
                    }
                    KeyInput::Character(' ') if !*viewer_open => {
                        if let Some(index) = *cursor
                            && index < files.len()
                        {
                            pending.push(Pending::ToggleSelect(index));
                        }
                    }
                    KeyInput::Character('a') | KeyInput::Character('A') if modifiers.accel() => {
                        pending.push(Pending::SelectAll);
                    }
                    _ => {}
                }
            }
            tooltip.draw(&mut ui, full, tooltip_style());
            ui.input.end_frame();
        }
        for action in pending {
            self.apply(action);
        }
        if self.raw_only != raw_only_before {
            self.raw_only_changed();
        }
        if self.include_subfolders != include_before {
            self.include_subfolders_changed();
        }
        if !self.viewer_open && !self.advanced.open {
            self.prioritize_visible();
        }
    }
}

// --- pane dividers ------------------------------------------------------------
//
// The sidebar and settings panes resize horizontally by dragging the edge
// they share with the browser. There is deliberately no vertical resizing:
// the toolbar and status bar are fixed chrome, and every column already
// fills the height between them.

/// Which vertical divider a press grabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Divider {
    Sidebar,
    Settings,
}

#[derive(Debug, Clone, Copy)]
struct DividerDrag {
    divider: Divider,
    /// Press position minus divider position, so the divider follows the
    /// cursor without jumping to it.
    grab: i32,
}

/// Last frame's divider lines and grab bands, in physical pixels.
#[derive(Debug, Clone, Copy)]
struct DividerGeom {
    sidebar_line: i32,
    settings_line: i32,
    sidebar_band: Rect,
    settings_band: Rect,
}

impl DividerGeom {
    fn hovered(&self, cursor: (i32, i32)) -> Option<Divider> {
        let (x, y) = cursor;
        if self.sidebar_band.contains(x, y) {
            Some(Divider::Sidebar)
        } else if self.settings_band.contains(x, y) {
            Some(Divider::Settings)
        } else {
            None
        }
    }
}

/// Divider lines and grab bands for a body rect and two pane widths.
/// Widths are physical pixels; the bands span the body's full height.
fn divider_layout(body: Rect, sidebar_px: i32, settings_px: i32, grip: i32) -> DividerGeom {
    let grip = grip.max(1);
    let sidebar_line = body.x + sidebar_px;
    let settings_line = body.right() - settings_px;
    DividerGeom {
        sidebar_line,
        settings_line,
        sidebar_band: Rect::new(sidebar_line - grip, body.y, grip * 2, body.h),
        settings_band: Rect::new(settings_line - grip, body.y, grip * 2, body.h),
    }
}

/// Clamp a sidebar width so the sidebar, browser and settings all keep
/// their minimums. All arguments are logical pixels.
fn clamp_sidebar_w(raw: f32, body_w: f32, settings_w: f32) -> f32 {
    let max = (body_w - settings_w - BROWSER_MIN_W as f32).max(SIDEBAR_MIN_W as f32);
    raw.clamp(SIDEBAR_MIN_W as f32, max)
}

/// Clamp a settings width so the settings, browser and sidebar all keep
/// their minimums. All arguments are logical pixels.
fn clamp_settings_w(raw: f32, body_w: f32, sidebar_w: f32) -> f32 {
    let max = (body_w - sidebar_w - BROWSER_MIN_W as f32).max(SETTINGS_MIN_W as f32);
    raw.clamp(SETTINGS_MIN_W as f32, max)
}

/// Handle divider presses and drags. Call once a frame, before drawing the
/// panes, so a grabbed divider claims its press ahead of the widgets
/// underneath it.
#[allow(clippy::too_many_arguments)]
fn update_dividers(
    ui: &mut Ui,
    body: Rect,
    sidebar_w: &mut f32,
    settings_w: &mut f32,
    drag: &mut Option<DividerDrag>,
    geom: &mut Option<DividerGeom>,
) {
    let scale = ui.scale;
    let bands = divider_layout(
        body,
        scale.pxf(*sidebar_w),
        scale.pxf(*settings_w),
        scale.px(DIVIDER_GRIP),
    );
    *geom = Some(bands);
    if let Some(active) = *drag {
        if !ui.input.is_held() {
            *drag = None;
            return;
        }
        let Some((cursor_x, _)) = ui.input.cursor() else {
            return;
        };
        let body_w = scale.logical(body.w);
        match active.divider {
            Divider::Sidebar => {
                let raw = scale.logical(cursor_x - active.grab - body.x);
                *sidebar_w = clamp_sidebar_w(raw, body_w, *settings_w);
            }
            Divider::Settings => {
                let raw = scale.logical(body.right() - (cursor_x - active.grab));
                *settings_w = clamp_settings_w(raw, body_w, *sidebar_w);
            }
        }
        return;
    }
    let Some((press_x, press_y)) = ui.input.press_position() else {
        return;
    };
    // The minimums keep the lines a browser-width apart, so the bands
    // never overlap and the order here never matters.
    for (band, divider, line) in [
        (bands.sidebar_band, Divider::Sidebar, bands.sidebar_line),
        (bands.settings_band, Divider::Settings, bands.settings_line),
    ] {
        if band.contains(press_x, press_y) && ui.input.take_click(band) {
            *drag = Some(DividerDrag {
                divider,
                grab: press_x - line,
            });
            break;
        }
    }
}

// --- drawing -----------------------------------------------------------------

/// The dark theme. Font sizes are logical: `Ui::new` converts them to device
/// pixels. The box tokens below are read as device pixels by liminalkit's
/// buttons and frames, so they are scaled here.
fn app_theme(scale: Scale) -> Theme {
    Theme {
        body: liminalkit_text::TextStyle::new(FACE, 14.0),
        heading: liminalkit_text::TextStyle::new(FACE, 19.0),
        row_height: scale.px(30),
        padding: scale.px(10),
        corner_radius: scale.px(7),
        border_width: scale.hairline(),
        ..Theme::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_toolbar(
    ui: &mut Ui,
    area: Rect,
    source_dir: &Option<PathBuf>,
    selected_count: usize,
    folder_count: usize,
    batch: &BatchState,
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    let theme = ui.theme;
    ui.painter.fill_rect(area, theme.panel);
    ui.painter.horizontal_rule(
        area.x,
        area.bottom() - ui.scale.hairline(),
        area.w,
        theme.panel_edge,
    );
    let pad = ui.px(10);
    let button_h = ui.px(34);
    let y = area.y + (area.h - button_h) / 2;
    let mut x = area.x + pad;

    let source = Rect::new(x, y, ui.px(150), button_h);
    if ui.button(source, "Source folder…") {
        pending.push(Pending::PickSource);
    }
    x = source.right() + pad;

    let encode_w = ui.px(196);
    let output_w = ui.px(112);
    let encode = Rect::new(area.right() - pad - encode_w, y, encode_w, button_h);
    let output = Rect::new(encode.x - ui.px(8) - output_w, y, output_w, button_h);

    let label_area = Rect::new(x, y, (output.x - ui.px(8) - x).max(0), button_h);
    let label = match source_dir {
        Some(dir) => format!(
            "{} — {}",
            dir.display(),
            selection_summary(selected_count, folder_count)
        ),
        None if selected_count > 0 => selection_summary(selected_count, folder_count),
        None => "No folder open — pick a source folder (external drives work).".to_owned(),
    };
    let colour = if folder_count > 1 {
        theme.text
    } else {
        theme.text_dim
    };
    ui.label(label_area, &label, colour, Align::Left);
    tip_if_truncated(ui, tooltip, label_area, &label, theme.body);

    if ui.button(output, "Output…") {
        pending.push(Pending::PickOutput);
    }
    let encode_label = encode_button_label(batch, selected_count);
    if ui.button(encode, &encode_label) && !batch.running && selected_count > 0 {
        pending.push(Pending::StartBatch);
    }
}

fn encode_button_label(batch: &BatchState, selected_count: usize) -> String {
    if batch.running {
        format!("Encoding {}/{}…", batch.finished, batch.total)
    } else {
        format!("Encode {selected_count} selected")
    }
}

/// Background work the status bar mentions after its main line: thumbnails
/// still on their way (they decode one at a time beside a running batch),
/// folder trees being walked, and any one-off notice.
fn activity_note(thumbs_queued: usize, tree_scans: usize, notice: Option<&str>) -> String {
    let mut note = String::new();
    if thumbs_queued > 0 {
        note.push_str(&format!(" · loading {thumbs_queued} thumbnails"));
    }
    if tree_scans > 0 {
        note.push_str(" · scanning folders…");
    }
    if let Some(notice) = notice {
        note.push_str(&format!(" · {notice}"));
    }
    note
}

/// The status bar's line: batch progress or the finished-batch report
/// (kept until the next batch starts), otherwise where the browser is and
/// what is selected.
fn status_line(
    source_dir: Option<&Path>,
    file_count: usize,
    selected_count: usize,
    folder_count: usize,
    batch: &BatchState,
) -> String {
    let report: Vec<String> = batch_report(batch)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    if batch.running {
        let mut line = format!("Encoding {}/{}", batch.finished, batch.total);
        for part in report {
            line.push_str(" · ");
            line.push_str(&part);
        }
        line
    } else if !report.is_empty() {
        report.join(" · ")
    } else if let Some(dir) = source_dir {
        format!(
            "{} — {file_count} files here · {}",
            dir.display(),
            selection_summary(selected_count, folder_count)
        )
    } else {
        "Pick a source folder, or browse the drives on the left.".to_owned()
    }
}

fn draw_status_bar(ui: &mut Ui, area: Rect, line: &str, tooltip: &mut Tooltip) {
    let theme = ui.theme;
    ui.painter.fill_rect(area, theme.panel);
    ui.painter
        .horizontal_rule(area.x, area.y, area.w, theme.panel_edge);
    let line_area = area.inset(ui.scale.hairline()).translate(ui.px(8), 0);
    ui.label(line_area, line, theme.text_dim, Align::Left);
    tip_if_truncated(ui, tooltip, line_area, line, theme.body);
}

/// Sections for the sidebar tree: bookmarks, drives, phones, user places.
fn sidebar_sections(
    bookmarks: &Bookmarks,
    drives: &[Drive],
    phones: &[Root],
    places: &[Root],
) -> Vec<(String, Vec<Root>)> {
    let bookmark_roots = bookmarks
        .entries()
        .iter()
        .map(|path| Root {
            label: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            path: path.clone(),
            detail: String::new(),
            kind: RowKind::Bookmark,
        })
        .collect();
    let drive_roots = drives
        .iter()
        .map(|drive| Root {
            path: drive.path.clone(),
            label: drive.name.clone(),
            detail: drive.filesystem.clone(),
            kind: RowKind::Drive,
        })
        .collect();
    let place_roots = places.to_vec();
    vec![
        ("BOOKMARKS".to_owned(), bookmark_roots),
        ("DRIVES".to_owned(), drive_roots),
        ("PHONES".to_owned(), phones.to_vec()),
        ("PLACES".to_owned(), place_roots),
    ]
}

/// Home, Desktop, and the media folders, when they exist. Resolved once at
/// startup: the known-folder lookups and their stats are too slow for a
/// per-frame call, and these folders do not move while the app runs.
fn user_places() -> Vec<Root> {
    let Some(dirs) = directories::UserDirs::new() else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    let home = dirs.home_dir();
    if home.is_dir() {
        roots.push(Root {
            path: home.to_path_buf(),
            label: "Home".to_owned(),
            detail: String::new(),
            kind: RowKind::Place,
        });
    }
    for (dir, label) in [
        (dirs.desktop_dir(), "Desktop"),
        (dirs.picture_dir(), "Pictures"),
        (dirs.document_dir(), "Documents"),
        (dirs.download_dir(), "Downloads"),
        (dirs.video_dir(), "Videos"),
    ] {
        if let Some(dir) = dir.filter(|d| d.is_dir()) {
            roots.push(Root {
                path: dir.to_path_buf(),
                label: label.to_owned(),
                detail: String::new(),
                kind: RowKind::Place,
            });
        }
    }
    roots
}

#[allow(clippy::too_many_arguments)]
fn draw_sidebar(
    ui: &mut Ui,
    area: Rect,
    drives: &mut Vec<Drive>,
    phones: &[Root],
    places: &[Root],
    bookmarks: &mut Bookmarks,
    tree: &mut Tree,
    source_dir: &Option<PathBuf>,
    selection: &Selection,
    tree_scans: &HashMap<PathBuf, Arc<AtomicBool>>,
    scroll: &mut ScrollState,
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    let theme = ui.theme;
    ui.painter.fill_rect(area, theme.panel_alt);
    ui.painter.vline(
        area.right() - ui.scale.hairline(),
        area.y,
        area.h,
        theme.panel_edge,
    );
    let pad = ui.px(8);
    let button_h = ui.px(30);
    let (footer, scroll_area) = area.inset(pad).split_bottom(button_h * 2 + ui.px(8));
    let rows = tree.rows(&sidebar_sections(bookmarks, drives, phones, places));
    let row_h = ui.px(SIDEBAR_ROW_H);
    let content = rows.len() as i32 * row_h;

    let (_, dy) = ui.input.take_scroll(scroll_area);
    if dy != 0.0 {
        // Positive wheel delta moves the content down, revealing earlier rows.
        scroll.scroll_by(-dy.round() as i32, scroll_area.h, content);
    }
    scroll.clamp_to(scroll_area.h, content);
    // Rows keep clear of the scrollbar gutter where one is showing, so the
    // thumb never paints over a drive's filesystem badge.
    let mut list_area = scroll_area;
    if ScrollState::max_offset(scroll_area.h, content) > 0 {
        list_area.w -= ui.px(SCROLLBAR_W);
    }
    let offset = scroll.offset();
    let first = (offset / row_h).max(0) as usize;
    let last = (((offset + list_area.h) / row_h) as usize + 1).min(rows.len());

    ui.painter.push_clip(list_area);
    for (i, row) in rows.iter().enumerate().take(last).skip(first) {
        let rect = Rect::new(
            list_area.x,
            list_area.y + i as i32 * row_h - offset,
            list_area.w,
            row_h,
        );
        draw_sidebar_row(
            ui, rect, row, source_dir, selection, tree_scans, tree, bookmarks, drives, tooltip,
            pending,
        );
    }
    ui.painter.pop_clip();
    draw_scrollbar(ui, scroll_area, scroll, content);

    let (bookmark_btn, rest) = footer.split_top(button_h);
    let rest = rest.translate(0, ui.px(8));
    let rescan_btn = Rect::new(rest.x, rest.y, rest.w, button_h);
    let bookmarked = source_dir.as_ref().is_some_and(|d| bookmarks.contains(d));
    let star = if bookmarked { "★" } else { "☆" };
    if ui.button(bookmark_btn, &format!("{star} Bookmark this folder"))
        && let Some(dir) = source_dir.clone()
    {
        bookmarks.toggle(&dir);
    }
    if ui.button(rescan_btn, "Rescan drives") {
        *drives = mounted_drives();
        pending.push(Pending::RescanPhones);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_sidebar_row(
    ui: &mut Ui,
    rect: Rect,
    row: &TreeRow,
    source_dir: &Option<PathBuf>,
    selection: &Selection,
    tree_scans: &HashMap<PathBuf, Arc<AtomicBool>>,
    tree: &mut Tree,
    bookmarks: &mut Bookmarks,
    drives: &[Drive],
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    let theme = ui.theme;
    if row.kind == RowKind::Header {
        ui.label(rect, &row.label, theme.text_dim, Align::Left);
        return;
    }
    let Some(path) = row.path.clone() else {
        return;
    };
    let current = source_dir.as_ref() == Some(&path);
    let hit = rect;
    if current {
        ui.painter.fill_rect(rect, theme.selection);
    } else if ui.input.hovering(hit) {
        ui.painter.fill_rect(rect, theme.hover);
    }
    let indent = row.depth as i32 * ui.px(14);
    let twisty = Rect::new(rect.x + indent, rect.y, ui.px(18), rect.h);
    let glyph = if row.expanded { "▾" } else { "▸" };
    ui.label(twisty, glyph, theme.text_dim, Align::Centre);
    // The folder's own checkbox: selects (or clears) every photo in its
    // whole subtree, so several folders can go into one batch.
    let check = Rect::new(twisty.right(), rect.y, ui.px(CHECKBOX_SIZE + 4), rect.h);
    let label_x = check.right() + ui.px(2);
    let label_area = Rect::new(label_x, rect.y, (rect.right() - label_x).max(0), rect.h);
    // A folder with photos selected in its tree shows how many, in place
    // of its badge.
    let selected_here = selection.in_tree(&path);
    let (detail_text, detail_colour) = if selected_here > 0 {
        (selected_here.to_string(), theme.accent)
    } else {
        (row.detail.clone(), theme.text_dim)
    };
    let (label_area, detail_area) = if detail_text.is_empty() {
        (label_area, None)
    } else {
        let (detail, label) = label_area.split_right(ui.px(52));
        (label, Some(detail))
    };
    ui.label(label_area, &row.label, theme.text, Align::Left);
    if let Some(detail) = detail_area {
        ui.label(detail, &detail_text, detail_colour, Align::Right);
    }
    // A hovered row that does not fit shows the full label, with the path
    // (or the drive's capacity line) underneath.
    let body = theme.body;
    let label_short = ui.text.measure(&row.label, body) > label_area.w;
    let detail_short = detail_area.is_some_and(|d| ui.text.measure(&detail_text, body) > d.w);
    if (label_short || detail_short) && ui.input.hovering(hit) {
        let mut lines = tip_lines(ui, &row.label, body, theme.text);
        let second = if row.kind == RowKind::Drive
            && let Some(drive) = drives.iter().find(|d| d.path == path)
        {
            drive_caption(drive)
        } else {
            path.display().to_string()
        };
        lines.extend(tip_lines(ui, &second, body, theme.text_dim));
        if detail_short && !detail_text.is_empty() {
            lines.extend(tip_lines(ui, &detail_text, body, theme.text_dim));
        }
        request_tip(ui, tooltip, lines);
    }

    // The checkbox claims its click before the row does, so checking a
    // folder never also opens it.
    let scanning = tree_scans.contains_key(&path);
    let state = selection.check_with(&path, selected_here);
    if folder_checkbox(ui, check, state, scanning) {
        pending.push(Pending::ToggleFolder(path.clone()));
    } else if ui.input.take_click(twisty) {
        tree.toggle(&path);
    } else if ui.input.take_click(hit) {
        pending.push(if row.kind == RowKind::Phone {
            Pending::ImportPhone(path.clone())
        } else {
            Pending::OpenFolder(path.clone())
        });
    }
    if row.kind == RowKind::Bookmark && ui.input.take_context_click(hit) {
        bookmarks.remove(&path);
    }
}

/// A tri-state folder checkbox: empty, partly selected (a bar), or fully
/// selected (a tick); an ellipsis while its tree is being walked. Returns
/// whether it was clicked.
fn folder_checkbox(ui: &mut Ui, area: Rect, state: FolderCheck, scanning: bool) -> bool {
    if scanning {
        // The tree is still being walked: an ellipsis stands in for the
        // box, and a click on it cancels the walk.
        ui.label(area, "…", ui.theme.accent, Align::Left);
        return ui.input.take_click(area);
    }
    let mut checked = state != FolderCheck::Empty;
    let clicked = ui.checkbox(area, &mut checked, "");
    if state == FolderCheck::Partial {
        // Same box geometry as `Ui::checkbox`: the tick is painted over
        // with a bar, the conventional "some of these" mark.
        let theme = ui.theme;
        let size = ui.px(CHECKBOX_SIZE).min(area.h);
        let bx = Rect::new(area.x, area.y + (area.h - size) / 2, size, size);
        ui.painter.fill_rect(bx.inset(ui.px(3)), theme.accent);
        let bar_h = ui.px(2).max(1);
        ui.painter.fill_rect(
            Rect::new(
                bx.x + ui.px(4),
                bx.y + (bx.h - bar_h) / 2,
                (bx.w - ui.px(8)).max(1),
                bar_h,
            ),
            theme.text,
        );
    }
    clicked
}

/// A scrollbar for a manually scrolled region: the wheel scrolls it, and so
/// does dragging the thumb, with the same press-and-hold idiom as `slider`.
/// A click on the track jumps the content there; holding and moving drags it.
pub(crate) fn draw_scrollbar(ui: &mut Ui, area: Rect, scroll: &mut ScrollState, content: i32) {
    let max = ScrollState::max_offset(area.h, content);
    if max <= 0 {
        return;
    }
    let theme = ui.theme;
    let gutter = ui.px(SCROLLBAR_W);
    let track = Rect::new(area.right() - gutter, area.y, gutter, area.h);
    let thumb_h = scrollbar_thumb_h(area.h, content, ui.px(20));
    // The drag hit area is wider than the track so a drag that strays a few
    // pixels sideways keeps working; `pressing` claims nothing, so the extra
    // width cannot steal clicks from the content beside it.
    let hit = Rect::new(track.x - ui.px(6), area.y, gutter + ui.px(6), area.h);
    if (ui.input.take_click(track) || ui.input.pressing(hit))
        && let Some((_, cursor_y)) = ui.input.cursor()
    {
        let next = scrollbar_offset_for(cursor_y, area, thumb_h, max);
        scroll.scroll_by(next - scroll.offset(), area.h, content);
    }
    let offset = scroll.offset();
    ui.painter.fill_rect(track, theme.hover);
    let travel = (area.h - thumb_h).max(0);
    let thumb_y = area.y + travel * offset / max;
    let thumb = Rect::new(
        track.x + ui.px(2),
        thumb_y,
        (gutter - ui.px(4)).max(1),
        thumb_h,
    );
    let active = ui.input.hovering(hit) || ui.input.pressing(hit);
    ui.painter
        .fill_rect(thumb, if active { theme.text } else { theme.text_dim });
}

/// Thumb height for a viewport/content pair: proportional to the visible
/// share, never smaller than `min_h`, never taller than the viewport.
fn scrollbar_thumb_h(viewport_h: i32, content: i32, min_h: i32) -> i32 {
    if content <= 0 {
        return viewport_h.max(1);
    }
    (viewport_h * viewport_h / content.max(1))
        .max(min_h)
        .min(viewport_h.max(1))
}

/// The scroll offset that centres the thumb on the cursor: the mapping
/// behind scrollbar dragging.
fn scrollbar_offset_for(cursor_y: i32, area: Rect, thumb_h: i32, max: i32) -> i32 {
    if max <= 0 {
        return 0;
    }
    let travel = (area.h - thumb_h).max(0);
    if travel <= 0 {
        return 0;
    }
    let pos = (cursor_y - area.y - thumb_h / 2).clamp(0, travel);
    pos * max / travel
}

#[allow(clippy::too_many_arguments)]
fn draw_browser(
    ui: &mut Ui,
    area: Rect,
    files: &[PhotoEntry],
    selection: &mut Selection,
    (selected_count, folder_count): (usize, usize),
    batch: &BatchState,
    cursor: &mut Option<usize>,
    scroll: &mut ScrollState,
    geom: &mut GridGeom,
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    let theme = ui.theme;
    let pad = ui.px(10);
    let (header, scroll_area) = area.split_top(ui.px(40));
    let button_h = ui.px(30);
    let button_y = header.y + (header.h - button_h) / 2;
    let all = Rect::new(header.x + pad, button_y, ui.px(96), button_h);
    let none = Rect::new(all.right() + ui.px(8), button_y, ui.px(104), button_h);
    if ui.button(all, "Select all") {
        pending.push(Pending::SelectAll);
    }
    if ui.button(none, "Select none") {
        pending.push(Pending::SelectNone);
    }
    // Every listed photo lives in the open folder: one lookup counts them.
    let here = files
        .first()
        .map_or(0, |entry| selection.in_folder(folder_of(&entry.path)));
    let count_area = Rect::new(none.right() + ui.px(8), button_y, ui.px(150), button_h);
    ui.label(
        count_area,
        &format!("{here}/{} selected", files.len()),
        theme.text_dim,
        Align::Left,
    );
    let right = Rect::new(
        count_area.right() + ui.px(8),
        button_y,
        (header.right() - pad - count_area.right() - ui.px(8)).max(0),
        button_h,
    );
    // When the selection reaches beyond this folder, say so — the encode
    // button counts every folder — and offer to clear it everywhere.
    let clear_w = ui.px(84);
    if selected_count > here && right.w > clear_w + ui.px(60) {
        let clear = Rect::new(right.right() - clear_w, button_y, clear_w, button_h);
        if ui.button(clear, "Clear all") {
            pending.push(Pending::ClearSelection);
        }
        let text_area = Rect::new(
            right.x,
            button_y,
            (clear.x - ui.px(8) - right.x).max(0),
            button_h,
        );
        let text = selection_summary(selected_count, folder_count);
        ui.label(text_area, &text, theme.accent, Align::Right);
        tip_if_truncated(ui, tooltip, text_area, &text, theme.body);
    } else {
        ui.label(
            right,
            "Double-click a photo to view it",
            theme.text_dim,
            Align::Right,
        );
    }

    if files.is_empty() {
        geom.visible = (0, 0);
        ui.label(
            scroll_area,
            "No photos here — open a folder to browse it.",
            theme.text_dim,
            Align::Centre,
        );
        return;
    }

    // Wall to wall: square tiles with no gaps and no tile borders, the grid
    // flush with the panel edges. Only the scrollbar keeps a gutter.
    let tile = ui.px(TILE);
    let mut viewport = scroll_area;
    let columns_full = columns_per_row(viewport.w, tile, 0);
    let content_full = grid_content_height(tile, 0, columns_full, files.len());
    if ScrollState::max_offset(viewport.h, content_full) > 0 {
        viewport.w -= ui.px(SCROLLBAR_W);
    }
    let columns = columns_per_row(viewport.w, tile, 0);
    let content = grid_content_height(tile, 0, columns, files.len());
    let (_, dy) = ui.input.take_scroll(scroll_area);
    if dy != 0.0 {
        scroll.scroll_by(-dy.round() as i32, viewport.h, content);
    }
    scroll.clamp_to(viewport.h, content);
    let offset = scroll.offset();
    let (first, last) = grid_visible_range(viewport.h, offset, tile, 0, columns, files.len());
    *geom = GridGeom {
        columns: columns.max(1),
        tile_h: tile,
        viewport_h: viewport.h,
        visible: (first, last),
    };

    ui.painter.push_clip(viewport);
    for index in first..last {
        let Some(entry) = files.get(index) else {
            continue;
        };
        let cell = grid_item(
            (viewport.x, viewport.y - offset),
            (tile, tile),
            (0, 0),
            columns,
            index,
        );
        let status = batch.status.get(&entry.path).unwrap_or(&entry.status);
        draw_tile(
            ui, cell, index, entry, status, selection, cursor, tooltip, pending,
        );
    }
    ui.painter.pop_clip();
    draw_scrollbar(ui, scroll_area, scroll, content);
}

#[allow(clippy::too_many_arguments)]
fn draw_tile(
    ui: &mut Ui,
    cell: Rect,
    index: usize,
    entry: &PhotoEntry,
    status: &FileStatus,
    selection: &mut Selection,
    cursor: &mut Option<usize>,
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    let theme = ui.theme;
    let checked = selection.contains(&entry.path);
    ui.painter.fill_rect(cell, theme.panel_alt);
    match &entry.thumb {
        Some(thumb) => {
            // Cover, not fit: the thumbnail fills the tile edge to edge and
            // the overflow crops, so neighbouring tiles touch with no seams.
            ui.painter.push_clip(cell);
            ui.painter.blit(
                thumb,
                cover_rect(thumb.width, thumb.height, cell),
                ScaleFilter::Bilinear,
            );
            ui.painter.pop_clip();
        }
        None => {
            // No thumbnail (yet): the format stands in for it once the
            // decode has failed, an ellipsis while it is queued.
            let glyph = if let FileStatus::ThumbFailed(_) = entry.status {
                tile_placeholder(&entry.path)
            } else {
                "…".to_owned()
            };
            ui.label(cell, &glyph, theme.text_dim, Align::Centre);
            if let FileStatus::ThumbFailed(message) = &entry.status {
                tip_if_hovered(ui, tooltip, cell, message);
            }
        }
    }
    // Caption strip over the tile bottom: filename over status. Both rows
    // clear the 20px body line height with room to spare.
    let strip_h = ui.px(TILE_NAME_H + TILE_STATUS_H);
    let strip = Rect::new(cell.x, cell.bottom() - strip_h, cell.w, strip_h);
    ui.painter.fill_rect(strip, theme.panel);
    ui.painter
        .horizontal_rule(strip.x, strip.y, strip.w, theme.panel_edge);
    let name = file_name(&entry.path);
    let name_area = Rect::new(
        strip.x + ui.px(6),
        strip.y,
        strip.w - ui.px(12),
        ui.px(TILE_NAME_H),
    );
    ui.label(name_area, name, theme.text, Align::Left);
    tip_if_truncated(ui, tooltip, name_area, name, theme.body);
    let status_area = Rect::new(
        name_area.x,
        name_area.bottom(),
        name_area.w,
        ui.px(TILE_STATUS_H),
    );
    let status_colour = match status {
        FileStatus::Encoding | FileStatus::Queued => theme.accent,
        FileStatus::Done { .. } => theme.good,
        FileStatus::Failed(_) => theme.alarm,
        FileStatus::Pending
        | FileStatus::ThumbFailed(_)
        | FileStatus::Cancelled
        | FileStatus::Paired => theme.text_dim,
    };
    let status_text = match status {
        FileStatus::Done { bytes, note, .. } => {
            format!("{} · {}", done_label(note.as_deref()), format_bytes(*bytes))
        }
        other => status_label(other).to_owned(),
    };
    ui.label(status_area, &status_text, status_colour, Align::Left);
    match status {
        FileStatus::Failed(message) => tip_if_hovered(ui, tooltip, status_area, message),
        FileStatus::Done { output, note, .. } => {
            let tip = match note {
                Some(note) => format!("{note} — {}", output.display()),
                None => output.display().to_string(),
            };
            tip_if_hovered(ui, tooltip, status_area, &tip);
        }
        _ => {}
    }

    // Checkbox overlay, top-left over the thumbnail.
    let mut box_checked = checked;
    let box_area = Rect::new(cell.x + ui.px(6), cell.y + ui.px(6), ui.px(24), ui.px(24));
    if ui.checkbox(box_area, &mut box_checked, "") {
        if box_checked {
            selection.insert(entry.path.clone());
        } else {
            selection.remove(&entry.path);
        }
        *cursor = Some(index);
    }

    // Selection, keyboard cursor, and hover edges paint inside the tile, so
    // the grid itself stays gapless.
    if *cursor == Some(index) {
        ui.painter.stroke_rect(cell, ui.px(2), theme.text);
    }
    if checked {
        ui.painter
            .stroke_rect(cell.inset(ui.px(2)), ui.px(3), theme.accent);
    } else if ui.input.hovering(cell) {
        ui.painter
            .stroke_rect(cell.inset(ui.px(2)), ui.px(2), theme.text_dim);
    }

    // Claimed after the checkbox, so checking a tile never toggles it twice.
    if ui.input.take_click(cell) {
        pending.push(Pending::TileClick(index));
    }
}

/// The viewer overlay, liminalview-style: the image owns the whole window,
/// with a filename bar on top, a hints bar below, and nothing else. The wheel
/// zooms into the centre, dragging pans a zoomed image, arrows move through
/// the folder, Esc goes back to the browser.
#[allow(clippy::too_many_arguments)]
fn draw_viewer(
    ui: &mut Ui,
    area: Rect,
    files: &[PhotoEntry],
    viewer_index: Option<usize>,
    viewer_image: &Option<Bitmap>,
    viewer_dims: Option<(u32, u32)>,
    viewer_loading: bool,
    viewer_error: &Option<String>,
    autotune: bool,
    zoom: &mut f32,
    pan: &mut (i32, i32),
    pan_from: &mut Option<(i32, i32)>,
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    const VIEWER_BG: u32 = 0x000b0e12;
    let theme = ui.theme;
    ui.painter.fill_rect(area, VIEWER_BG);
    let pad = ui.px(12);
    let (topbar, rest) = area.split_top(ui.px(52));
    let (bottombar, canvas) = rest.split_bottom(ui.px(40));

    let close = Rect::new(
        topbar.right() - pad - ui.px(96),
        topbar.y + ui.px(8),
        ui.px(96),
        ui.px(36),
    );
    let title_area = Rect::new(
        topbar.x + pad,
        topbar.y,
        (close.x - ui.px(8) - topbar.x - pad).max(0),
        topbar.h,
    );
    if let Some(index) = viewer_index
        && let Some(entry) = files.get(index)
    {
        let (w, h) = viewer_dims
            .or_else(|| viewer_image.as_ref().map(|b| (b.width, b.height)))
            .unwrap_or((0, 0));
        let title = format!(
            "{} — {}/{} — {w}×{h}{}",
            file_name(&entry.path),
            index + 1,
            files.len(),
            if autotune { " (autotuned)" } else { "" },
        );
        ui.label(title_area, &title, theme.text, Align::Left);
        tip_if_truncated(ui, tooltip, title_area, &title, theme.body);
    }
    if ui.button(close, "× Close") {
        pending.push(Pending::CloseViewer);
    }
    ui.label(
        bottombar,
        "Arrows: move | Wheel: zoom | Drag: pan | Esc: close",
        theme.text_dim,
        Align::Centre,
    );

    // Wheel zooms around the centre; a fitted image cannot pan, a zoomed one
    // pans until its edge reaches the canvas edge.
    let (_, dy) = ui.input.take_scroll(canvas);
    if dy != 0.0 && viewer_image.is_some() {
        *zoom = (*zoom * 1.2f32.powf(dy / 100.0)).clamp(VIEWER_ZOOM_MIN, VIEWER_ZOOM_MAX);
    }
    let btn_w = ui.px(48);
    let btn_h = ui.px(64);
    let prev = Rect::new(
        canvas.x + pad,
        canvas.y + (canvas.h - btn_h) / 2,
        btn_w,
        btn_h,
    );
    let next = Rect::new(canvas.right() - pad - btn_w, prev.y, btn_w, btn_h);
    let over_button = ui.input.hovering(prev) || ui.input.hovering(next);
    if *zoom > VIEWER_ZOOM_MIN
        && viewer_image.is_some()
        && ui.input.pressing(canvas)
        && !over_button
    {
        if let Some(cursor_now) = ui.input.cursor() {
            if let Some(from) = *pan_from {
                pan.0 += cursor_now.0 - from.0;
                pan.1 += cursor_now.1 - from.1;
            }
            *pan_from = Some(cursor_now);
        }
    } else {
        *pan_from = None;
    }

    if viewer_loading {
        ui.label(canvas, "Loading…", theme.text_dim, Align::Centre);
    } else if let Some(error) = viewer_error {
        let message = format!("Viewer failed: {error}");
        ui.label(canvas, &message, theme.alarm, Align::Centre);
        tip_if_truncated(ui, tooltip, canvas, &message, theme.body);
    } else if let Some(image) = viewer_image {
        let base = fit_rect(image.width, image.height, canvas);
        let scaled_w = ((base.w as f32 * *zoom).round() as i32).max(1);
        let scaled_h = ((base.h as f32 * *zoom).round() as i32).max(1);
        *pan = clamp_pan(*pan, (scaled_w, scaled_h), (canvas.w, canvas.h));
        let dest = Rect::new(
            canvas.x + (canvas.w - scaled_w) / 2 + pan.0,
            canvas.y + (canvas.h - scaled_h) / 2 + pan.1,
            scaled_w,
            scaled_h,
        );
        ui.painter.push_clip(canvas);
        ui.painter.blit(image, dest, ScaleFilter::Bilinear);
        ui.painter.pop_clip();
    }

    if ui.button(prev, "<") {
        pending.push(Pending::ViewerStep(-1));
    }
    if ui.button(next, ">") {
        pending.push(Pending::ViewerStep(1));
    }
}

/// Keep a pan offset inside the image overhang: the image may slide until its
/// edge reaches the canvas edge, and an image smaller than the canvas (fit at
/// zoom 1.0) cannot pan at all.
fn clamp_pan(pan: (i32, i32), scaled: (i32, i32), canvas: (i32, i32)) -> (i32, i32) {
    let max_x = (scaled.0 - canvas.0).max(0) / 2;
    let max_y = (scaled.1 - canvas.1).max(0) / 2;
    (pan.0.clamp(-max_x, max_x), pan.1.clamp(-max_y, max_y))
}

/// The encode settings the settings pane edits in place.
struct SettingsState<'a> {
    autotune: &'a mut bool,
    format: &'a mut OutputFormat,
    quality: &'a mut f32,
    raw_only: &'a mut bool,
    include_subfolders: &'a mut bool,
    advanced_open: &'a mut bool,
    /// How many advanced options differ from the CLI default.
    advanced_changed: usize,
    advanced_error: Option<&'a str>,
    strip_metadata: &'a mut bool,
    mirror_folders: &'a mut bool,
}

/// The output formats, in the order the settings pane lists them.
const FORMATS: [(OutputFormat, &str); 4] = [
    (OutputFormat::Jxl, "JPEG-XL (.jxl)"),
    (OutputFormat::Jpeg, "JPEG (.jpg)"),
    (OutputFormat::Tiff, "TIFF 16-bit (.tif)"),
    (OutputFormat::Png, "PNG 16-bit (.png)"),
];

#[allow(clippy::too_many_arguments)]
fn draw_settings(
    ui: &mut Ui,
    area: Rect,
    settings: SettingsState<'_>,
    output_dir: &Path,
    batch: &BatchState,
    selected_count: usize,
    folder_count: usize,
    error_scroll: &mut ScrollState,
    tooltip: &mut Tooltip,
    pending: &mut Vec<Pending>,
) {
    let SettingsState {
        autotune,
        format,
        quality,
        raw_only,
        include_subfolders,
        advanced_open,
        advanced_changed,
        advanced_error,
        strip_metadata,
        mirror_folders,
    } = settings;
    let theme = ui.theme;
    ui.painter.fill_rect(area, theme.panel);
    ui.painter.vline(area.x, area.y, area.h, theme.panel_edge);
    let pad = ui.px(12);
    let mut y = area.y + pad;
    let full_w = area.w - pad * 2;
    let row = |y: &mut i32, height: i32| {
        let rect = Rect::new(area.x + pad, *y, full_w, height);
        *y += height;
        rect
    };

    ui.heading(row(&mut y, ui.px(30)), "Settings");
    let raw_only_row = row(&mut y, ui.px(28));
    ui.checkbox(raw_only_row, raw_only, "RAW files only");
    tip_if_hovered(
        ui,
        tooltip,
        raw_only_row,
        "On: folders list, select and encode only camera RAW files (every format \
         the developer decodes). JPEGs, PNGs, HEICs and the rest are hidden.",
    );
    let subfolders_row = row(&mut y, ui.px(28));
    ui.checkbox(subfolders_row, include_subfolders, "Include subfolders");
    tip_if_hovered(
        ui,
        tooltip,
        subfolders_row,
        "On: opening a folder selects every photo in it and in all the folders \
         below it, as ticking its sidebar checkbox does. Off: only the folder's \
         own photos.",
    );
    let autotune_row = row(&mut y, ui.px(28));
    ui.checkbox(autotune_row, autotune, "Develop RAW previews");
    tip_if_hovered(
        ui,
        tooltip,
        autotune_row,
        "On: the viewer develops a RAW with the current settings, and non-RAW \
         images are auto-levelled when encoded. Off: the viewer shows the \
         camera's embedded preview and non-RAW images encode as they are. \
         RAW files are always developed when encoded.",
    );
    let strip_row = row(&mut y, ui.px(28));
    ui.checkbox(strip_row, strip_metadata, "Strip metadata (EXIF, XMP)");
    tip_if_hovered(
        ui,
        tooltip,
        strip_row,
        "Off: each output keeps the source's EXIF (date taken, camera, lens, \
         exposure, GPS) and XMP, and its file date. On: they are dropped. \
         The colour profile is honoured either way.",
    );
    y += ui.px(4);
    ui.label(
        row(&mut y, ui.px(22)),
        "Output format:",
        theme.text,
        Align::Left,
    );
    let mut format_index = FORMATS
        .iter()
        .position(|(candidate, _)| candidate == format)
        .unwrap_or(0);
    let labels: Vec<&str> = FORMATS.iter().map(|(_, label)| *label).collect();
    if ui.radio_group(
        &mut format_index,
        row(&mut y, ui.px(28 * FORMATS.len() as i32)),
        &labels,
        false,
    ) {
        *format = FORMATS[format_index].0;
    }
    match format {
        OutputFormat::Jxl | OutputFormat::Jpeg => {
            y += ui.px(4);
            let label = if *format == OutputFormat::Jxl {
                format!("SSIMULACRA2 minimum score: {quality:.0}")
            } else {
                format!("JPEG quality: {quality:.0}")
            };
            ui.label(row(&mut y, ui.px(22)), &label, theme.text, Align::Left);
            if let Some(value) = slider(ui, row(&mut y, ui.px(28)), *quality, 1.0, 100.0) {
                *quality = value;
            }
            let hint = if *format == OutputFormat::Jxl {
                "100 = lossless. Speed, bit depth: Advanced."
            } else {
                "Subsampling, progressive: Advanced."
            };
            ui.label(row(&mut y, ui.px(22)), hint, theme.text_dim, Align::Left);
        }
        OutputFormat::Tiff | OutputFormat::Png => {
            ui.label(
                row(&mut y, ui.px(22)),
                "Lossless. RAWs keep all 16 bits.",
                theme.text_dim,
                Align::Left,
            );
        }
    }
    y += ui.px(4);
    let advanced_row = row(&mut y, ui.px(32));
    let advanced_label = match (*advanced_open, advanced_changed) {
        (true, _) => "Back to photos".to_owned(),
        (false, 0) => "Advanced options…".to_owned(),
        (false, n) => format!("Advanced options ({n} set)…"),
    };
    if ui.button(advanced_row, &advanced_label) {
        *advanced_open = !*advanced_open;
    }
    tip_if_hovered(
        ui,
        tooltip,
        advanced_row,
        "Every raw-autotune command-line option: preset, tone, denoise, \
         highlights, colour, lens, encoder settings and more. RAW files in a \
         batch, and RAW previews, develop with them.",
    );
    if let Some(error) = advanced_error {
        let error_row = row(&mut y, ui.px(22));
        ui.label(error_row, error, theme.alarm, Align::Left);
        tip_if_hovered(ui, tooltip, error_row, error);
    }
    y += ui.px(4);
    ui.label(
        row(&mut y, ui.px(22)),
        "Output folder:",
        theme.text,
        Align::Left,
    );
    let browse = row(&mut y, ui.px(32));
    let browse = Rect::new(browse.x, browse.y, ui.px(130), browse.h);
    if ui.button(browse, "Browse…") {
        pending.push(Pending::PickOutput);
    }
    let output_area = row(&mut y, ui.px(24));
    let output_text = output_dir.display().to_string();
    ui.label(output_area, &output_text, theme.text_dim, Align::Left);
    tip_if_truncated(ui, tooltip, output_area, &output_text, theme.body);
    // Only meaningful once the selection spans folders, so only shown then.
    if folder_count > 1 {
        let mirror_row = row(&mut y, ui.px(28));
        ui.checkbox(mirror_row, mirror_folders, "Keep folder structure");
        tip_if_hovered(
            ui,
            tooltip,
            mirror_row,
            "On: the output folder mirrors the source folders below their common \
             parent (Trip/Day1 and Trip/Day2 become Day1 and Day2). Off: every \
             photo lands directly in the output folder.",
        );
    }
    y += ui.px(6);

    let encode_row = row(&mut y, ui.px(36));
    if batch.running {
        // The running batch keeps the row: progress on the left, Cancel on
        // the right (files in flight finish; nothing new starts).
        let (cancel, progress) = encode_row.split_right(ui.px(88).min(encode_row.w / 2));
        let progress = Rect::new(
            progress.x,
            progress.y,
            (progress.w - ui.px(8)).max(0),
            progress.h,
        );
        ui.button(progress, &encode_button_label(batch, selected_count));
        let cancel_label = if batch.cancelling {
            "Stopping…"
        } else {
            "Cancel"
        };
        if ui.button(cancel, cancel_label) && !batch.cancelling {
            pending.push(Pending::CancelBatch);
        }
    } else if ui.button(encode_row, &encode_button_label(batch, selected_count))
        && selected_count > 0
    {
        pending.push(Pending::StartBatch);
    }
    if !batch.running && folder_count > 1 {
        let from_area = row(&mut y, ui.px(22));
        ui.label(
            from_area,
            &format!("from {folder_count} folders"),
            theme.text_dim,
            Align::Centre,
        );
    }
    y += ui.px(6);
    if batch.total > 0 {
        let fraction = batch.finished as f64 / batch.total.max(1) as f64;
        ui.meter(
            row(&mut y, ui.px(30)),
            fraction,
            &format!("{}/{}", batch.finished, batch.total),
            theme.accent,
        );
    }
    // Progress while running, the finished report afterwards; it stays
    // until the next batch starts.
    for (line, tone) in batch_report(batch) {
        let line_area = row(&mut y, ui.px(22));
        let colour = match tone {
            Tone::Dim => theme.text_dim,
            Tone::Good => theme.good,
            Tone::Alarm => theme.alarm,
        };
        ui.label(line_area, &line, colour, Align::Left);
        tip_if_truncated(ui, tooltip, line_area, &line, theme.body);
    }

    if !batch.errors.is_empty() {
        y += ui.px(4);
        ui.heading(
            row(&mut y, ui.px(28)),
            &format!("Errors ({})", batch.errors.len()),
        );
        let list_area = Rect::new(area.x + pad, y, full_w, (area.bottom() - pad - y).max(0));
        draw_error_list(ui, list_area, &batch.errors, error_scroll, tooltip);
    }
}

/// The advanced options pane, in place of the browser: one row per CLI
/// option, scrolled. Choices are dropdowns, switches checkboxes, values text
/// fields; each row's tooltip is the option's full `--help` text.
fn draw_advanced(
    ui: &mut Ui,
    area: Rect,
    advanced: &mut Advanced,
    error: Option<&str>,
    tooltip: &mut Tooltip,
) {
    let theme = ui.theme;
    ui.painter.fill_rect(area, theme.background);
    let pad = ui.px(12);
    let (header, body) = area.split_top(ui.px(68));
    let title = Rect::new(
        header.x + pad,
        header.y + pad,
        header.w - pad * 2,
        ui.px(28),
    );
    let (reset, title) = title.split_right(ui.px(150).min(title.w / 2));
    ui.heading(title, "Advanced options — the raw-autotune command line");
    if ui.button(reset, "Reset to defaults") {
        advanced.reset();
    }
    let note = Rect::new(
        header.x + pad,
        title.bottom() + ui.px(4),
        header.w - pad * 2,
        ui.px(22),
    );
    match error {
        Some(error) => {
            ui.label(note, error, theme.alarm, Align::Left);
            tip_if_hovered(ui, tooltip, note, error);
        }
        None => ui.label(
            note,
            "Blank or default values are not passed. Hover a row for its full help.",
            theme.text_dim,
            Align::Left,
        ),
    }

    let row_h = ui.px(30);
    let rows = advanced.specs.len() + 2 + advanced::MAIN_CONTROLS.len();
    let content = rows as i32 * row_h + pad;
    let (_, dy) = ui.input.take_scroll(body);
    if dy != 0.0 {
        advanced
            .scroll
            .scroll_by(-dy.round() as i32, body.h, content);
    }
    advanced.scroll.clamp_to(body.h, content);
    let mut list = body;
    if ScrollState::max_offset(body.h, content) > 0 {
        list.w -= ui.px(SCROLLBAR_W);
    }
    let offset = advanced.scroll.offset();
    let name_w = ui.px(250).min(list.w / 3);
    let control_w = ui.px(220).min(list.w / 3);
    ui.painter.push_clip(list);
    let mut y = list.y - offset;
    let Advanced {
        specs,
        values,
        dropdowns,
        focus,
        ..
    } = advanced;
    let mut hidden_heading = false;
    for (index, spec) in specs.iter().enumerate() {
        if spec.hidden && !hidden_heading {
            hidden_heading = true;
            let heading = Rect::new(list.x + pad, y, list.w - pad * 2, row_h);
            if heading.bottom() > list.y && heading.y < list.bottom() {
                ui.heading(
                    heading,
                    "Diagnostic and compatibility options (hidden in --help)",
                );
            }
            y += row_h;
        }
        let rect = Rect::new(list.x + pad, y, list.w - pad * 2, row_h);
        y += row_h;
        if rect.bottom() <= list.y || rect.y >= list.bottom() {
            continue;
        }
        let name = Rect::new(rect.x, rect.y, name_w, rect.h);
        let control = Rect::new(
            name.right() + ui.px(8),
            rect.y + ui.px(3),
            control_w,
            rect.h - ui.px(6),
        );
        let help = Rect::new(
            control.right() + ui.px(12),
            rect.y,
            (rect.right() - control.right() - ui.px(12)).max(0),
            rect.h,
        );
        let label = match &spec.kind {
            Kind::Value(value_name) => format!("{} {value_name}", spec.flag),
            _ => spec.flag.clone(),
        };
        let changed = match (&spec.kind, &values[index]) {
            (Kind::Flag, Value::Flag(on)) => *on,
            (Kind::Choice(choices), Value::Choice(i)) => {
                spec.default.as_deref() != choices.get(*i).map(String::as_str)
            }
            (Kind::Value(_), Value::Text(field)) => {
                let text = field.text().trim();
                !text.is_empty() && spec.default.as_deref() != Some(text)
            }
            _ => false,
        };
        let colour = if changed { theme.accent } else { theme.text };
        ui.label(name, &label, colour, Align::Left);
        match (&spec.kind, &mut values[index]) {
            (Kind::Flag, Value::Flag(on)) => {
                ui.checkbox(control, on, if *on { "on" } else { "off" });
            }
            (Kind::Choice(choices), Value::Choice(selected)) => {
                let options: Vec<&str> = choices.iter().map(String::as_str).collect();
                ui.dropdown(&mut dropdowns[index], control, &options, *selected);
            }
            (Kind::Value(_), Value::Text(field)) => {
                if ui.input.take_click(control) {
                    *focus = Some(index);
                }
                let placeholder = spec.default.as_deref().unwrap_or("not set");
                ui.text_field(field, control, placeholder, *focus == Some(index), false);
            }
            _ => {}
        }
        let short = advanced::short_help(&spec.help);
        ui.label(help, short, theme.text_dim, Align::Left);
        let mut full = spec.help.clone();
        if let Some(default) = &spec.default {
            full.push_str(&format!("\n\nDefault: {default}"));
        }
        tip_if_hovered(
            ui,
            tooltip,
            Rect::new(rect.x, rect.y, name_w, rect.h),
            &full,
        );
        tip_if_hovered(ui, tooltip, help, &full);
    }
    // What is not here, and where it went.
    let heading = Rect::new(list.x + pad, y, list.w - pad * 2, row_h);
    y += row_h;
    if heading.bottom() > list.y && heading.y < list.bottom() {
        ui.heading(heading, "Set elsewhere");
    }
    for (id, place) in advanced::MAIN_CONTROLS {
        let rect = Rect::new(list.x + pad, y, list.w - pad * 2, row_h);
        y += row_h;
        if rect.bottom() <= list.y || rect.y >= list.bottom() {
            continue;
        }
        let flag = format!("--{}", id.replace('_', "-"));
        let line = if *id == "inputs" {
            format!("INPUT: {place}")
        } else {
            format!("{flag}: {place}")
        };
        ui.label(rect, &line, theme.text_dim, Align::Left);
    }
    ui.painter.pop_clip();
    draw_scrollbar(ui, body, &mut advanced.scroll, content);
    // Open dropdown popups draw last, over everything else in the pane.
    for (index, spec) in advanced.specs.iter().enumerate() {
        if matches!(spec.kind, Kind::Choice(_))
            && let Some(pick) = advanced.dropdowns[index].draw(ui, area)
        {
            advanced.values[index] = Value::Choice(pick);
        }
    }
}

fn draw_error_list(
    ui: &mut Ui,
    area: Rect,
    errors: &[(PathBuf, String)],
    scroll: &mut ScrollState,
    tooltip: &mut Tooltip,
) {
    let theme = ui.theme;
    let row_h = ui.px(ERROR_ROW_H);
    let content = errors.len() as i32 * row_h;
    let (_, dy) = ui.input.take_scroll(area);
    if dy != 0.0 {
        scroll.scroll_by(-dy.round() as i32, area.h, content);
    }
    scroll.clamp_to(area.h, content);
    let mut list = area;
    if ScrollState::max_offset(area.h, content) > 0 {
        list.w -= ui.px(SCROLLBAR_W);
    }
    let offset = scroll.offset();
    let first = (offset / row_h).max(0) as usize;
    let last = (((offset + list.h) / row_h) as usize + 1).min(errors.len());
    ui.painter.push_clip(list);
    for (i, (path, message)) in errors.iter().enumerate().take(last).skip(first) {
        let rect = Rect::new(list.x, list.y + i as i32 * row_h - offset, list.w, row_h);
        let text = format!("{}: {message}", file_name(path));
        ui.label(rect, &text, theme.alarm, Align::Left);
        // Batches span folders, so the tooltip names the whole path.
        tip_if_hovered(ui, tooltip, rect, &format!("{}: {message}", path.display()));
    }
    ui.painter.pop_clip();
    draw_scrollbar(ui, area, scroll, content);
}

// --- small widgets -----------------------------------------------------------

/// A horizontal slider. Returns the new value when dragged or clicked.
fn slider(ui: &mut Ui, area: Rect, value: f32, min: f32, max: f32) -> Option<f32> {
    let theme = ui.theme;
    let track_h = ui.px(6);
    let track = Rect::new(area.x, area.y + (area.h - track_h) / 2, area.w, track_h);
    ui.painter
        .fill_rounded_rect(track, track_h / 2, theme.hover);
    let fraction = ((value - min) / (max - min).max(f32::EPSILON)).clamp(0.0, 1.0);
    let fill_w = (area.w as f32 * fraction).round() as i32;
    if fill_w > 0 {
        ui.painter.fill_rounded_rect(
            Rect::new(area.x, track.y, fill_w, track.h),
            track_h / 2,
            theme.accent,
        );
    }
    let knob_x = slider_knob_x(value, area, min, max);
    let knob_y = area.y as f32 + area.h as f32 / 2.0;
    ui.painter.fill_circle_aa(
        ui.kernel,
        knob_x as f32,
        knob_y,
        ui.scale.f(8.0),
        theme.text,
        255,
    );

    let active = ui.input.take_click(area) || ui.input.pressing(area);
    if !active {
        return None;
    }
    let (cursor_x, _) = ui.input.cursor()?;
    let next = slider_value_at(cursor_x, area, min, max);
    (next != value).then_some(next)
}

/// The slider value for a cursor x position: linear across the track,
/// clamped, snapped to whole numbers.
fn slider_value_at(cursor_x: i32, area: Rect, min: f32, max: f32) -> f32 {
    let t = ((cursor_x - area.x) as f32 / area.w.max(1) as f32).clamp(0.0, 1.0);
    (min + t * (max - min)).round().clamp(min, max)
}

/// The x of the knob centre for a slider value.
fn slider_knob_x(value: f32, area: Rect, min: f32, max: f32) -> i32 {
    let fraction = ((value - min) / (max - min).max(f32::EPSILON)).clamp(0.0, 1.0);
    area.x + (area.w as f32 * fraction).round() as i32
}

// --- pure helpers ------------------------------------------------------------

/// Request a tooltip with the full text when `value` does not fit `area` and
/// the cursor is over it. The fit test matches `draw_fitted`'s truncation
/// rule exactly, so a tooltip appears exactly when an ellipsis did.
fn tip_if_truncated(ui: &mut Ui, tooltip: &mut Tooltip, area: Rect, value: &str, style: TextStyle) {
    if area.w > 0 && ui.input.hovering(area) && ui.text.measure(value, style) > area.w {
        let colour = ui.theme.text;
        let lines = tip_lines(ui, value, style, colour);
        request_tip(ui, tooltip, lines);
    }
}

/// Request a tooltip with `value`, wrapped, whenever the cursor is over
/// `area` — for explanations and details, not just truncated labels.
pub(crate) fn tip_if_hovered(ui: &mut Ui, tooltip: &mut Tooltip, area: Rect, value: &str) {
    if area.w > 0 && ui.input.hovering(area) {
        let (style, colour) = (ui.theme.body, ui.theme.text);
        let lines = tip_lines(ui, value, style, colour);
        request_tip(ui, tooltip, lines);
    }
}

/// `value` as tooltip lines wrapped to the tooltip width.
fn tip_lines(
    ui: &mut Ui,
    value: &str,
    style: TextStyle,
    colour: u32,
) -> Vec<(String, TextStyle, u32)> {
    wrap_tip_text(ui.text, value, ui.px(TOOLTIP_MAX_W), style)
        .into_iter()
        .map(|line| (line, style, colour))
        .collect()
}

/// Show `lines` at the cursor.
fn request_tip(ui: &Ui, tooltip: &mut Tooltip, lines: Vec<(String, TextStyle, u32)>) {
    if let Some((x, y)) = ui.input.cursor() {
        tooltip.request(x, y, lines);
    }
}

/// What an undecodable tile shows instead of a picture: its format
/// (`CR3`, `HEIC`), so a missing preview still says what the file is.
fn tile_placeholder(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_uppercase())
        .filter(|ext| !ext.is_empty())
        .unwrap_or_else(|| "?".to_owned())
}

/// Tooltip line width in logical pixels: wrapped text honours it, and the
/// tooltip surface truncates against it as a backstop.
const TOOLTIP_MAX_W: i32 = 420;

/// The tooltip surface: a dark panel with a bright edge, wide enough for
/// paths, offset down-right of the cursor.
fn tooltip_style() -> TooltipStyle {
    TooltipStyle {
        fill: 0x00262e37,
        edge: 0x00526370,
        padding: 6,
        max_width: TOOLTIP_MAX_W,
        offset: (14, 18),
    }
}

/// Wrap tooltip text into lines that fit `max_width`, breaking after a
/// separator where possible so paths break after a `/` rather than mid-word.
/// A tooltip that truncated would defeat its own purpose, so every character
/// survives across the lines.
fn wrap_tip_text(
    text: &mut liminalkit_text::TextCache,
    value: &str,
    max_width: i32,
    style: TextStyle,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        if text.measure(rest, style) <= max_width {
            lines.push(rest.to_owned());
            break;
        }
        let mut fitting = 0;
        let mut last_break = 0;
        for (i, c) in rest.char_indices() {
            let end = i + c.len_utf8();
            if text.measure(&rest[..end], style) > max_width {
                break;
            }
            fitting = end;
            if matches!(c, '/' | ' ' | '_' | '-' | '.') {
                last_break = end;
            }
        }
        let mut end = last_break;
        if end == 0 {
            end = fitting;
        }
        if end == 0 {
            // Absurdly narrow: force one character so this terminates.
            end = rest.chars().next().map_or(0, |c| c.len_utf8());
        }
        lines.push(rest[..end].to_owned());
        rest = rest[end..].strip_prefix(' ').unwrap_or(&rest[end..]);
    }
    lines
}

/// Step the grid cursor and bring it into view; the scroll update lands the
/// next frame, after this frame was already drawn.
fn move_browser_cursor(
    cursor: &mut Option<usize>,
    scroll: &mut ScrollState,
    geom: &GridGeom,
    file_count: usize,
    delta: i32,
) {
    let Some(next) = step_index(*cursor, file_count, delta) else {
        return;
    };
    *cursor = Some(next);
    let columns = geom.columns.max(1);
    let row_top = (next / columns) as i32 * geom.tile_h;
    let content = grid_content_height(geom.tile_h, 0, columns, file_count);
    scroll.reveal(row_top, geom.tile_h, geom.viewport_h, content);
}

/// `src` scaled to fit inside `dest`, preserving aspect ratio, centred.
fn fit_rect(src_w: u32, src_h: u32, dest: Rect) -> Rect {
    if src_w == 0 || src_h == 0 || dest.w <= 0 || dest.h <= 0 {
        return Rect::new(dest.x, dest.y, 0, 0);
    }
    let scale = (dest.w as f32 / src_w as f32).min(dest.h as f32 / src_h as f32);
    let w = ((src_w as f32 * scale).round() as i32).max(1).min(dest.w);
    let h = ((src_h as f32 * scale).round() as i32).max(1).min(dest.h);
    Rect::new(dest.x + (dest.w - w) / 2, dest.y + (dest.h - h) / 2, w, h)
}

/// `src` scaled to cover `dest`, preserving aspect ratio, centred: the
/// overflow crops, for thumbnails that fill their tile edge to edge.
fn cover_rect(src_w: u32, src_h: u32, dest: Rect) -> Rect {
    if src_w == 0 || src_h == 0 || dest.w <= 0 || dest.h <= 0 {
        return Rect::new(dest.x, dest.y, 0, 0);
    }
    let scale = (dest.w as f32 / src_w as f32).max(dest.h as f32 / src_h as f32);
    let w = ((src_w as f32 * scale).round() as i32).max(1);
    let h = ((src_h as f32 * scale).round() as i32).max(1);
    Rect::new(dest.x + (dest.w - w) / 2, dest.y + (dest.h - h) / 2, w, h)
}

/// Arrow-key index navigation: `delta` is ±1 (or ±columns); `None` stays put.
fn step_index(current: Option<usize>, len: usize, delta: i32) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match current {
        Some(index) => Some((index as i32 + delta).clamp(0, len as i32 - 1) as usize),
        None if delta >= 0 => Some(0),
        None => Some(len - 1),
    }
}

fn default_output_dir() -> PathBuf {
    // The desktop, as the OS names it (Windows has no $HOME); then ~/Desktop
    // from $HOME; then $HOME; then the cwd.
    if let Some(desktop) = directories::UserDirs::new()
        .and_then(|dirs| dirs.desktop_dir().map(Path::to_path_buf))
        .filter(|dir| dir.is_dir())
    {
        return desktop;
    }
    let home = std::env::var("HOME").ok();
    resolve_output_dir(home.as_deref(), |path| path.is_dir())
}

/// Pure core of [`default_output_dir`], so the fallback chain is testable.
fn resolve_output_dir(home: Option<&str>, is_dir: impl Fn(&Path) -> bool) -> PathBuf {
    match home {
        Some(home) => {
            let desktop = PathBuf::from(home).join("Desktop");
            if is_dir(&desktop) {
                desktop
            } else {
                PathBuf::from(home)
            }
        }
        None => PathBuf::from("."),
    }
}

/// Where bookmarks live. The GUI was once "JXL Batch Studio"; bookmarks
/// saved under that name are copied over the first time.
fn bookmark_file() -> Option<PathBuf> {
    let file = directories::ProjectDirs::from("", "", "raw-autotune")
        .map(|dirs| dirs.config_dir().join("bookmarks.txt"))?;
    if !file.exists()
        && let Some(old) = directories::ProjectDirs::from("", "", "jxl-batch-studio")
            .map(|dirs| dirs.config_dir().join("bookmarks.txt"))
            .filter(|old| old.is_file())
    {
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::copy(old, &file);
    }
    Some(file)
}

fn file_name(path: &Path) -> &str {
    path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
}

/// The files a running batch has in flight: the earliest started, plus how
/// many more run alongside it.
fn working_summary(working: &[PathBuf]) -> Option<String> {
    let first = file_name(working.first()?);
    Some(match working.len() - 1 {
        0 => first.to_owned(),
        more => format!("{first} +{more} more"),
    })
}

/// Sidebar capacity line for a drive row's tooltip, kept beside the sidebar
/// code so drive details stay in one place.
fn drive_caption(drive: &Drive) -> String {
    let summary = capacity_summary(drive);
    if summary.is_empty() {
        drive.name.clone()
    } else {
        format!("{} — {summary}", drive.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{DecodedRgb, bitmap_from_decoded};
    use image::RgbImage;
    use liminalkit_shell::MouseButton;

    fn entry(name: &str) -> PhotoEntry {
        PhotoEntry {
            path: PathBuf::from(name),
            thumb: None,
            status: FileStatus::Pending,
            stamp: FileStamp::default(),
        }
    }

    // --- fit_rect ---------------------------------------------------------

    #[test]
    fn a_wide_image_fits_by_width_and_centres_vertically() {
        let dest = Rect::new(0, 0, 200, 200);
        assert_eq!(fit_rect(400, 100, dest), Rect::new(0, 75, 200, 50));
    }

    #[test]
    fn a_tall_image_fits_by_height_and_centres_horizontally() {
        let dest = Rect::new(10, 10, 200, 200);
        assert_eq!(fit_rect(100, 400, dest), Rect::new(85, 10, 50, 200));
    }

    #[test]
    fn an_exact_match_fills_the_destination() {
        let dest = Rect::new(0, 0, 64, 48);
        assert_eq!(fit_rect(64, 48, dest), dest);
    }

    #[test]
    fn degenerate_inputs_produce_an_empty_rect_rather_than_nan() {
        let dest = Rect::new(5, 5, 100, 100);
        assert!(fit_rect(0, 48, dest).is_empty());
        assert!(fit_rect(64, 0, dest).is_empty());
        assert!(fit_rect(64, 48, Rect::new(0, 0, 0, 50)).is_empty());
        // ...but a real image in a real rect always keeps at least one pixel.
        let fitted = fit_rect(10_000, 10_000, Rect::new(0, 0, 3, 3));
        assert_eq!((fitted.w, fitted.h), (3, 3));
    }

    // --- slider -----------------------------------------------------------

    fn slider_area() -> Rect {
        Rect::new(0, 0, 200, 28)
    }

    #[test]
    fn the_slider_maps_its_ends_to_min_and_max() {
        let area = slider_area();
        assert_eq!(slider_value_at(0, area, 1.0, 100.0), 1.0);
        assert_eq!(slider_value_at(200, area, 1.0, 100.0), 100.0);
    }

    #[test]
    fn the_slider_snaps_to_whole_numbers_and_clamps_outside() {
        let area = slider_area();
        assert_eq!(slider_value_at(100, area, 1.0, 100.0), 51.0);
        assert_eq!(slider_value_at(-50, area, 1.0, 100.0), 1.0);
        assert_eq!(slider_value_at(9999, area, 1.0, 100.0), 100.0);
    }

    #[test]
    fn the_knob_sits_where_its_value_would_be_clicked() {
        // Round-trip: the knob x for a value maps back to that value.
        let area = slider_area();
        for value in [1.0, 25.0, 60.0, 99.0, 100.0] {
            let x = slider_knob_x(value, area, 1.0, 100.0);
            assert_eq!(slider_value_at(x, area, 1.0, 100.0), value);
        }
    }

    #[test]
    fn text_scales_with_the_display_exactly_once() {
        // `Ui::new` converts the theme's logical font sizes to device
        // pixels; scaling them in `app_theme` too makes HiDPI text
        // scale² too big.
        for factor in [1.0, 1.5, 2.0] {
            let scale = Scale(factor);
            let mut buffer = WindowBuffer::new(8, 8);
            let mut text_cache = liminalkit_text::TextCache::new(font_set());
            let mut input = Input::new();
            let mut kernel = RasterKernel::new();
            let ui = Ui::new(
                Painter::new(&mut buffer),
                &mut text_cache,
                &mut input,
                app_theme(scale),
                scale,
                &mut kernel,
            );
            assert_eq!(ui.theme.body.size, 14.0 * factor, "body at {factor}x");
            assert_eq!(ui.theme.heading.size, 19.0 * factor, "heading at {factor}x");
        }
    }

    fn slider_harness<R>(
        input: &mut Input,
        run: impl FnOnce(&mut Ui<'_>) -> R,
    ) -> (WindowBuffer, R) {
        let mut buffer = WindowBuffer::new(220, 60);
        let mut text_cache = liminalkit_text::TextCache::new(font_set());
        let mut kernel = RasterKernel::new();
        let result;
        {
            let mut ui = Ui::new(
                Painter::new(&mut buffer),
                &mut text_cache,
                input,
                app_theme(Scale::ONE),
                Scale::ONE,
                &mut kernel,
            );
            ui.painter.clear(0);
            result = run(&mut ui);
        }
        (buffer, result)
    }

    fn click_at(x: f32, y: f32) -> Input {
        let mut input = Input::new();
        input.cursor_moved(x, y);
        input.mouse(MouseButton::Left, true);
        input
    }

    #[test]
    fn clicking_the_slider_track_moves_the_value_there() {
        let area = Rect::new(10, 10, 200, 28);
        let mut input = click_at(209.0, 24.0); // far right end
        let (_, next) = slider_harness(&mut input, |ui| slider(ui, area, 60.0, 1.0, 100.0));
        assert_eq!(next, Some(100.0));

        let mut input = click_at(10.0, 24.0); // far left end
        let (_, next) = slider_harness(&mut input, |ui| slider(ui, area, 60.0, 1.0, 100.0));
        assert_eq!(next, Some(1.0));
    }

    #[test]
    fn clicking_away_from_the_slider_changes_nothing() {
        let area = Rect::new(10, 10, 200, 28);
        let mut input = click_at(10.0, 55.0); // below the track
        let (_, next) = slider_harness(&mut input, |ui| slider(ui, area, 60.0, 1.0, 100.0));
        assert_eq!(next, None);
    }

    // --- bitmap conversion --------------------------------------------------

    #[test]
    fn decoded_rgb_becomes_opaque_xrgb_pixels() {
        let decoded = DecodedRgb {
            width: 2,
            height: 1,
            data: vec![255, 0, 0, 0, 255, 0],
        };
        let bitmap = bitmap_from_decoded(&decoded);
        assert_eq!((bitmap.width, bitmap.height), (2, 1));
        assert_eq!(bitmap.pixels, vec![0xffff_0000, 0xff00_ff00]);
    }

    // --- cover_rect ---------------------------------------------------------

    #[test]
    fn a_wide_image_covers_by_height_and_crops_the_sides() {
        let dest = Rect::new(0, 0, 200, 200);
        assert_eq!(cover_rect(400, 100, dest), Rect::new(-300, 0, 800, 200));
    }

    #[test]
    fn a_tall_image_covers_by_width_and_crops_top_and_bottom() {
        let dest = Rect::new(10, 10, 200, 200);
        assert_eq!(cover_rect(100, 400, dest), Rect::new(10, -290, 200, 800));
    }

    #[test]
    fn an_exact_match_covers_exactly() {
        let dest = Rect::new(0, 0, 64, 48);
        assert_eq!(cover_rect(64, 48, dest), dest);
    }

    #[test]
    fn cover_degenerate_inputs_produce_an_empty_rect_rather_than_nan() {
        let dest = Rect::new(5, 5, 100, 100);
        assert!(cover_rect(0, 48, dest).is_empty());
        assert!(cover_rect(64, 0, dest).is_empty());
        assert!(cover_rect(64, 48, Rect::new(0, 0, 0, 50)).is_empty());
    }

    // --- scrollbar geometry -------------------------------------------------

    #[test]
    fn the_thumb_is_proportional_but_never_tiny_or_taller_than_its_track() {
        // Half the content visible: half-height thumb.
        assert_eq!(scrollbar_thumb_h(400, 800, 20), 200);
        // Nearly everything visible: clamped to the minimum.
        assert_eq!(scrollbar_thumb_h(400, 40_000, 20), 20);
        // A track shorter than the minimum still fits its thumb.
        assert_eq!(scrollbar_thumb_h(10, 10_000, 20), 10);
    }

    #[test]
    fn dragging_maps_the_cursor_to_an_offset_centring_the_thumb() {
        let area = Rect::new(0, 100, 12, 400);
        // Ends of the track reach the ends of the content.
        assert_eq!(scrollbar_offset_for(100, area, 40, 800), 0);
        assert_eq!(scrollbar_offset_for(500, area, 40, 800), 800);
        // The middle of the track reaches the middle of the content.
        assert_eq!(scrollbar_offset_for(300, area, 40, 800), 400);
        // Past either end clamps rather than overshooting.
        assert_eq!(scrollbar_offset_for(-999, area, 40, 800), 0);
        assert_eq!(scrollbar_offset_for(9999, area, 40, 800), 800);
        // Degenerate inputs stay at the top.
        assert_eq!(scrollbar_offset_for(300, area, 40, 0), 0);
        assert_eq!(scrollbar_offset_for(300, area, 400, 800), 0);
    }

    // --- viewer pan ---------------------------------------------------------

    #[test]
    fn a_fitted_image_cannot_pan_but_a_zoomed_one_slides_to_its_edges() {
        // Smaller than the canvas: pinned to the centre.
        assert_eq!(clamp_pan((50, 50), (400, 300), (800, 600)), (0, 0));
        // Larger: clamped to half the overhang per axis.
        assert_eq!(
            clamp_pan((9999, -9999), (1000, 800), (800, 600)),
            (100, -100)
        );
        assert_eq!(clamp_pan((30, 40), (1000, 800), (800, 600)), (30, 40));
    }

    // --- index stepping -----------------------------------------------------

    #[test]
    fn arrows_step_the_cursor_and_stop_at_the_ends() {
        assert_eq!(step_index(Some(2), 5, 1), Some(3));
        assert_eq!(step_index(Some(4), 5, 1), Some(4));
        assert_eq!(step_index(Some(0), 5, -1), Some(0));
        assert_eq!(step_index(Some(1), 20, 4), Some(5));
        assert_eq!(step_index(Some(18), 20, 4), Some(19));
        assert_eq!(step_index(None, 5, 1), Some(0));
        assert_eq!(step_index(None, 5, -1), Some(4));
        assert_eq!(step_index(None, 0, 1), None);
    }

    // --- output dir fallback ------------------------------------------------

    #[test]
    fn the_output_dir_prefers_desktop_then_home_then_cwd() {
        let desktop_exists = |path: &Path| path.ends_with("Desktop");
        assert_eq!(
            resolve_output_dir(Some("/home/dk"), desktop_exists),
            PathBuf::from("/home/dk/Desktop")
        );
        let nothing_exists = |_: &Path| false;
        assert_eq!(
            resolve_output_dir(Some("/home/dk"), nothing_exists),
            PathBuf::from("/home/dk")
        );
        assert_eq!(resolve_output_dir(None, nothing_exists), PathBuf::from("."));
    }

    // --- misc labels --------------------------------------------------------

    #[test]
    fn every_file_status_has_a_short_label() {
        assert_eq!(status_label(&FileStatus::Pending), "pending");
        assert_eq!(
            status_label(&FileStatus::ThumbFailed("x".to_owned())),
            "no thumb"
        );
        let done = FileStatus::Done {
            output: PathBuf::from("x"),
            bytes: 1,
            note: None,
        };
        assert_eq!(status_label(&done), "done");
        assert_eq!(status_label(&FileStatus::Failed("x".to_owned())), "failed");
        assert_eq!(status_label(&FileStatus::Queued), "queued");
        assert_eq!(status_label(&FileStatus::Encoding), "encoding…");
        assert_eq!(status_label(&FileStatus::Cancelled), "cancelled");
        assert_eq!(status_label(&FileStatus::Paired), "paired");
    }

    #[test]
    fn durations_and_sizes_read_like_a_file_manager() {
        assert_eq!(format_duration(Duration::from_millis(800)), "0.8 s");
        assert_eq!(format_duration(Duration::from_secs(12)), "12 s");
        assert_eq!(format_duration(Duration::from_secs(192)), "3m 12s");
        assert_eq!(format_duration(Duration::from_secs(3900)), "1h 05m");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(2_400_000), "2.4 MB");
        assert_eq!(format_bytes(150_000_000), "150 MB");
    }

    #[test]
    fn a_finished_batch_reports_time_counts_and_sizes_until_the_next() {
        let mut batch = BatchState {
            total: 4,
            finished: 4,
            done: 3,
            started: Some(Instant::now()),
            elapsed: Some(Duration::from_secs(12)),
            input_bytes: 40_000_000,
            output_bytes: 6_000_000,
            ..BatchState::default()
        };
        batch
            .errors
            .push((PathBuf::from("bad.png"), "boom".to_owned()));
        let report = batch_report(&batch);
        assert_eq!(report[0], ("Finished in 12 s".to_owned(), Tone::Alarm));
        assert_eq!(report[1].0, "3 done · 1 failed");
        assert_eq!(report[2].0, "Avg 2.0 MB per photo · 4.0 s each");
        assert_eq!(report[3].0, "Total 6.0 MB from 40 MB (15%)");
        assert!(
            status_line(None, 0, 0, 0, &batch).starts_with("Finished in 12 s · 3 done · 1 failed")
        );
        // Nothing before the first batch.
        assert!(batch_report(&BatchState::default()).is_empty());
    }

    #[test]
    fn a_running_batch_estimates_the_time_left() {
        let batch = BatchState {
            total: 10,
            finished: 2,
            running: true,
            started: Some(Instant::now()),
            elapsed: Some(Duration::from_secs(20)),
            ..BatchState::default()
        };
        assert_eq!(batch.remaining(), Some(Duration::from_secs(80)));
    }

    #[test]
    fn file_names_fall_back_to_a_placeholder() {
        assert_eq!(file_name(Path::new("/a/b.png")), "b.png");
        assert_eq!(file_name(Path::new("/")), "?");
    }

    // --- selection model ----------------------------------------------------

    fn selection_app() -> StudioApp {
        let mut app = StudioApp::new();
        app.files = ["a.png", "b.png", "c.png"].into_iter().map(entry).collect();
        app
    }

    #[test]
    fn folder_checks_count_the_whole_subtree() {
        let mut selection = Selection::default();
        let trip = Path::new("trip");
        selection.select_tree(TreeScan {
            root: PathBuf::from("trip"),
            folders: vec![
                (
                    PathBuf::from("trip/day1"),
                    vec![PathBuf::from("trip/day1/a.jpg")],
                ),
                (
                    PathBuf::from("trip/day2"),
                    vec![PathBuf::from("trip/day2/b.jpg")],
                ),
            ],
            totals: vec![
                (PathBuf::from("trip/day1"), 1),
                (PathBuf::from("trip/day2"), 1),
                (PathBuf::from("trip"), 2),
            ],
            truncated: false,
        });
        // A sibling whose name sorts inside the subtree's range is not in it.
        selection.insert(PathBuf::from("trip extra/c.jpg"));
        assert_eq!(selection.folder_check(trip), FolderCheck::Full);
        assert_eq!(selection.in_tree(trip), 2);
        selection.remove(Path::new("trip/day2/b.jpg"));
        assert_eq!(selection.folder_check(trip), FolderCheck::Partial);
        assert_eq!(
            selection.folder_check(Path::new("trip/day1")),
            FolderCheck::Full
        );
        assert_eq!(
            selection.folder_check(Path::new("trip/day2")),
            FolderCheck::Empty
        );
        assert_eq!((selection.file_count(), selection.folder_count()), (2, 2));
        assert_eq!(selection_summary(2, 2), "2 folders selected · 2 photos");
        selection.clear_tree(trip);
        assert_eq!((selection.file_count(), selection.folder_count()), (1, 1));
    }

    #[test]
    fn a_listing_without_subfolders_knows_its_tree_total() {
        let mut selection = Selection::default();
        selection.note_listing(Path::new("leaf"), 1, false);
        selection.note_listing(Path::new("parent"), 1, true);
        selection.insert(PathBuf::from("leaf/a.jpg"));
        selection.insert(PathBuf::from("parent/b.jpg"));
        assert_eq!(selection.folder_check(Path::new("leaf")), FolderCheck::Full);
        // Unwalked subfolders might hold more photos.
        assert_eq!(
            selection.folder_check(Path::new("parent")),
            FolderCheck::Partial
        );
    }

    #[test]
    fn an_untouched_auto_selection_follows_the_open_folder() {
        let mut selection = Selection::default();
        assert!(selection.adopt_implicitly(Path::new("a"), vec![PathBuf::from("a/1.jpg")]));
        assert!(selection.adopt_implicitly(Path::new("b"), vec![PathBuf::from("b/2.jpg")]));
        assert!(!selection.contains(Path::new("a/1.jpg")));
        assert!(selection.contains(Path::new("b/2.jpg")));
        // Once the user picks something, browsing leaves the picks alone.
        selection.insert(PathBuf::from("b/3.jpg"));
        assert!(!selection.adopt_implicitly(Path::new("c"), vec![PathBuf::from("c/4.jpg")]));
        assert_eq!(selection.folder_count(), 1);
        assert_eq!(selection.file_count(), 2);
    }

    #[test]
    fn a_folder_checkbox_selects_its_whole_tree_beside_the_open_folder() {
        let root = std::env::temp_dir().join("jxl-studio-multi-test");
        let _ = std::fs::remove_dir_all(&root);
        let (one, two, deep) = (root.join("one"), root.join("two"), root.join("two/deep"));
        std::fs::create_dir_all(&one).expect("scratch dir");
        std::fs::create_dir_all(&deep).expect("scratch dir");
        let img = RgbImage::new(8, 8);
        img.save(one.join("a.png")).expect("fixture");
        img.save(two.join("b.png")).expect("fixture");
        img.save(deep.join("c.png")).expect("fixture");

        let mut app = StudioApp::new();
        app.open_folder(one.clone());
        assert_eq!(app.selected_count(), 1);
        // The click starts a background walk; its result is fed in here.
        app.apply(Pending::ToggleFolder(two.clone()));
        assert!(app.tree_scans.contains_key(&two));
        let scan = crate::jobs::scan_tree(&two, &AtomicBool::new(false), false);
        app.handle_worker_event(WorkerEvent::TreeScanned(scan));
        assert!(app.tree_scans.is_empty());
        assert_eq!(app.selection.folder_check(&two), FolderCheck::Full);
        assert_eq!((app.selected_count(), app.selection.folder_count()), (3, 3));
        // Browsing keeps every folder, and a tile can drop one file.
        app.open_folder(deep.clone());
        assert_eq!(app.selected_count(), 3);
        app.apply(Pending::ToggleSelect(0));
        assert_eq!(app.selection.folder_check(&two), FolderCheck::Partial);
        // A full tree clears in one click.
        app.apply(Pending::ToggleFolder(one.clone()));
        assert_eq!(app.selected_count(), 1);
        app.apply(Pending::ClearSelection);
        assert_eq!(app.selected_count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clicking_a_folder_being_walked_cancels_the_walk() {
        let mut app = StudioApp::new();
        let dir = std::env::temp_dir();
        app.apply(Pending::ToggleFolder(dir.clone()));
        app.apply(Pending::ToggleFolder(dir.clone()));
        assert!(app.tree_scans.is_empty());
        app.handle_worker_event(WorkerEvent::TreeScanned(TreeScan {
            root: dir,
            folders: vec![(PathBuf::from("x"), vec![PathBuf::from("x/a.jpg")])],
            ..TreeScan::default()
        }));
        assert_eq!(app.selected_count(), 0, "a cancelled walk selects nothing");
    }

    #[test]
    fn kept_structure_mirrors_folders_below_their_common_parent() {
        let day1 = Path::new("/photos/trip/day1");
        let day2 = Path::new("/photos/trip/day2");
        let trip = Path::new("/photos/trip");
        let root = common_ancestor(&[day1, day2, trip]);
        assert_eq!(root.as_deref(), Some(trip));
        assert_eq!(
            mirrored_subfolder(day1, root.as_deref()),
            PathBuf::from("day1")
        );
        assert_eq!(mirrored_subfolder(trip, root.as_deref()), PathBuf::new());
        // No common parent: the whole path, minus the root.
        assert_eq!(
            mirrored_subfolder(Path::new("/card/100CANON"), None),
            PathBuf::from("card/100CANON")
        );
    }

    #[test]
    fn select_all_and_none_cover_every_file() {
        let mut app = selection_app();
        app.select_all();
        assert_eq!(app.selected_count(), 3);
        app.select_none();
        assert_eq!(app.selected_count(), 0);
    }

    #[test]
    fn the_selection_is_by_path_not_index() {
        // Re-sorting the file list must not move the selection to other files.
        let mut app = selection_app();
        app.selection.insert(PathBuf::from("b.png"));
        app.files.reverse();
        assert_eq!(app.selected_count(), 1);
        assert!(app.selection.contains(Path::new("b.png")));
        let selected: Vec<&str> = app
            .files
            .iter()
            .filter(|e| app.selection.contains(&e.path))
            .map(|e| file_name(&e.path))
            .collect();
        assert_eq!(selected, vec!["b.png"]);
    }

    #[test]
    fn the_advanced_pane_renders_every_option_and_a_bad_value_reports() {
        let mut app = selection_app();
        app.advanced.open = true;
        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);
        app.render(&mut buffer, Scale::new(2.0));
        let background = Theme::default().background;
        let ink = buffer.pixels.iter().filter(|&&p| p != background).count();
        assert!(ink > 50_000, "the pane should paint rows, got {ink}");

        // Scroll to the end and render again: the hidden section and the
        // "set elsewhere" list are drawn too.
        app.advanced.scroll.scroll_by(100_000, 800, 1_000_000);
        app.render(&mut buffer, Scale::ONE);

        let sharpen = app
            .advanced
            .specs
            .iter()
            .position(|spec| spec.flag == "--sharpen")
            .expect("--sharpen");
        let Value::Text(field) = &mut app.advanced.values[sharpen] else {
            panic!("--sharpen takes a value");
        };
        field.set_text("9");
        assert!(app.raw_options().is_err(), "a bad value blocks the batch");
        app.render(&mut buffer, Scale::ONE);
        app.select_all();
        app.start_batch();
        assert!(!app.batch.running);
        assert!(
            app.batch
                .errors
                .iter()
                .any(|(source, message)| source == Path::new("Advanced options")
                    && message.contains("--sharpen")),
            "{:?}",
            app.batch.errors
        );
    }

    #[test]
    fn a_full_frame_renders_without_panicking_and_paints_beyond_the_background() {
        // Headless smoke test for the whole draw path: no window needed,
        // since `render` only paints into a buffer.
        let mut app = selection_app();
        app.select_all();
        let thumb = Rc::new(bitmap_from_decoded(&DecodedRgb {
            width: 4,
            height: 4,
            data: vec![200; 48],
        }));
        for entry in &mut app.files {
            entry.thumb = Some(Rc::clone(&thumb));
        }
        app.batch.status.insert(
            PathBuf::from("c.png"),
            FileStatus::Failed("boom".to_owned()),
        );
        app.batch.status.insert(
            PathBuf::from("a.png"),
            FileStatus::Done {
                output: PathBuf::from("out/a.jxl"),
                bytes: 2_400_000,
                note: None,
            },
        );
        app.batch.started = Some(Instant::now());
        app.batch.done = 1;
        app.batch.output_bytes = 2_400_000;
        app.selection.insert(PathBuf::from("elsewhere/z.png"));
        app.viewer_image = Some(bitmap_from_decoded(&DecodedRgb {
            width: 8,
            height: 6,
            data: vec![100; 144],
        }));
        app.viewer_index = Some(0);
        app.viewer_dims = Some((8, 6));
        app.source_dir = Some(PathBuf::from("/tmp/photos"));
        app.batch
            .errors
            .push((PathBuf::from("c.png"), "boom".to_owned()));
        app.batch.total = 3;
        app.batch.finished = 1;

        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);
        // ...and a HiDPI frame too, so scaled layout runs as well.
        app.render(&mut buffer, Scale::new(2.0));

        let background = Theme::default().background;
        let ink = buffer.pixels.iter().filter(|&&p| p != background).count();
        assert!(
            ink > 50_000,
            "a frame should paint well beyond the background, got {ink}"
        );

        // ...and a viewer frame, which owns the whole window.
        app.viewer_open = true;
        app.render(&mut buffer, Scale::ONE);
        let viewer_bg = 0x000b0e12;
        let painted = buffer
            .pixels
            .iter()
            .filter(|&&p| p != viewer_bg && p != background)
            .count();
        assert!(
            painted > 10_000,
            "the viewer should paint chrome and image, got {painted}"
        );
    }

    #[test]
    fn opening_a_folder_selects_everything_and_requests_thumbs() {
        let dir = std::env::temp_dir().join("jxl-studio-open-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let img = RgbImage::new(8, 8);
        img.save(dir.join("one.png")).expect("fixture");
        img.save(dir.join("two.png")).expect("fixture");
        std::fs::write(dir.join("notes.txt"), "not an image").expect("fixture");

        let mut app = StudioApp::new();
        app.open_folder(dir.clone());
        assert_eq!(app.files.len(), 2);
        assert_eq!(app.selected_count(), 2);
        assert_eq!(app.cursor, Some(0));
        assert!(!app.viewer_open);
        assert!(!app.viewer_loading);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_a_folder_marks_and_deselects_paired_jpegs() {
        let dir = std::env::temp_dir().join("jxl-studio-pair-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch dir");
        let img = RgbImage::new(8, 8);
        img.save(dir.join("shot.jpg")).expect("fixture");
        img.save(dir.join("solo.jpg")).expect("fixture");
        std::fs::write(dir.join("shot.cr2"), b"not a real raw").expect("fixture");

        let mut app = StudioApp::new();
        app.open_folder(dir.clone());
        assert_eq!(app.files.len(), 3);
        let paired: Vec<&str> = app
            .files
            .iter()
            .filter(|e| matches!(e.status, FileStatus::Paired))
            .map(|e| file_name(&e.path))
            .collect();
        assert_eq!(paired, vec!["shot.jpg"]);
        assert!(!app.selection.contains(&dir.join("shot.jpg")));
        assert!(app.selection.contains(&dir.join("shot.cr2")));
        assert!(app.selection.contains(&dir.join("solo.jpg")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_single_click_toggles_but_a_double_click_opens_the_viewer() {
        let mut app = selection_app();
        app.select_all();
        assert_eq!(app.selected_count(), 3);

        // First click: toggles off.
        app.apply(Pending::TileClick(1));
        assert_eq!(app.selected_count(), 2);
        assert!(!app.viewer_open);

        // Second click at once: toggles back on and opens the viewer.
        app.apply(Pending::TileClick(1));
        assert_eq!(app.selected_count(), 3);
        assert!(app.viewer_open);
        assert_eq!(app.viewer_index, Some(1));
    }

    #[test]
    fn reopening_the_shown_image_is_cached_until_autotune_changes() {
        let mut app = selection_app();
        app.viewer_index = Some(1);
        app.viewer_image = Some(bitmap_from_decoded(&DecodedRgb {
            width: 2,
            height: 1,
            data: vec![0; 6],
        }));
        app.viewer_autotune = true;
        app.autotune = true;
        app.request_viewer(1);
        assert!(!app.viewer_loading);
        app.autotune = false;
        app.request_viewer(1);
        assert!(app.viewer_loading);
        assert!(app.viewer_image.is_none());
    }

    #[test]
    fn the_batch_skips_jpegs_shadowed_by_a_raw_pair() {
        let mut app = StudioApp::new();
        app.files = ["shot.cr2", "shot.jpg", "solo.jpg"]
            .into_iter()
            .map(entry)
            .collect();
        app.select_all();
        app.start_batch();
        assert_eq!(app.batch.total, 2);
        assert_eq!(app.batch.skipped_paired, 1);
        let queued = |name: &str| app.batch.status.get(Path::new(name)).cloned();
        assert_eq!(queued("shot.cr2"), Some(FileStatus::Queued));
        assert_eq!(queued("shot.jpg"), None);
        assert_eq!(queued("solo.jpg"), Some(FileStatus::Queued));
    }

    #[test]
    fn browsing_mid_batch_is_allowed_and_keeps_batch_state() {
        let mut app = selection_app();
        app.select_all();
        app.start_batch();
        assert!(app.batch.running);
        let other = std::env::temp_dir().join("jxl-studio-browse-mid-batch");
        let _ = std::fs::create_dir_all(&other);
        app.apply(Pending::OpenFolder(other.clone()));
        assert_eq!(app.source_dir.as_deref(), Some(other.as_path()));
        assert_eq!(app.batch.status.len(), 3);
    }

    #[test]
    fn slow_clicks_on_different_tiles_just_toggle() {
        let mut app = selection_app();
        app.select_none();
        app.apply(Pending::TileClick(0));
        // A click elsewhere is never a double-click, however fast.
        app.apply(Pending::TileClick(2));
        assert!(!app.viewer_open);
        assert_eq!(app.selected_count(), 2);
    }

    #[test]
    fn moving_the_cursor_reveals_its_row() {
        // Three files in one column of 200px tiles, 250px visible.
        let geom = GridGeom {
            columns: 1,
            tile_h: 200,
            viewport_h: 250,
            visible: (0, 1),
        };
        let mut scroll = ScrollState::new();
        let mut cursor = Some(0);
        move_browser_cursor(&mut cursor, &mut scroll, &geom, 3, 2);
        assert_eq!(cursor, Some(2));
        // The last row (400..600 of 600px of content) is now visible.
        assert_eq!(scroll.offset(), 350);
    }

    #[test]
    fn a_label_wider_than_its_area_counts_as_truncated() {
        // The tooltip rule, against the real font: a long filename overflows
        // a tile caption but fits the toolbar.
        let mut text = liminalkit_text::TextCache::new(font_set());
        let style = liminalkit_text::TextStyle::new(FACE, 14.0);
        let name = "a_very_long_photo_filename_number_0_that_will_be_truncated.png";
        assert!(text.measure(name, style) > 188);
        assert!(text.measure("photo_01.png", style) <= 188);
    }

    fn tooltip_pending_for(cursor: (f32, f32), area: Rect, value: &str) -> bool {
        let mut input = Input::new();
        input.cursor_moved(cursor.0, cursor.1);
        let mut tooltip = Tooltip::new();
        let mut buffer = WindowBuffer::new(220, 60);
        let mut text_cache = liminalkit_text::TextCache::new(font_set());
        let mut kernel = RasterKernel::new();
        let mut ui = Ui::new(
            Painter::new(&mut buffer),
            &mut text_cache,
            &mut input,
            app_theme(Scale::ONE),
            Scale::ONE,
            &mut kernel,
        );
        tip_if_truncated(
            &mut ui,
            &mut tooltip,
            area,
            value,
            TextStyle::new(FACE, 14.0),
        );
        tooltip.is_pending()
    }

    #[test]
    fn a_hovered_truncated_label_requests_a_tooltip_and_nothing_else_does() {
        let area = Rect::new(10, 0, 100, 24);
        let long = "a_very_long_photo_filename_number_0_that_will_be_truncated.png";
        assert!(tooltip_pending_for((50.0, 12.0), area, long));
        // Fitting text under the cursor: nothing to show.
        assert!(!tooltip_pending_for((50.0, 12.0), area, "photo_01.png"));
        // Overflowing text the cursor is not over: nothing to show.
        assert!(!tooltip_pending_for((200.0, 50.0), area, long));
    }

    #[test]
    fn long_tooltip_text_wraps_into_fitting_lines_without_losing_chars() {
        let mut text = liminalkit_text::TextCache::new(font_set());
        let style = TextStyle::new(FACE, 14.0);
        let value = "a_very_long_photo_filename_number_0_that_will_be_truncated.png";
        let lines = wrap_tip_text(&mut text, value, 200, style);
        assert!(lines.len() > 1, "a 60-char name must wrap at 200px");
        for line in &lines {
            assert!(
                text.measure(line, style) <= 200,
                "{line:?} overflows its tooltip line"
            );
        }
        assert_eq!(lines.join(""), value);
        // Short text passes through untouched.
        assert_eq!(
            wrap_tip_text(&mut text, "photo_01.png", 200, style),
            vec!["photo_01.png".to_owned()]
        );
    }

    #[test]
    fn pressing_the_grid_scrollbar_track_jumps_the_content_there() {
        // Forty tiles in a 1360x840 window: 4 columns of 200px, 2000px of
        // content in a 714px viewport, scrollbar track at x 1052..1064.
        let mut app = StudioApp::new();
        app.files = (0..40)
            .map(|i| entry(&format!("photo_{i:02}.png")))
            .collect();
        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.grid_scroll.offset(), 0);

        app.input.cursor_moved(1058.0, 453.0);
        app.input.mouse(MouseButton::Left, true);
        app.render(&mut buffer, Scale::ONE);
        let offset = app.grid_scroll.offset();
        assert!(
            (400..900).contains(&offset),
            "a press mid-track should jump near the middle, got {offset}"
        );
        app.input.mouse(MouseButton::Left, false);
    }

    // --- pane dividers --------------------------------------------------------

    #[test]
    fn dragging_the_sidebar_divider_widens_the_sidebar() {
        // Default sidebar line at x 232 in a 1360x840 window.
        let mut app = StudioApp::new();
        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.sidebar_w, SIDEBAR_W as f32);

        app.input.cursor_moved(232.0, 400.0);
        app.input.mouse(MouseButton::Left, true);
        app.render(&mut buffer, Scale::ONE);
        assert!(app.divider_drag.is_some(), "pressing the divider grabs it");
        assert_eq!(
            app.sidebar_w, SIDEBAR_W as f32,
            "grabbing alone moves nothing"
        );

        app.input.cursor_moved(300.0, 400.0);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.sidebar_w, 300.0);

        // Past the browser's minimum the line stops but the drag — and its
        // resize cursor — continue.
        app.input.cursor_moved(1200.0, 400.0);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(
            app.sidebar_w,
            1360.0 - SETTINGS_W as f32 - BROWSER_MIN_W as f32
        );
        assert_eq!(app.cursor_shape(), CursorShape::ResizeHorizontal);

        app.input.mouse(MouseButton::Left, false);
        app.render(&mut buffer, Scale::ONE);
        assert!(app.divider_drag.is_none(), "releasing lets go");
        assert_eq!(
            app.sidebar_w,
            1360.0 - SETTINGS_W as f32 - BROWSER_MIN_W as f32
        );
    }

    #[test]
    fn dragging_the_settings_divider_grows_it_leftwards() {
        // Default settings line at x 1064 (1360 - 296) in a 1360x840 window.
        let mut app = StudioApp::new();
        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.settings_w, SETTINGS_W as f32);

        app.input.cursor_moved(1064.0, 400.0);
        app.input.mouse(MouseButton::Left, true);
        app.render(&mut buffer, Scale::ONE);
        assert!(app.divider_drag.is_some(), "pressing the divider grabs it");

        app.input.cursor_moved(1000.0, 400.0);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.settings_w, 360.0);

        app.input.mouse(MouseButton::Left, false);
        app.render(&mut buffer, Scale::ONE);
        assert!(app.divider_drag.is_none(), "releasing lets go");
    }

    #[test]
    fn pane_widths_clamp_so_no_pane_collapses() {
        // A 1360px body with default neighbours.
        assert_eq!(clamp_sidebar_w(50.0, 1360.0, 296.0), SIDEBAR_MIN_W as f32);
        assert_eq!(clamp_sidebar_w(2000.0, 1360.0, 296.0), 824.0);
        assert_eq!(clamp_sidebar_w(300.0, 1360.0, 296.0), 300.0);
        assert_eq!(clamp_settings_w(50.0, 1360.0, 232.0), SETTINGS_MIN_W as f32);
        assert_eq!(clamp_settings_w(2000.0, 1360.0, 232.0), 888.0);
        assert_eq!(clamp_settings_w(360.0, 1360.0, 232.0), 360.0);
        // A body narrower than all three minimums pins the dragged pane at
        // its minimum rather than inverting the range.
        assert_eq!(clamp_sidebar_w(500.0, 500.0, 200.0), SIDEBAR_MIN_W as f32);
        assert_eq!(clamp_settings_w(500.0, 500.0, 144.0), SETTINGS_MIN_W as f32);
    }

    #[test]
    fn a_grabbed_divider_keeps_its_press_from_the_tiles_underneath() {
        // The first tile column starts exactly at the sidebar line (x 232),
        // so a divider press is also a tile press — unless the divider,
        // updating before the panes draw, claims it first.
        let mut app = selection_app();
        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);

        app.input.cursor_moved(232.0, 200.0);
        app.input.mouse(MouseButton::Left, true);
        app.render(&mut buffer, Scale::ONE);
        assert!(app.divider_drag.is_some());
        assert_eq!(app.sidebar_w, SIDEBAR_W as f32);
        assert!(app.last_click.is_none(), "the tile never saw the press");
        assert_eq!(app.selected_count(), 0);
        app.input.mouse(MouseButton::Left, false);
        app.render(&mut buffer, Scale::ONE);
        assert!(app.divider_drag.is_none());

        // The same tile away from the divider still toggles.
        app.input.cursor_moved(300.0, 200.0);
        app.input.mouse(MouseButton::Left, true);
        app.render(&mut buffer, Scale::ONE);
        app.input.mouse(MouseButton::Left, false);
        assert!(app.divider_drag.is_none());
        assert_eq!(app.selected_count(), 1);
    }

    #[test]
    fn the_cursor_turns_into_a_resize_arrow_over_a_divider() {
        let mut app = StudioApp::new();
        let mut buffer = WindowBuffer::new(1360, 840);
        app.input.cursor_moved(232.0, 400.0);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.cursor_shape(), CursorShape::ResizeHorizontal);
        app.input.cursor_moved(1064.0, 400.0);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.cursor_shape(), CursorShape::ResizeHorizontal);
        app.input.cursor_moved(600.0, 400.0);
        app.render(&mut buffer, Scale::ONE);
        assert_eq!(app.cursor_shape(), CursorShape::Default);
    }

    #[test]
    fn encode_history_a_queued_batch_waits_for_the_choice_then_skips() {
        use raw_autotune::history::{EncodeRecord, HistoryStore};
        let dir = std::env::temp_dir().join(format!(
            "raw-autotune-gui-app-history-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (seen, new) = (dir.join("seen.png"), dir.join("new.png"));
        std::fs::write(&seen, b"encoded last week").unwrap();
        std::fs::write(&new, b"never encoded").unwrap();
        let database = dir.join("history.sqlite3");
        let store = HistoryStore::open(&database).unwrap();
        let id = store.identify(&seen).unwrap();
        let earlier = dir.join("seen.jxl");
        store
            .record(&EncodeRecord::at(
                &id,
                &earlier,
                OutputFormat::Jxl,
                90,
                1_793_620_000,
            ))
            .unwrap();
        drop(store);

        let mut app = StudioApp::new();
        app.history = History::spawn(Some(database));
        app.output_dir = dir.join("out");
        app.files = [&seen, &new]
            .into_iter()
            .map(|path| entry(&path.to_string_lossy()))
            .collect();
        app.select_all();
        app.start_batch();
        assert!(
            !app.batch.running,
            "nothing starts before the check answers"
        );
        assert!(app.history.showing());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !app.history.asking() {
            assert!(
                Instant::now() < deadline,
                "the history check never answered"
            );
            std::thread::sleep(Duration::from_millis(5));
            app.tick();
        }
        // The prompt draws in place of the browser.
        let mut buffer = WindowBuffer::new(1360, 840);
        app.render(&mut buffer, Scale::ONE);
        // A second Encode click while the prompt is up starts nothing.
        app.start_batch();
        assert!(!app.batch.running);

        app.apply(Pending::History(Choice::SkipEncoded));
        assert!(app.batch.running);
        assert_eq!((app.batch.total, app.batch.skipped_encoded), (1, 1));
        assert_eq!(app.batch.status.get(&new), Some(&FileStatus::Queued));
        assert_eq!(app.batch.status.get(&seen), None);
        assert!(!app.history.showing());
    }
}
