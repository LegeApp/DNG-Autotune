//! Navigation model: mounted drives, connected phones, saved bookmarks, and a
//! lazy folder tree.
//!
//! Copied from `image-viewer/src/places.rs` (GPL-3.0-or-later; see README.md
//! for how it combines into this AGPL-3.0-only binary); the Phones section
//! and [`RowKind::Phone`] were added here.
//!
//! Everything here is filesystem and string handling with no windowing
//! dependency, so the awkward parts — mount table parsing, bookmark
//! persistence, tree flattening — are testable without a display server.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use raw_autotune::phone::{self, DetectedPhone, ImportReport, PhoneSourceKind};

/// Mount points that exist for the system's benefit rather than the user's.
/// `sysinfo` already screens out pseudo-filesystems and snap loopbacks, so this
/// only has to remove the real-but-uninteresting mounts it keeps.
const HIDDEN_MOUNTS: &[&str] = &["/boot", "/snap", "/var/snap", "/var/lib/docker"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    pub path: PathBuf,
    pub name: String,
    /// Filesystem type, shown as a dim badge so two similarly named volumes
    /// can still be told apart.
    pub filesystem: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// One mounted volume as the platform reports it, before naming and filtering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDisk {
    pub mount: PathBuf,
    /// Device node, used to look up a filesystem label on Unix.
    pub device: String,
    pub filesystem: String,
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// Every mounted disk, most useful first.
#[must_use]
pub fn mounted_drives() -> Vec<Drive> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let raw: Vec<RawDisk> = disks
        .iter()
        .map(|disk| RawDisk {
            mount: disk.mount_point().to_path_buf(),
            device: disk.name().to_string_lossy().into_owned(),
            filesystem: disk.file_system().to_string_lossy().into_owned(),
            total_bytes: disk.total_space(),
            available_bytes: disk.available_space(),
        })
        .collect();
    browsable_drives(&raw, &disk_labels())
}

/// Turn the platform's disk list into the drives worth showing.
///
/// Split from [`mounted_drives`] so the filtering, naming, and ordering can be
/// tested without a real machine underneath.
#[must_use]
pub fn browsable_drives(disks: &[RawDisk], labels: &HashMap<String, String>) -> Vec<Drive> {
    let mut drives: Vec<Drive> = Vec::new();
    for disk in disks {
        if !disk.mount.is_absolute() {
            continue;
        }
        let mount = disk.mount.to_string_lossy();
        if HIDDEN_MOUNTS
            .iter()
            .any(|hidden| mount == *hidden || mount.starts_with(&format!("{hidden}/")))
        {
            continue;
        }
        if drives.iter().any(|drive| drive.path == disk.mount) {
            continue;
        }
        let label = disk
            .device
            .rsplit(['/', '\\'])
            .next()
            .and_then(|node| labels.get(node))
            .cloned();
        drives.push(Drive {
            name: drive_name(&disk.mount, label.as_deref()),
            filesystem: disk.filesystem.to_ascii_uppercase(),
            path: disk.mount.clone(),
            total_bytes: disk.total_bytes,
            available_bytes: disk.available_bytes,
        });
    }
    // The system disk first, then removable and secondary mounts, then the
    // rest — the order a user scans in.
    drives.sort_by(|left, right| {
        drive_rank(&left.path)
            .cmp(&drive_rank(&right.path))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    drives
}

fn drive_rank(path: &Path) -> u8 {
    if path == Path::new("/") || path.parent().is_none() {
        0
    } else if path.starts_with("/media") || path.starts_with("/run/media") {
        1
    } else if path.starts_with("/mnt") {
        2
    } else {
        3
    }
}

fn drive_name(mount: &Path, label: Option<&str>) -> String {
    if mount == Path::new("/") {
        return label.map_or_else(|| "System".to_owned(), str::to_owned);
    }
    let basename = mount
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A bare volume ID tells the user nothing; prefer a real label if there is
    // one, and otherwise keep the ID because it is at least unique.
    if looks_like_volume_id(&basename)
        && let Some(label) = label
    {
        return label.to_owned();
    }
    let name = if basename.is_empty() {
        // A Windows root such as `C:\` has no file name of its own.
        mount.to_string_lossy().into_owned()
    } else {
        basename
    };
    // Trim trailing separators so a drive root reads as `C:` on every platform,
    // including when the path is inspected by a host that does not treat the
    // backslash as a separator.
    let trimmed = name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        name
    } else {
        trimmed.to_owned()
    }
}

fn looks_like_volume_id(name: &str) -> bool {
    name.len() >= 8 && name.chars().all(|c| c.is_ascii_hexdigit())
}

/// Filesystem labels keyed by device node, read from `/dev/disk/by-label`.
#[cfg(unix)]
fn disk_labels() -> HashMap<String, String> {
    let mut labels = HashMap::new();
    let Ok(entries) = fs::read_dir("/dev/disk/by-label") else {
        return labels;
    };
    for entry in entries.filter_map(Result::ok) {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let Some(node) = target.file_name() else {
            continue;
        };
        labels.insert(
            node.to_string_lossy().into_owned(),
            unescape_label(&entry.file_name().to_string_lossy()),
        );
    }
    labels
}

#[cfg(not(unix))]
fn disk_labels() -> HashMap<String, String> {
    HashMap::new()
}

/// `by-label` names escape spaces and similar characters in octal.
#[cfg_attr(windows, allow(dead_code))] // read only from Linux mount tables
fn unescape_label(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let digits: String = chars.clone().take(3).collect();
        if digits.len() == 3
            && digits.chars().all(|d| ('0'..='7').contains(&d))
            && let Ok(code) = u8::from_str_radix(&digits, 8)
        {
            out.push(char::from(code));
            for _ in 0..3 {
                let _ = chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A compact human-readable capacity, e.g. `171 GB free of 940 GB`.
#[must_use]
pub fn capacity_summary(drive: &Drive) -> String {
    if drive.total_bytes == 0 {
        return String::new();
    }
    format!(
        "{} free of {}",
        short_bytes(drive.available_bytes),
        short_bytes(drive.total_bytes)
    )
}

fn short_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    let name = UNITS.get(unit).copied().unwrap_or("B");
    if unit == 0 || value >= 100.0 {
        format!("{value:.0} {name}")
    } else {
        format!("{value:.1} {name}")
    }
}

// ---------------------------------------------------------------------------
// Phones
// ---------------------------------------------------------------------------

/// What a finished phone job reports to the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhoneEvent {
    /// An import finished: browse `folder`, and say `summary`.
    Imported { folder: PathBuf, summary: String },
    /// An import failed; nothing already copied is undone.
    Failed { message: String },
}

/// Connected phones and the one import that may be running.
///
/// Detection and import both run on their own threads (MTP enumeration and
/// copying are slow); [`Phones::poll`] collects their results on the UI
/// thread. Each phone imports into its own folder under `base`
/// (`<Pictures>/Phone imports/<name> (<key>)`), and a repeat import copies
/// only files an earlier one did not — see [`raw_autotune::phone`].
#[derive(Debug)]
pub struct Phones {
    base: Option<PathBuf>,
    list: Vec<DetectedPhone>,
    detecting: Option<Receiver<Vec<DetectedPhone>>>,
    importing: Option<(PathBuf, Receiver<Result<ImportReport, String>>)>,
}

impl Phones {
    /// No phones yet; imports go under `base` (none: phones are not shown).
    #[must_use]
    pub fn new(base: Option<PathBuf>) -> Self {
        Self {
            base,
            list: Vec::new(),
            detecting: None,
            importing: None,
        }
    }

    /// Look for phones again, off the UI thread, unless a look is already
    /// running. `wake` is called when the answer is in.
    pub fn refresh(&mut self, wake: impl Fn() + Send + 'static) {
        if self.detecting.is_some() || self.base.is_none() {
            return;
        }
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new()
            .name("raw-autotune-phones".to_owned())
            .spawn(move || {
                // A detection error (no MTP service) is the same as no phone.
                let _ = tx.send(phone::detect_phones().unwrap_or_default());
                wake();
            });
        if spawned.is_ok() {
            self.detecting = Some(rx);
        }
    }

    /// Collect finished detection and import results.
    pub fn poll(&mut self) -> Option<PhoneEvent> {
        if let Some(rx) = &self.detecting {
            match rx.try_recv() {
                Ok(list) => {
                    self.list = list;
                    self.detecting = None;
                }
                Err(TryRecvError::Disconnected) => self.detecting = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let (folder, rx) = self.importing.as_ref()?;
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("the import stopped unexpectedly".to_owned()),
        };
        let folder = folder.clone();
        self.importing = None;
        Some(match result {
            Ok(report) => PhoneEvent::Imported {
                folder,
                summary: report.summary_line(),
            },
            Err(message) => PhoneEvent::Failed { message },
        })
    }

    /// The folder being imported into, while an import runs.
    #[must_use]
    pub fn importing(&self) -> Option<&Path> {
        self.importing.as_ref().map(|(folder, _)| folder.as_path())
    }

    /// The phone whose import folder is `folder`.
    #[must_use]
    pub fn by_folder(&self, folder: &Path) -> Option<&DetectedPhone> {
        let base = self.base.as_deref()?;
        self.list
            .iter()
            .find(|phone| phone.import_folder_in(base) == folder)
    }

    /// Start importing the phone whose row is `folder`. Returns the
    /// message to show, or an error if it cannot start.
    pub fn import(
        &mut self,
        folder: &Path,
        wake: impl Fn() + Send + 'static,
    ) -> Result<String, String> {
        if let Some(running) = self.importing() {
            return Err(format!(
                "An import into {} is still running.",
                running.display()
            ));
        }
        let phone = self
            .by_folder(folder)
            .cloned()
            .ok_or_else(|| "That phone is no longer connected.".to_owned())?;
        let (tx, rx) = channel();
        let destination = folder.to_path_buf();
        let message = format!(
            "Importing new files from {} into {}…",
            phone.display_name,
            destination.display()
        );
        std::thread::Builder::new()
            .name("raw-autotune-phone-import".to_owned())
            .spawn(move || {
                let result =
                    phone::import_phone(&phone, &destination).map_err(|e| format!("{e:#}"));
                let _ = tx.send(result);
                wake();
            })
            .map_err(|e| format!("could not start the import: {e}"))?;
        self.importing = Some((folder.to_path_buf(), rx));
        Ok(message)
    }

    /// Sidebar rows, one per phone, keyed by import folder.
    #[must_use]
    pub fn roots(&self) -> Vec<Root> {
        let Some(base) = self.base.as_deref() else {
            return Vec::new();
        };
        self.list
            .iter()
            .map(|phone| {
                let path = phone.import_folder_in(base);
                let detail = if self.importing() == Some(path.as_path()) {
                    "…".to_owned()
                } else {
                    match phone.source_kind {
                        PhoneSourceKind::Mtp => "MTP".to_owned(),
                        PhoneSourceKind::MountedFilesystem => "USB".to_owned(),
                    }
                };
                Root {
                    path,
                    label: phone.display_name.clone(),
                    detail,
                    kind: RowKind::Phone,
                }
            })
            .collect()
    }

    /// Replace the phone list directly (tests).
    #[cfg(test)]
    pub fn set_list(&mut self, list: Vec<DetectedPhone>) {
        self.list = list;
    }
}

// ---------------------------------------------------------------------------
// Bookmarks
// ---------------------------------------------------------------------------

/// Folders the user has pinned, persisted as one path per line.
///
/// A line-oriented file is deliberate: it survives a partially written save,
/// and the user can edit it by hand.
#[derive(Debug, Default)]
pub struct Bookmarks {
    file: Option<PathBuf>,
    entries: Vec<PathBuf>,
}

impl Bookmarks {
    #[must_use]
    pub fn load(file: Option<PathBuf>) -> Self {
        let entries = file
            .as_ref()
            .and_then(|path| fs::read_to_string(path).ok())
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let mut bookmarks = Self { file, entries };
        bookmarks.sort();
        bookmarks
    }

    #[must_use]
    pub fn entries(&self) -> &[PathBuf] {
        &self.entries
    }

    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        self.entries.iter().any(|entry| entry == path)
    }

    /// Add or remove `path`. Returns true if it is bookmarked afterwards.
    pub fn toggle(&mut self, path: &Path) -> bool {
        if let Some(index) = self.entries.iter().position(|entry| entry == path) {
            self.entries.remove(index);
            self.save();
            false
        } else {
            self.entries.push(path.to_path_buf());
            self.sort();
            self.save();
            true
        }
    }

    /// Drop a bookmark by path, wherever the user removed it from.
    pub fn remove(&mut self, path: &Path) {
        self.entries.retain(|entry| entry != path);
        self.save();
    }

    fn sort(&mut self) {
        self.entries.sort_by_key(|path| {
            (
                path.file_name()
                    .map(|name| name.to_string_lossy().to_lowercase())
                    .unwrap_or_default(),
                path.clone(),
            )
        });
        self.entries.dedup();
    }

    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = self
            .entries
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = fs::write(file, body + "\n");
    }
}

// ---------------------------------------------------------------------------
// Folder tree
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    Header,
    Place,
    Drive,
    /// A connected phone. Its path is the local folder it imports into;
    /// clicking it imports, then browses that folder.
    Phone,
    Bookmark,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    /// `None` for section headings, which are labels rather than targets.
    pub path: Option<PathBuf>,
    pub label: String,
    pub detail: String,
    pub depth: usize,
    pub kind: RowKind,
    pub expanded: bool,
}

impl TreeRow {
    /// A section heading is a label; everything else is a target.
    #[cfg(test)]
    #[must_use]
    pub const fn is_navigable(&self) -> bool {
        self.path.is_some()
    }
}

/// A root the tree hangs subfolders from.
#[derive(Debug, Clone)]
pub struct Root {
    pub path: PathBuf,
    pub label: String,
    pub detail: String,
    pub kind: RowKind,
}

/// Lazily expanded folder tree.
///
/// Children are read only when a node is first opened and then cached, so a
/// deep tree costs one `read_dir` per branch the user actually looks at.
#[derive(Debug, Default)]
pub struct Tree {
    expanded: BTreeSet<PathBuf>,
    children: HashMap<PathBuf, Vec<PathBuf>>,
}

impl Tree {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_expanded(&self, path: &Path) -> bool {
        self.expanded.contains(path)
    }

    pub fn toggle(&mut self, path: &Path) {
        if self.expanded.remove(path) {
            return;
        }
        self.load(path);
        self.expanded.insert(path.to_path_buf());
    }

    pub fn expand(&mut self, path: &Path) {
        if !self.expanded.contains(path) {
            self.load(path);
            self.expanded.insert(path.to_path_buf());
        }
    }

    /// Open every ancestor of `path` so it becomes visible in the tree.
    pub fn reveal(&mut self, path: &Path) {
        let mut ancestors: Vec<&Path> = path.ancestors().skip(1).collect();
        ancestors.reverse();
        for ancestor in ancestors {
            self.expand(ancestor);
        }
    }

    fn load(&mut self, path: &Path) {
        if self.children.contains_key(path) {
            return;
        }
        self.children
            .insert(path.to_path_buf(), read_subfolders(path));
    }

    #[must_use]
    pub fn children_of(&self, path: &Path) -> &[PathBuf] {
        self.children.get(path).map_or(&[], Vec::as_slice)
    }

    /// Flatten the tree into the rows the sidebar paints, in display order.
    #[must_use]
    pub fn rows(&self, sections: &[(String, Vec<Root>)]) -> Vec<TreeRow> {
        let mut rows = Vec::new();
        for (heading, roots) in sections {
            if roots.is_empty() {
                continue;
            }
            rows.push(TreeRow {
                path: None,
                label: heading.clone(),
                detail: String::new(),
                depth: 0,
                kind: RowKind::Header,
                expanded: false,
            });
            for root in roots {
                self.push_node(
                    &mut rows,
                    &root.path,
                    root.label.clone(),
                    root.detail.clone(),
                    root.kind,
                    0,
                );
            }
        }
        rows
    }

    fn push_node(
        &self,
        rows: &mut Vec<TreeRow>,
        path: &Path,
        label: String,
        detail: String,
        kind: RowKind,
        depth: usize,
    ) {
        let expanded = self.expanded.contains(path);
        rows.push(TreeRow {
            path: Some(path.to_path_buf()),
            label,
            detail,
            depth,
            kind,
            expanded,
        });
        if !expanded || depth > 32 {
            return;
        }
        for child in self.children_of(path) {
            let label = child.file_name().map_or_else(
                || child.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            self.push_node(
                rows,
                child,
                label,
                String::new(),
                RowKind::Folder,
                depth + 1,
            );
        }
    }
}

/// Visible subdirectories of `path`, sorted the way a file manager sorts them.
#[must_use]
pub fn read_subfolders(path: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else {
        return Vec::new();
    };
    let mut folders: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_dir())
                .unwrap_or_default()
        })
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_none_or(|name| !name.starts_with('.'))
        })
        // A directory with tens of thousands of subfolders would stall the
        // frame; the tree is for navigation, not exhaustive listing.
        .take(4096)
        .collect();
    folders.sort_by_key(|path| {
        path.file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    folders
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> HashMap<String, String> {
        HashMap::from([
            ("nvme0n1p3".to_owned(), "lubuntu_2504".to_owned()),
            ("nvme1n1p2".to_owned(), "Second".to_owned()),
        ])
    }

    fn disk(mount: &str, device: &str, filesystem: &str) -> RawDisk {
        RawDisk {
            mount: PathBuf::from(mount),
            device: device.to_owned(),
            filesystem: filesystem.to_owned(),
            total_bytes: 1_000_000_000_000,
            available_bytes: 250_000_000_000,
        }
    }

    /// What `sysinfo` reports on the development machine.
    fn sample() -> Vec<RawDisk> {
        vec![
            disk("/", "/dev/nvme0n1p3", "ext4"),
            disk("/boot/efi", "/dev/nvme0n1p4", "vfat"),
            disk("/mnt/Samsung980_1TB", "/dev/nvme1n1p2", "fuseblk"),
            disk("/media/dk/4668959A68958977", "/dev/nvme0n1p1", "ntfs3"),
        ]
    }

    #[test]
    fn every_real_disk_is_listed_and_system_mounts_are_not() {
        let drives = browsable_drives(&sample(), &labels());
        let mounts: Vec<_> = drives
            .iter()
            .map(|d| d.path.display().to_string())
            .collect();
        assert_eq!(
            mounts,
            vec!["/", "/media/dk/4668959A68958977", "/mnt/Samsung980_1TB"]
        );
    }

    #[test]
    fn drives_are_named_helpfully() {
        let drives = browsable_drives(&sample(), &labels());
        let names: Vec<_> = drives.iter().map(|d| d.name.as_str()).collect();
        // Root takes its filesystem label, a mount point keeps its own name.
        assert_eq!(names[0], "lubuntu_2504");
        assert_eq!(names[2], "Samsung980_1TB");
        assert_eq!(drives[2].filesystem, "FUSEBLK");
    }

    #[test]
    fn an_unlabelled_volume_id_is_kept_rather_than_dropped() {
        let drives = browsable_drives(&sample(), &HashMap::new());
        let windows = drives
            .iter()
            .find(|d| d.path == Path::new("/media/dk/4668959A68958977"));
        assert_eq!(windows.map(|d| d.name.as_str()), Some("4668959A68958977"));
    }

    #[test]
    fn a_labelled_volume_id_prefers_the_label() {
        let labels = HashMap::from([("nvme0n1p1".to_owned(), "Windows".to_owned())]);
        let drives = browsable_drives(&sample(), &labels);
        let windows = drives
            .iter()
            .find(|d| d.path == Path::new("/media/dk/4668959A68958977"));
        assert_eq!(windows.map(|d| d.name.as_str()), Some("Windows"));
    }

    #[test]
    fn a_windows_root_keeps_its_drive_letter() {
        // `C:\` has no file name, so the name comes from the trimmed mount.
        // Checked directly because such a path is only absolute on Windows.
        assert_eq!(drive_name(Path::new("C:\\"), None), "C:");
        assert_eq!(drive_name(Path::new("D:/"), None), "D:");
    }

    #[test]
    fn duplicate_mounts_are_listed_once() {
        let disks = vec![disk("/mnt/x", "/dev/sda1", "ext4"); 2];
        assert_eq!(browsable_drives(&disks, &HashMap::new()).len(), 1);
    }

    #[test]
    fn relative_mount_points_are_ignored() {
        assert!(browsable_drives(&[disk("relative", "x", "ext4")], &HashMap::new()).is_empty());
    }

    #[test]
    fn labels_with_escaped_spaces_are_readable() {
        assert_eq!(unescape_label("My\\040Photos"), "My Photos");
        assert_eq!(unescape_label("Plain"), "Plain");
    }

    #[test]
    fn capacity_reads_in_whole_units() {
        let drive = Drive {
            path: PathBuf::from("/"),
            name: "x".to_owned(),
            filesystem: "EXT4".to_owned(),
            total_bytes: 940_175_257_600,
            available_bytes: 171_557_031_936,
        };
        assert_eq!(capacity_summary(&drive), "172 GB free of 940 GB");
        assert!(
            capacity_summary(&Drive {
                total_bytes: 0,
                ..drive
            })
            .is_empty()
        );
    }

    #[test]
    fn bookmarks_round_trip_through_a_file() {
        let dir = std::env::temp_dir().join("image-viewer-bookmark-test");
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("bookmarks.txt");
        let mut bookmarks = Bookmarks::load(Some(file.clone()));
        assert!(bookmarks.entries().is_empty());
        assert!(bookmarks.toggle(Path::new("/mnt/photos")));
        assert!(bookmarks.contains(Path::new("/mnt/photos")));

        let reloaded = Bookmarks::load(Some(file.clone()));
        assert_eq!(reloaded.entries(), [PathBuf::from("/mnt/photos")]);

        let mut bookmarks = Bookmarks::load(Some(file.clone()));
        assert!(!bookmarks.toggle(Path::new("/mnt/photos")));
        assert!(Bookmarks::load(Some(file)).entries().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bookmark_can_be_removed_without_visiting_it() {
        let dir = std::env::temp_dir().join("image-viewer-bookmark-remove-test");
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("bookmarks.txt");
        let mut bookmarks = Bookmarks::load(Some(file.clone()));
        bookmarks.toggle(Path::new("/mnt/photos"));
        bookmarks.toggle(Path::new("/mnt/scans"));
        assert_eq!(bookmarks.entries().len(), 2);

        bookmarks.remove(Path::new("/mnt/photos"));
        assert!(!bookmarks.contains(Path::new("/mnt/photos")));
        assert!(bookmarks.contains(Path::new("/mnt/scans")));
        // The removal is durable, not just in memory.
        assert_eq!(
            Bookmarks::load(Some(file)).entries(),
            [PathBuf::from("/mnt/scans")]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_something_that_is_not_bookmarked_is_harmless() {
        let mut bookmarks = Bookmarks::load(None);
        bookmarks.toggle(Path::new("/a"));
        bookmarks.remove(Path::new("/b"));
        assert_eq!(bookmarks.entries(), [PathBuf::from("/a")]);
    }

    #[test]
    fn bookmarks_without_a_config_file_still_work_in_memory() {
        let mut bookmarks = Bookmarks::load(None);
        assert!(bookmarks.toggle(Path::new("/tmp/a")));
        assert!(bookmarks.contains(Path::new("/tmp/a")));
    }

    fn sections(root: &Path) -> Vec<(String, Vec<Root>)> {
        vec![(
            "DRIVES".to_owned(),
            vec![Root {
                path: root.to_path_buf(),
                label: "Test".to_owned(),
                detail: "EXT4".to_owned(),
                kind: RowKind::Drive,
            }],
        )]
    }

    #[test]
    fn a_collapsed_tree_shows_only_its_roots() {
        let tree = Tree::new();
        let rows = tree.rows(&sections(Path::new("/tmp")));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, RowKind::Header);
        assert!(!rows[0].is_navigable());
        assert_eq!(rows[1].kind, RowKind::Drive);
        assert!(!rows[1].expanded);
    }

    #[test]
    fn expanding_reveals_children_and_collapsing_hides_them() {
        let base = std::env::temp_dir().join("image-viewer-tree-test");
        let _ = fs::remove_dir_all(&base);
        for name in ["beta", "Alpha", ".hidden"] {
            let _ = fs::create_dir_all(base.join(name));
        }
        let mut tree = Tree::new();
        tree.toggle(&base);
        let rows = tree.rows(&sections(&base));
        let labels: Vec<_> = rows.iter().map(|row| row.label.as_str()).collect();
        // Case-insensitive order, and dotfiles stay out of the way.
        assert_eq!(labels, vec!["DRIVES", "Test", "Alpha", "beta"]);
        assert_eq!(rows[2].depth, 1);

        tree.toggle(&base);
        assert_eq!(tree.rows(&sections(&base)).len(), 2);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reveal_opens_every_ancestor() {
        let base = std::env::temp_dir().join("image-viewer-reveal-test");
        let deep = base.join("one").join("two");
        let _ = fs::create_dir_all(&deep);
        let mut tree = Tree::new();
        tree.reveal(&deep);
        assert!(tree.is_expanded(&base));
        assert!(tree.is_expanded(&base.join("one")));
        let rows = tree.rows(&sections(&base));
        assert!(rows.iter().any(|row| row.path.as_deref() == Some(&*deep)));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_from_the_sidebar_copies_then_reports_the_folder() {
        let base =
            std::env::temp_dir().join(format!("raw-autotune-gui-phone-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let device = base.join("SDCARD");
        fs::create_dir_all(device.join("DCIM/100CANON")).unwrap();
        fs::write(device.join("DCIM/100CANON/IMG_1.CR3"), b"raw").unwrap();
        let mut phones = Phones::new(Some(base.join("imports")));
        phones.set_list(vec![DetectedPhone::mounted(&device)]);
        let roots = phones.roots();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].kind, RowKind::Phone);
        assert_eq!(roots[0].label, "SDCARD");
        let folder = roots[0].path.clone();

        let wait = |phones: &mut Phones| loop {
            if let Some(event) = phones.poll() {
                return event;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        phones.import(&folder, || {}).unwrap();
        assert_eq!(phones.importing(), Some(folder.as_path()));
        assert!(phones.import(&folder, || {}).is_err(), "one at a time");
        let PhoneEvent::Imported {
            folder: done,
            summary,
        } = wait(&mut phones)
        else {
            panic!("import failed");
        };
        assert_eq!(done, folder);
        assert!(summary.contains("1 new file(s)"), "{summary}");
        assert!(folder.join("DCIM/100CANON/IMG_1.CR3").is_file());

        phones.import(&folder, || {}).unwrap();
        let PhoneEvent::Imported { summary, .. } = wait(&mut phones) else {
            panic!("import failed");
        };
        assert!(summary.contains("0 new file(s)"), "{summary}");
        assert!(phones.import(&base.join("nope"), || {}).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_missing_folder_expands_to_nothing_rather_than_failing() {
        let mut tree = Tree::new();
        let missing = Path::new("/definitely/not/here");
        tree.toggle(missing);
        assert!(tree.is_expanded(missing));
        assert!(tree.children_of(missing).is_empty());
    }
}

#[cfg(test)]
mod live {
    /// Not an assertion about this machine: prints what the running system
    /// reports so drive discovery can be eyeballed with `--nocapture`.
    #[test]
    fn report_this_machines_drives() {
        for drive in super::mounted_drives() {
            println!(
                "{:<24} {:<8} {:<24} {}",
                drive.name,
                drive.filesystem,
                super::capacity_summary(&drive),
                drive.path.display()
            );
        }
    }
}
