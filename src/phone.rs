//! Phone import: find connected phones and copy their photos and videos into
//! a local folder, fetching only what an earlier import did not.
//!
//! Ported from OpenArc's `phone_backup` without its archive concepts. A phone
//! is found over Windows MTP (the bundled `winmtp` crate) on Windows, and as a
//! mounted filesystem elsewhere: a removable-media mount that has a `DCIM`
//! folder, or a GVFS `mtp:`/`gphoto2:` mount.
//!
//! # The import rules
//!
//! * Only the phone's media folders are read: top-level (or one level down,
//!   under a storage volume) folders named as in [`PHONE_MEDIA_DIRS`]. Hidden
//!   files and folders (a leading `.`, e.g. Android's `DCIM/.thumbnails`) are
//!   skipped.
//! * A file is identified by its path relative to the phone root, compared
//!   case-insensitively on Windows. The manifest ([`MANIFEST_FILE_NAME`], in
//!   the destination folder) records each imported file's size and
//!   modification time (0 over MTP). A file whose path, size and time match
//!   the manifest is skipped, even if its local copy has since been deleted:
//!   deleting a local copy is the user's decision and a re-import does not
//!   undo it. Delete the manifest to import everything again.
//! * **Nothing is ever overwritten.** A local file already at the target
//!   path with the same size and no manifest entry is adopted as already
//!   imported (a lost manifest does not duplicate a library); otherwise the
//!   new file is written beside it as `name (2).ext`, `name (3).ext`, ...
//!   A file changed on the phone (same path, different size or time) is
//!   imported that way too, keeping the earlier copy.
//! * A file renamed on the phone is a new path, so it is imported again under
//!   its new name; the copy under the old name is kept. (OpenArc's staging
//!   cache pruned the old copy; an import folder is the user's library, so
//!   nothing in it is ever deleted.)
//! * **Nothing on the device is modified or deleted**; it is only read.
//! * Copies go to a hidden `.partial` file first and are renamed into place
//!   when complete, so an interrupted import leaves no truncated photo.
//!
//! Every listing is sorted and the manifest is a sorted map, so the report
//! and the manifest bytes do not depend on directory or hash order.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Folder names (any case) imported from a phone. OpenArc's list without
/// `documents`, `download` and `downloads`, which hold no camera output and
/// would pull arbitrary files into a photo library.
pub const PHONE_MEDIA_DIRS: &[&str] = &[
    "dcim", "pictures", "picture", "camera", "videos", "video", "movies",
];

/// The per-device manifest, written in the destination folder.
pub const MANIFEST_FILE_NAME: &str = ".raw-autotune-phone-import.json";

/// The manifest format version.
pub const MANIFEST_VERSION: u32 = 1;

/// How a phone is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhoneSourceKind {
    /// Windows Portable Devices (MTP), Windows only.
    Mtp,
    /// A directory tree: a mass-storage mount or a GVFS MTP/PTP mount.
    MountedFilesystem,
}

/// A connected phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedPhone {
    /// Stable identity: the MTP device id, or `fs:` and the canonical root.
    pub id: String,
    /// What to show the user.
    pub display_name: String,
    /// How it is reached.
    pub source_kind: PhoneSourceKind,
    /// The root directory, for [`PhoneSourceKind::MountedFilesystem`].
    pub root: Option<PathBuf>,
}

impl DetectedPhone {
    /// A mounted-filesystem phone at `root`, named after the folder.
    #[must_use]
    pub fn mounted(root: &Path) -> Self {
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Self {
            id: format!("fs:{}", root.to_string_lossy()),
            display_name: display_name_from_path(&root),
            source_kind: PhoneSourceKind::MountedFilesystem,
            root: Some(root),
        }
    }

    /// The 16-hex-digit key derived from [`Self::id`].
    #[must_use]
    pub fn device_key(&self) -> String {
        device_key(&self.id)
    }

    /// `<base>/<display name> (<first 8 digits of the device key>)`: a folder
    /// per device that stays readable and does not collide when two phones
    /// of the same model are connected.
    #[must_use]
    pub fn import_folder_in(&self, base: &Path) -> PathBuf {
        let name = sanitize_component(self.display_name.trim());
        let name = if name.is_empty() {
            "Phone".to_owned()
        } else {
            name
        };
        let key = self.device_key();
        base.join(format!("{name} ({})", &key[..8]))
    }
}

/// The folder phone imports go under by default:
/// `<Pictures>/Phone imports`, else `<home>/Phone imports`.
#[must_use]
pub fn default_import_base() -> Option<PathBuf> {
    let dirs = directories::UserDirs::new()?;
    let base = dirs
        .picture_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs.home_dir().to_path_buf());
    Some(base.join("Phone imports"))
}

/// What one [`import_phone`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    /// The phone's display name.
    pub display_name: String,
    /// [`device_key`] of the phone's id.
    pub device_key: String,
    /// The folder imported into.
    pub destination: PathBuf,
    /// Media files found on the phone.
    pub total_files: usize,
    /// Files copied this time.
    pub copied: usize,
    /// Files skipped because an earlier import (the manifest) has them.
    pub already_imported: usize,
    /// Files adopted because an identical-size local file was already there.
    pub already_present: usize,
    /// Copied files written under a new name so as not to overwrite a
    /// different local file, as `(phone path, local path)`, relative.
    pub renamed: Vec<(String, String)>,
}

impl ImportReport {
    /// One line for a status bar or terminal.
    #[must_use]
    pub fn summary_line(&self) -> String {
        let mut line = format!(
            "{}: {} new file(s) copied, {} already imported",
            self.display_name,
            self.copied,
            self.already_imported + self.already_present
        );
        if !self.renamed.is_empty() {
            line.push_str(&format!(
                ", {} renamed to avoid overwriting",
                self.renamed.len()
            ));
        }
        line
    }
}

/// Every connected phone, sorted by name then id.
pub fn detect_phones() -> Result<Vec<DetectedPhone>> {
    #[cfg(windows)]
    let mut phones = mtp::detect()?;
    #[cfg(not(windows))]
    let mut phones = detect_phones_under(&mount_roots());
    phones.sort_by(|a, b| {
        a.display_name
            .to_lowercase()
            .cmp(&b.display_name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    phones.dedup_by(|a, b| a.id == b.id);
    Ok(phones)
}

/// Mounted-filesystem phones under `roots` (directories holding mount
/// points, such as `/media/<user>`). A child named `mtp:...`/`gphoto2:...`
/// (GVFS) is a phone; otherwise a child with a `DCIM` folder, directly or
/// under one storage volume, is a phone (and so is a root that itself has
/// a `DCIM` folder).
/// DCIM is required because Pictures/Videos folders are common on ordinary
/// backup drives. Sorted by id.
#[must_use]
pub fn detect_phones_under(roots: &[PathBuf]) -> Vec<DetectedPhone> {
    let mut phones = BTreeMap::new();
    for root in roots {
        let mut candidates = vec![root.clone()];
        candidates.extend(sorted_children(root).into_iter().filter(|p| p.is_dir()));
        for candidate in candidates {
            let name = candidate
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            let phone = if name.starts_with("mtp:") || name.starts_with("gphoto2:") {
                let mut phone = DetectedPhone::mounted(&candidate);
                phone.display_name = gvfs_display_name(&name);
                Some(phone)
            } else if has_dcim(&candidate)
                || (candidate != *root && has_dcim_in_a_volume(&candidate))
            {
                Some(DetectedPhone::mounted(&candidate))
            } else {
                None
            };
            if let Some(phone) = phone {
                phones.entry(phone.id.clone()).or_insert(phone);
            }
        }
    }
    phones.into_values().collect()
}

/// The removable-media roots of the current user: `/run/media/$USER`,
/// `/media/$USER`, and every `/run/user/<uid>/gvfs`. Not `/mnt` (permanent
/// drives) nor bare `/media` (every user's mounts).
#[cfg(not(windows))]
fn mount_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(user) = std::env::var("USER") {
        roots.push(PathBuf::from(format!("/run/media/{user}")));
        roots.push(PathBuf::from(format!("/media/{user}")));
    }
    for entry in sorted_children(Path::new("/run/user")) {
        roots.push(entry.join("gvfs"));
    }
    roots.retain(|root| root.is_dir());
    roots
}

/// Import `phone`'s media into `destination` (created if needed). See the
/// module documentation for the rules.
pub fn import_phone(phone: &DetectedPhone, destination: &Path) -> Result<ImportReport> {
    match phone.source_kind {
        PhoneSourceKind::MountedFilesystem => {
            let root = phone
                .root
                .clone()
                .or_else(|| phone.id.strip_prefix("fs:").map(PathBuf::from))
                .ok_or_else(|| anyhow!("{} has no root folder", phone.display_name))?;
            import_from_directory(&root, phone, destination)
        }
        PhoneSourceKind::Mtp => {
            #[cfg(windows)]
            {
                mtp::import(phone, destination)
            }
            #[cfg(not(windows))]
            {
                bail!("MTP import is only available on Windows")
            }
        }
    }
}

/// Import from a phone mounted at `root`; `phone` names the device (its id
/// keys the manifest). [`import_phone`] for a mounted phone calls this.
pub fn import_from_directory(
    root: &Path,
    phone: &DetectedPhone,
    destination: &Path,
) -> Result<ImportReport> {
    let files = collect_directory_files(root)?;
    import_files(phone, destination, files, |file| {
        let path = root.join(&file.device_path);
        let reader = fs::File::open(&path)
            .with_context(|| format!("failed to open {} on the phone", path.display()))?;
        Ok(Box::new(reader))
    })
}

/// One file on the device, as the import core sees it.
#[derive(Debug, Clone)]
pub(crate) struct SourceFile {
    /// Path relative to the phone root, `/`-separated, as found.
    device_path: String,
    /// Where it goes under the destination (sanitized components).
    local_rel: PathBuf,
    size: u64,
    mtime_secs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    device_id: String,
    display_name: String,
    /// Keyed by the normalized device path.
    files: BTreeMap<String, ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ManifestEntry {
    size: u64,
    mtime_secs: u64,
    /// Where the copy was written, relative to the destination, `/`-separated.
    local: String,
}

/// Save the manifest this often (in copied files) during a long import, so
/// an interrupted one does not start over.
const MANIFEST_SAVE_EVERY: usize = 25;

/// The shared core: compare `files` with the manifest and copy what is new.
pub(crate) fn import_files(
    phone: &DetectedPhone,
    destination: &Path,
    mut files: Vec<SourceFile>,
    mut open: impl FnMut(&SourceFile) -> Result<Box<dyn Read>>,
) -> Result<ImportReport> {
    fs::create_dir_all(destination)
        .with_context(|| format!("failed to create {}", destination.display()))?;
    let manifest_path = destination.join(MANIFEST_FILE_NAME);
    let mut manifest = load_manifest(&manifest_path)?;
    if !manifest.device_id.is_empty() && manifest.device_id != phone.id {
        bail!(
            "{} holds the import manifest of another device ({}); choose another folder",
            destination.display(),
            manifest.display_name
        );
    }
    manifest.version = MANIFEST_VERSION;
    manifest.device_id = phone.id.clone();
    manifest.display_name = phone.display_name.clone();

    files.sort_by(|a, b| a.device_path.cmp(&b.device_path));
    let mut report = ImportReport {
        display_name: phone.display_name.clone(),
        device_key: phone.device_key(),
        destination: destination.to_path_buf(),
        total_files: files.len(),
        copied: 0,
        already_imported: 0,
        already_present: 0,
        renamed: Vec::new(),
    };
    // Local paths earlier imports wrote: a file there is a previous copy,
    // never one of the user's to adopt.
    let mut ours: std::collections::BTreeSet<String> =
        manifest.files.values().map(|e| e.local.clone()).collect();
    let mut unsaved = 0usize;
    for file in &files {
        let key = normalize_key(&file.device_path);
        if manifest
            .files
            .get(&key)
            .is_some_and(|entry| entry.size == file.size && entry.mtime_secs == file.mtime_secs)
        {
            report.already_imported += 1;
            continue;
        }
        let wanted = destination.join(&file.local_rel);
        let wanted_rel = rel_string(&file.local_rel);
        let local = if !ours.contains(&wanted_rel)
            && fs::metadata(&wanted).is_ok_and(|m| m.is_file() && m.len() == file.size)
        {
            report.already_present += 1;
            wanted_rel
        } else {
            let target = free_path(&wanted);
            if let Err(error) = open(file).and_then(|reader| copy_new(reader, &target)) {
                // Keep what was imported so far before giving up.
                save_manifest(&manifest_path, &manifest)?;
                return Err(error);
            }
            let local = rel_string(target.strip_prefix(destination).unwrap_or(&target));
            if target != wanted {
                report
                    .renamed
                    .push((file.device_path.clone(), local.clone()));
            }
            report.copied += 1;
            unsaved += 1;
            local
        };
        ours.insert(local.clone());
        manifest.files.insert(
            key,
            ManifestEntry {
                size: file.size,
                mtime_secs: file.mtime_secs,
                local,
            },
        );
        if unsaved >= MANIFEST_SAVE_EVERY {
            save_manifest(&manifest_path, &manifest)?;
            unsaved = 0;
        }
    }
    save_manifest(&manifest_path, &manifest)?;
    Ok(report)
}

/// Copy `reader` to `target`, which must not exist, through a `.partial`
/// sibling. Never replaces an existing file.
fn copy_new(mut reader: Box<dyn Read>, target: &Path) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let partial = parent.join(format!(".{name}.partial"));
    {
        let mut out = fs::File::create(&partial)
            .with_context(|| format!("failed to create {}", partial.display()))?;
        std::io::copy(&mut reader, &mut out)
            .with_context(|| format!("failed to copy to {}", partial.display()))?;
        out.flush()?;
        out.sync_all().ok();
    }
    if target.exists() {
        let _ = fs::remove_file(&partial);
        bail!(
            "{} appeared during the import; not overwriting it",
            target.display()
        );
    }
    fs::rename(&partial, target)
        .with_context(|| format!("failed to move the copy into {}", target.display()))
}

/// `wanted` if free, else `stem (2).ext`, `stem (3).ext`, ...
fn free_path(wanted: &Path) -> PathBuf {
    if !wanted.exists() {
        return wanted.to_path_buf();
    }
    let parent = wanted.parent().unwrap_or_else(|| Path::new(""));
    let stem = wanted
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = wanted
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    (2u32..)
        .map(|n| parent.join(format!("{stem} ({n}){extension}")))
        .find(|candidate| !candidate.exists())
        .expect("an unused name")
}

/// Media files of a phone mounted at `root`: under media folders at the top
/// level or one level down (a storage volume such as GVFS's "Internal shared
/// storage"), hidden entries skipped, sorted.
fn collect_directory_files(root: &Path) -> Result<Vec<SourceFile>> {
    anyhow::ensure!(root.is_dir(), "phone folder not found: {}", root.display());
    let mut media_dirs = Vec::new();
    for child in sorted_children(root) {
        if !child.is_dir() || is_hidden(&child) {
            continue;
        }
        if is_media_dir(&child) {
            media_dirs.push(child);
        } else {
            media_dirs.extend(
                sorted_children(&child)
                    .into_iter()
                    .filter(|grandchild| grandchild.is_dir() && is_media_dir(grandchild)),
            );
        }
    }
    let mut files = Vec::new();
    for dir in media_dirs {
        let walker = walkdir::WalkDir::new(&dir)
            .follow_links(false)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|entry| entry.depth() == 0 || !is_hidden(entry.path()));
        for entry in walker {
            let entry = entry.with_context(|| format!("failed while reading {}", dir.display()))?;
            if !entry.file_type().is_file() {
                continue;
            }
            let metadata = entry
                .metadata()
                .with_context(|| format!("failed to read {}", entry.path().display()))?;
            let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
            let components: Vec<String> = relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            files.push(source_file(
                &components,
                metadata.len(),
                metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs()),
            ));
        }
    }
    Ok(files)
}

/// Build a [`SourceFile`] from the device path's components.
pub(crate) fn source_file(components: &[String], size: u64, mtime_secs: u64) -> SourceFile {
    let local_rel = components
        .iter()
        .map(|c| sanitize_component(c))
        .map(|c| {
            if c.is_empty() || c == "." || c == ".." {
                "_".to_owned()
            } else {
                c
            }
        })
        .collect::<PathBuf>();
    SourceFile {
        device_path: components.join("/"),
        local_rel,
        size,
        mtime_secs,
    }
}

/// Replace characters no common filesystem accepts in a name.
fn sanitize_component(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect::<String>()
        .trim_end_matches([' ', '.'])
        .to_owned()
}

fn rel_string(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// The manifest key: the device path, case-folded on Windows (whose MTP and
/// FAT paths are case-insensitive), as OpenArc did.
fn normalize_key(device_path: &str) -> String {
    let key = device_path.replace('\\', "/");
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

fn load_manifest(path: &Path) -> Result<Manifest> {
    if !path.exists() {
        return Ok(Manifest::default());
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

fn save_manifest(path: &Path, manifest: &Manifest) -> Result<()> {
    let json = serde_json::to_string_pretty(manifest)? + "\n";
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, json).with_context(|| format!("failed to write {}", temp.display()))?;
    fs::rename(&temp, path).with_context(|| format!("failed to write {}", path.display()))
}

/// The first 16 hex digits of SHA-256 of the device id (OpenArc's key).
#[must_use]
pub fn device_key(device_id: &str) -> String {
    Sha256::digest(device_id.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_media_name(name: &str) -> bool {
    PHONE_MEDIA_DIRS
        .iter()
        .any(|dir| dir.eq_ignore_ascii_case(name))
}

fn is_media_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_media_name)
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
}

/// A `DCIM` folder directly in `path`.
fn has_dcim(path: &Path) -> bool {
    sorted_children(path).iter().any(|child| {
        child.is_dir()
            && child
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("dcim"))
    })
}

/// A `DCIM` folder in one of `path`'s subfolders (a storage volume).
fn has_dcim_in_a_volume(path: &Path) -> bool {
    sorted_children(path)
        .iter()
        .any(|child| child.is_dir() && !is_hidden(child) && has_dcim(child))
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| entries.filter_map(Result::ok).map(|e| e.path()).collect())
        .unwrap_or_default();
    children.sort();
    children
}

/// GVFS names look like `mtp:host=Google_Pixel_7_1234`; use the host part.
fn gvfs_display_name(mount_name: &str) -> String {
    let host = mount_name
        .split_once("host=")
        .map_or(mount_name, |(_, host)| host);
    let cleaned = host.replace(['_', '%'], " ");
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        mount_name.to_owned()
    } else {
        cleaned.to_owned()
    }
}

fn display_name_from_path(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Windows MTP, through `winmtp`. Not compiled, and not testable, elsewhere.
#[cfg(windows)]
mod mtp {
    use super::{DetectedPhone, ImportReport, PhoneSourceKind, SourceFile, import_files};
    use anyhow::{Result, anyhow, bail};
    use std::io::Read;
    use std::path::Path;
    use winmtp::object::{Object, ObjectType};

    /// Deeper than any phone's folder tree; guards against cycles.
    const MAX_DEPTH: usize = 32;

    pub(super) fn detect() -> Result<Vec<DetectedPhone>> {
        let provider =
            winmtp::Provider::new().map_err(|e| anyhow!("failed to initialize MTP: {e:?}"))?;
        let devices = provider
            .enumerate_devices()
            .map_err(|e| anyhow!("failed to enumerate MTP devices: {e:?}"))?;
        Ok(devices
            .into_iter()
            .map(|device| {
                let name = device.friendly_name().trim().to_owned();
                DetectedPhone {
                    id: device.device_id(),
                    display_name: if name.is_empty() {
                        "Unnamed MTP device".to_owned()
                    } else {
                        name
                    },
                    source_kind: PhoneSourceKind::Mtp,
                    root: None,
                }
            })
            .collect())
    }

    pub(super) fn import(phone: &DetectedPhone, destination: &Path) -> Result<ImportReport> {
        let provider =
            winmtp::Provider::new().map_err(|e| anyhow!("failed to initialize MTP: {e:?}"))?;
        let devices = provider
            .enumerate_devices()
            .map_err(|e| anyhow!("failed to enumerate MTP devices: {e:?}"))?;
        let Some(basic) = devices.iter().find(|d| d.device_id() == phone.id) else {
            bail!("{} is no longer connected", phone.display_name);
        };
        let app = winmtp::make_current_app_identifiers!();
        // Read only: nothing below writes to the device.
        let device = basic
            .open(&app, true)
            .map_err(|e| anyhow!("failed to open {}: {e:?}", phone.display_name))?;
        let content = device
            .content()
            .map_err(|e| anyhow!("failed to read {}: {e:?}", phone.display_name))?;
        let root = content
            .root()
            .map_err(|e| anyhow!("failed to read {}: {e:?}", phone.display_name))?;
        let mut found = Vec::new();
        collect(&root, &mut Vec::new(), false, &mut found)?;
        let mut objects = std::collections::BTreeMap::new();
        let files = found
            .into_iter()
            .map(|(file, object)| {
                objects.insert(file.device_path.clone(), object);
                file
            })
            .collect();
        import_files(phone, destination, files, |file| {
            let object = objects
                .get(&file.device_path)
                .ok_or_else(|| anyhow!("lost track of {}", file.device_path))?;
            let stream = object
                .open_read_stream()
                .map_err(|e| anyhow!("failed to read {}: {e:?}", file.device_path))?;
            Ok(Box::new(stream) as Box<dyn Read>)
        })
    }

    /// Walk `object`: storages and folders down to media folders (a folder
    /// named in `PHONE_MEDIA_DIRS` at any depth starts one), and every
    /// non-hidden file under a media folder. `path` is the folder names from
    /// the device root, storage name included, so two storages cannot
    /// collide.
    fn collect(
        object: &Object,
        path: &mut Vec<String>,
        in_media: bool,
        out: &mut Vec<(SourceFile, Object)>,
    ) -> Result<()> {
        use winmtp::PortableDevices::WPD_OBJECT_SIZE;
        if path.len() > MAX_DEPTH {
            return Ok(());
        }
        let children = object
            .children()
            .map_err(|e| anyhow!("failed to list an MTP folder: {e:?}"))?;
        let mut children: Vec<Object> = children.collect();
        children.sort_by_key(|child| child.name().to_string_lossy());
        for child in children {
            let name = child.name().to_string_lossy();
            if name.is_empty() || name.starts_with('.') {
                continue;
            }
            let folder = matches!(
                child.object_type(),
                ObjectType::Folder | ObjectType::FunctionalObject
            );
            if folder {
                let media = in_media || super::is_media_name(&name);
                path.push(name);
                collect(&child, path, media, out)?;
                path.pop();
            } else if in_media {
                let size = child
                    .properties(&[WPD_OBJECT_SIZE])
                    .and_then(|values| values.get_u64(&WPD_OBJECT_SIZE))
                    .unwrap_or(0);
                let mut components = path.clone();
                components.push(name);
                // MTP reports no usable modification time here; size alone
                // tells a changed file from an unchanged one.
                out.push((super::source_file(&components, size, 0), child));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("raw-autotune-phone-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// A fake phone: DCIM/Camera with three photos, a video under Movies,
    /// a thumbnail cache, and a Documents folder that is not imported.
    fn fake_phone(root: &Path) -> DetectedPhone {
        put(&root.join("DCIM/Camera/IMG_0001.jpg"), b"one");
        put(&root.join("DCIM/Camera/IMG_0002.dng"), b"two-two");
        put(&root.join("DCIM/Camera/IMG_0003.jpg"), b"three");
        put(&root.join("Movies/clip.mp4"), b"video");
        put(&root.join("DCIM/.thumbnails/1.jpg"), b"thumb");
        put(&root.join("Documents/cv.pdf"), b"pdf");
        DetectedPhone::mounted(root)
    }

    fn tree(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = walkdir::WalkDir::new(dir)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_file())
            .map(|e| rel_string(e.path().strip_prefix(dir).unwrap()))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn phone_import_second_run_copies_only_the_new_file() {
        let base = scratch("incremental");
        let root = base.join("phone");
        let dest = base.join("import");
        let phone = fake_phone(&root);
        let device_before = tree(&root);

        let first = import_phone(&phone, &dest).unwrap();
        assert_eq!(first.total_files, 4);
        assert_eq!(first.copied, 4);
        assert_eq!(first.already_imported, 0);
        assert_eq!(
            tree(&dest),
            [
                MANIFEST_FILE_NAME,
                "DCIM/Camera/IMG_0001.jpg",
                "DCIM/Camera/IMG_0002.dng",
                "DCIM/Camera/IMG_0003.jpg",
                "Movies/clip.mp4",
            ]
        );
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/IMG_0002.dng")).unwrap(),
            b"two-two"
        );

        put(&root.join("DCIM/Camera/IMG_0004.jpg"), b"four");
        let second = import_phone(&phone, &dest).unwrap();
        assert_eq!(second.total_files, 5);
        assert_eq!(second.copied, 1);
        assert_eq!(second.already_imported, 4);
        assert!(dest.join("DCIM/Camera/IMG_0004.jpg").is_file());

        let third = import_phone(&phone, &dest).unwrap();
        assert_eq!((third.copied, third.already_imported), (0, 5));

        // The device was only read.
        let mut expected = device_before;
        expected.push("DCIM/Camera/IMG_0004.jpg".to_owned());
        expected.sort();
        assert_eq!(tree(&root), expected);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_never_overwrites_a_local_file() {
        let base = scratch("no-overwrite");
        let root = base.join("phone");
        let dest = base.join("import");
        let phone = fake_phone(&root);
        // A different file of the user's at the target path, and one of the
        // same size (adopted, not duplicated).
        put(&dest.join("DCIM/Camera/IMG_0001.jpg"), b"mine, keep me");
        put(&dest.join("DCIM/Camera/IMG_0003.jpg"), b"THREE");

        let report = import_phone(&phone, &dest).unwrap();
        assert_eq!(report.copied, 3);
        assert_eq!(report.already_present, 1);
        assert_eq!(
            report.renamed,
            [(
                "DCIM/Camera/IMG_0001.jpg".to_owned(),
                "DCIM/Camera/IMG_0001 (2).jpg".to_owned()
            )]
        );
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/IMG_0001.jpg")).unwrap(),
            b"mine, keep me"
        );
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/IMG_0001 (2).jpg")).unwrap(),
            b"one"
        );
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/IMG_0003.jpg")).unwrap(),
            b"THREE"
        );
        let again = import_phone(&phone, &dest).unwrap();
        assert_eq!(again.copied, 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_changed_and_renamed_files_keep_earlier_copies() {
        let base = scratch("changed");
        let root = base.join("phone");
        let dest = base.join("import");
        let phone = fake_phone(&root);
        import_phone(&phone, &dest).unwrap();

        // Edited on the phone: different size.
        put(&root.join("DCIM/Camera/IMG_0001.jpg"), b"one, edited");
        // Renamed on the phone.
        fs::rename(
            root.join("DCIM/Camera/IMG_0003.jpg"),
            root.join("DCIM/Camera/Holiday.jpg"),
        )
        .unwrap();
        let report = import_phone(&phone, &dest).unwrap();
        assert_eq!(report.copied, 2);
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/IMG_0001.jpg")).unwrap(),
            b"one"
        );
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/IMG_0001 (2).jpg")).unwrap(),
            b"one, edited"
        );
        assert_eq!(
            fs::read(dest.join("DCIM/Camera/Holiday.jpg")).unwrap(),
            b"three"
        );
        assert!(
            dest.join("DCIM/Camera/IMG_0003.jpg").is_file(),
            "old copy kept"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_respects_a_locally_deleted_copy() {
        let base = scratch("deleted");
        let root = base.join("phone");
        let dest = base.join("import");
        let phone = fake_phone(&root);
        import_phone(&phone, &dest).unwrap();
        fs::remove_file(dest.join("DCIM/Camera/IMG_0002.dng")).unwrap();
        let report = import_phone(&phone, &dest).unwrap();
        assert_eq!(report.copied, 0);
        assert!(!dest.join("DCIM/Camera/IMG_0002.dng").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_manifest_is_deterministic_and_device_bound() {
        let base = scratch("manifest");
        let root = base.join("phone");
        let phone = fake_phone(&root);
        let one = base.join("one");
        let two = base.join("two");
        import_phone(&phone, &one).unwrap();
        import_phone(&phone, &two).unwrap();
        let a = fs::read(one.join(MANIFEST_FILE_NAME)).unwrap();
        let b = fs::read(two.join(MANIFEST_FILE_NAME)).unwrap();
        assert_eq!(a, b);

        let other = DetectedPhone {
            id: "fs:/elsewhere".to_owned(),
            ..phone.clone()
        };
        let error = import_from_directory(&root, &other, &one).unwrap_err();
        assert!(error.to_string().contains("another device"), "{error}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_finds_media_under_a_storage_volume() {
        // A GVFS MTP mount: storage volume, then DCIM.
        let base = scratch("gvfs");
        let gvfs = base.join("gvfs");
        let phone_root = gvfs.join("mtp:host=Google_Pixel_7_ABC");
        put(
            &phone_root.join("Internal shared storage/DCIM/Camera/PXL_1.jpg"),
            b"p",
        );
        put(
            &phone_root.join("Internal shared storage/Download/x.zip"),
            b"z",
        );
        // A backup drive with Pictures but no DCIM is not a phone.
        let media = base.join("media");
        put(&media.join("Backup/Pictures/a.jpg"), b"a");
        put(&media.join("SDCARD/DCIM/100MSDCF/DSC1.ARW"), b"r");

        let phones = detect_phones_under(&[gvfs.clone(), media.clone()]);
        let names: Vec<&str> = phones.iter().map(|p| p.display_name.as_str()).collect();
        assert_eq!(names.len(), 2, "{phones:?}");
        assert!(names.contains(&"Google Pixel 7 ABC"));
        assert!(names.contains(&"SDCARD"));

        let pixel = phones
            .iter()
            .find(|p| p.display_name.starts_with("Google"))
            .unwrap();
        let dest = base.join("import");
        let report = import_phone(pixel, &dest).unwrap();
        assert_eq!(report.copied, 1);
        assert!(
            dest.join("Internal shared storage/DCIM/Camera/PXL_1.jpg")
                .is_file()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_import_folder_names_are_readable_and_distinct() {
        let a = DetectedPhone {
            id: "usb#1".to_owned(),
            display_name: "Galaxy S24+".to_owned(),
            source_kind: PhoneSourceKind::Mtp,
            root: None,
        };
        let b = DetectedPhone {
            id: "usb#2".to_owned(),
            ..a.clone()
        };
        let base = Path::new("/p");
        let fa = a.import_folder_in(base);
        assert!(fa.to_string_lossy().starts_with("/p/Galaxy S24+ ("));
        assert_ne!(fa, b.import_folder_in(base));
        assert_eq!(device_key("x").len(), 16);
        assert_eq!(sanitize_component("a:b?c. "), "a_b_c");
    }
}
