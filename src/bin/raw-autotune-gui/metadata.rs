//! Photo metadata carried from a source file into its encoded output.
//!
//! Three blocks travel: EXIF (capture date and time, camera, lens, exposure,
//! GPS), XMP (ratings, keywords, captions), and the ICC colour profile.
//! Where they come from depends on the container:
//!
//! | Source | EXIF | XMP | ICC |
//! |---|---|---|---|
//! | JPEG / PNG / WebP | `image` decoder | `image` decoder | `image` decoder |
//! | TIFF | rebuilt here from the file's IFDs | `image` decoder | `image` decoder |
//! | HEIC / HEIF | `Exif` item ([`heif_metadata`]) | `mime` XMP item | `colr` property |
//! | BPG | extension block 1 | extension block 3 | extension block 2 |
//! | RAW | raw-autotune builds it (oriented, sized) | — | raw-autotune (sRGB) |
//!
//! JPEG XL and AVIF sources are copied unchanged, so their metadata is never
//! read or rewritten here.
//!
//! Every decode path hands upright pixels to the encoder, so the EXIF
//! orientation is rewritten to 1 ([`normalize_exif`]) — otherwise a viewer
//! would rotate an already-rotated photo a second time.
//!
//! Everything here is best effort: a malformed block is dropped, never an
//! error, because a photo must still encode when its metadata is damaged.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

/// The metadata blocks of one photo, as raw payloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    /// A bare TIFF-structured EXIF block (`II*\0` / `MM\0*`), without the
    /// JPEG `Exif\0\0` marker.
    pub exif: Option<Vec<u8>>,
    /// An XMP packet (`<x:xmpmeta …>` or `<?xpacket …>`).
    pub xmp: Option<Vec<u8>>,
    /// An ICC profile.
    pub icc: Option<Vec<u8>>,
}

impl Metadata {
    /// Clean every block for pixels that are already upright and
    /// `width`×`height`: orientation reset to 1, dimensions corrected, and
    /// blocks that cannot be trusted dropped. `rotated` says whether the
    /// decoder turned the pixels, which makes the EXIF thumbnail stale.
    pub fn normalize(&mut self, width: u32, height: u32, rotated: bool) {
        if let Some(exif) = self.exif.take() {
            self.exif = clean_exif(&exif).map(|mut exif| {
                normalize_exif(&mut exif, width, height, rotated);
                exif
            });
        }
        if let Some(xmp) = &mut self.xmp {
            strip_xmp_header(xmp);
            normalize_xmp_orientation(xmp);
            if xmp.is_empty() {
                self.xmp = None;
            }
        }
        // Pixels always reach the encoder as RGB, so only an RGB profile
        // describes them: a grey or CMYK profile would mis-tag the output.
        if self.icc.as_deref().is_some_and(|icc| !is_rgb_profile(icc)) {
            self.icc = None;
        }
    }
}

// --- TIFF structure -----------------------------------------------------------

const TAG_ORIENTATION: u16 = 0x0112;
const TAG_EXIF_IFD: u16 = 0x8769;
const TAG_GPS_IFD: u16 = 0x8825;
const TAG_INTEROP_IFD: u16 = 0xA005;
const TAG_PIXEL_X: u16 = 0xA002;
const TAG_PIXEL_Y: u16 = 0xA003;

/// IFD0 tags worth carrying out of a TIFF file: descriptive fields only,
/// never the image-structure tags (strips, tiles, compression, …), which
/// would describe pixel data the EXIF block does not contain.
const IFD0_KEEP: &[u16] = &[
    0x010E, // ImageDescription
    0x010F, // Make
    0x0110, // Model
    0x011A, // XResolution
    0x011B, // YResolution
    0x0128, // ResolutionUnit
    0x0131, // Software
    0x0132, // DateTime
    0x013B, // Artist
    0x4746, // Rating
    0x4749, // RatingPercent
    0x8298, // Copyright
    0x9C9B, // XPTitle
    0x9C9C, // XPComment
    0x9C9D, // XPAuthor
    0x9C9E, // XPKeywords
    0x9C9F, // XPSubject
];

/// A single out-of-line value larger than this is not metadata worth
/// carrying (it is an embedded image or a corrupt count).
const MAX_VALUE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Copy)]
struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    /// Offset of the entry's 4-byte value/offset field.
    field: usize,
}

fn type_size(kind: u16) -> Option<usize> {
    Some(match kind {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => return None,
    })
}

impl Entry {
    fn byte_len(&self) -> Option<usize> {
        type_size(self.kind)?.checked_mul(self.count as usize)
    }
}

/// A read-only view of TIFF-structured bytes in either byte order. The
/// magic number is not checked, so RAW variants (`IIRO`, `IIU\0`) parse too.
#[derive(Clone, Copy)]
struct Tiff<'a> {
    data: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        let le = match data.get(..2)? {
            b"II" => true,
            b"MM" => false,
            _ => return None,
        };
        Some(Self { data, le })
    }

    fn u16(&self, at: usize) -> Option<u16> {
        let bytes: [u8; 2] = self.data.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if self.le {
            u16::from_le_bytes(bytes)
        } else {
            u16::from_be_bytes(bytes)
        })
    }

    fn u32(&self, at: usize) -> Option<u32> {
        let bytes: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.le {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        })
    }

    fn first_ifd(&self) -> Option<usize> {
        Some(self.u32(4)? as usize)
    }

    fn entries(&self, ifd: usize) -> Option<Vec<Entry>> {
        let count = self.u16(ifd)? as usize;
        // Real IFDs hold tens of entries; thousands means garbage.
        if count > 1024 {
            return None;
        }
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let at = ifd + 2 + i * 12;
            entries.push(Entry {
                tag: self.u16(at)?,
                kind: self.u16(at + 2)?,
                count: self.u32(at + 4)?,
                field: at + 8,
            });
        }
        Some(entries)
    }

    /// Offset of the "next IFD" pointer that follows `ifd`'s entries.
    fn next_ifd_field(&self, ifd: usize) -> Option<usize> {
        let count = self.u16(ifd)? as usize;
        let field = ifd + 2 + count * 12;
        (field + 4 <= self.data.len()).then_some(field)
    }

    /// Where an entry's value bytes live, bounds-checked.
    fn value_range(&self, entry: &Entry) -> Option<Range<usize>> {
        let len = entry.byte_len()?;
        let start = if len <= 4 {
            entry.field
        } else {
            self.u32(entry.field)? as usize
        };
        let end = start.checked_add(len)?;
        (end <= self.data.len()).then_some(start..end)
    }

    /// The first value of a SHORT or LONG entry.
    fn uint(&self, entry: &Entry) -> Option<u32> {
        match entry.kind {
            3 => self.u16(entry.field).map(u32::from),
            4 | 13 => self.u32(entry.field),
            _ => None,
        }
    }

    fn find(&self, ifd: usize, tag: u16) -> Option<Entry> {
        self.entries(ifd)?.into_iter().find(|e| e.tag == tag)
    }
}

/// Whether `bytes` starts with a TIFF header: what jpxl's `with_exif` and
/// an `Exif` box both require.
pub fn is_tiff_blob(bytes: &[u8]) -> bool {
    matches!(
        bytes.first_chunk(),
        Some([0x49, 0x49, 0x2A, 0x00] | [0x4D, 0x4D, 0x00, 0x2A])
    )
}

/// A bare TIFF EXIF block from a payload that may still carry the JPEG
/// `Exif\0\0` marker (BPG and some HEIF writers keep it).
pub fn clean_exif(payload: &[u8]) -> Option<Vec<u8>> {
    let body = payload.strip_prefix(b"Exif\0\0").unwrap_or(payload);
    (is_tiff_blob(body) && body.len() > 8).then(|| body.to_vec())
}

/// The EXIF orientation (1..=8) in an EXIF block or TIFF-structured file;
/// 1 when there is none.
pub fn exif_orientation(tiff_bytes: &[u8]) -> u8 {
    tiff_orientation(tiff_bytes).unwrap_or(1)
}

fn tiff_orientation(tiff_bytes: &[u8]) -> Option<u8> {
    let tiff = Tiff::new(tiff_bytes)?;
    let entry = tiff.find(tiff.first_ifd()?, TAG_ORIENTATION)?;
    let value = tiff.uint(&entry)?;
    (1..=8).contains(&value).then_some(value as u8)
}

/// Overwrite a SHORT or LONG entry's value; other types are left alone.
fn write_uint(bytes: &mut [u8], le: bool, field: usize, kind: u16, value: u32) {
    match kind {
        3 => put_u16(bytes, field, le, value.min(u32::from(u16::MAX)) as u16),
        4 => put_u32(bytes, field, le, value),
        _ => {}
    }
}

/// Patch an EXIF block in place for upright `width`×`height` pixels:
/// Orientation becomes 1 and PixelX/YDimension match the output. With
/// `drop_thumbnail` the IFD1 thumbnail link is cut, because a thumbnail
/// stored for the old orientation would show sideways.
///
/// Everything else — MakerNote included — stays byte-for-byte, which is why
/// this patches rather than rebuilds: maker notes hold offsets that a
/// rebuild would break.
pub fn normalize_exif(exif: &mut [u8], width: u32, height: u32, drop_thumbnail: bool) {
    let Some(tiff) = Tiff::new(exif) else {
        return;
    };
    let le = tiff.le;
    let mut patches: Vec<(usize, u16, u32)> = Vec::new();
    let mut next_field = None;
    if let Some(ifd0) = tiff.first_ifd()
        && let Some(entries) = tiff.entries(ifd0)
    {
        next_field = tiff.next_ifd_field(ifd0);
        for entry in &entries {
            match entry.tag {
                TAG_ORIENTATION if entry.kind == 3 => patches.push((entry.field, 3, 1)),
                TAG_EXIF_IFD => {
                    let Some(sub) = tiff.uint(entry).and_then(|o| tiff.entries(o as usize)) else {
                        continue;
                    };
                    for field in sub {
                        match field.tag {
                            TAG_PIXEL_X => patches.push((field.field, field.kind, width)),
                            TAG_PIXEL_Y => patches.push((field.field, field.kind, height)),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for (field, kind, value) in patches {
        write_uint(exif, le, field, kind, value);
    }
    if drop_thumbnail && let Some(field) = next_field {
        write_uint(exif, le, field, 4, 0);
    }
}

/// One rebuilt IFD field: raw value bytes in the source byte order, or a
/// nested IFD whose offset is assigned at write time.
enum Value {
    Bytes {
        kind: u16,
        count: u32,
        data: Vec<u8>,
    },
    Ifd(Vec<Field>),
}

struct Field {
    tag: u16,
    value: Value,
}

fn read_ifd(tiff: &Tiff<'_>, offset: usize, depth: u8, keep: Option<&[u16]>) -> Option<Vec<Field>> {
    let mut fields = Vec::new();
    for entry in tiff.entries(offset)? {
        let pointer = matches!(entry.tag, TAG_EXIF_IFD | TAG_GPS_IFD | TAG_INTEROP_IFD);
        if pointer {
            if depth < 2
                && let Some(sub_offset) = tiff.uint(&entry)
                && let Some(sub) = read_ifd(tiff, sub_offset as usize, depth + 1, None)
                && !sub.is_empty()
            {
                fields.push(Field {
                    tag: entry.tag,
                    value: Value::Ifd(sub),
                });
            }
            continue;
        }
        if keep.is_some_and(|keep| !keep.contains(&entry.tag)) {
            continue;
        }
        let Some(range) = tiff.value_range(&entry) else {
            continue;
        };
        if range.len() > MAX_VALUE_BYTES {
            continue;
        }
        fields.push(Field {
            tag: entry.tag,
            value: Value::Bytes {
                kind: entry.kind,
                count: entry.count,
                data: tiff.data[range].to_vec(),
            },
        });
    }
    // TIFF requires ascending tags within an IFD.
    fields.sort_by_key(|f| f.tag);
    fields.dedup_by_key(|f| f.tag);
    Some(fields)
}

/// Write `raw` (already in the block's byte order) at `at`, if it fits.
fn put_bytes<const N: usize>(out: &mut [u8], at: usize, raw: [u8; N]) {
    if let Some(slot) = out.get_mut(at..at + N) {
        slot.copy_from_slice(&raw);
    }
}

fn put_u16(out: &mut [u8], at: usize, le: bool, value: u16) {
    put_bytes(
        out,
        at,
        if le {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        },
    );
}

fn put_u32(out: &mut [u8], at: usize, le: bool, value: u32) {
    put_bytes(
        out,
        at,
        if le {
            value.to_le_bytes()
        } else {
            value.to_be_bytes()
        },
    );
}

/// Append `fields` as an IFD (values after it, sub-IFDs after those) and
/// return its offset. Values are word-aligned, as TIFF requires.
fn write_ifd(out: &mut Vec<u8>, le: bool, fields: &[Field]) -> Option<u32> {
    if out.len() % 2 == 1 {
        out.push(0);
    }
    let start = out.len();
    out.resize(start + 2 + fields.len() * 12 + 4, 0);
    put_u16(out, start, le, u16::try_from(fields.len()).ok()?);
    for (i, field) in fields.iter().enumerate() {
        let at = start + 2 + i * 12;
        put_u16(out, at, le, field.tag);
        match &field.value {
            Value::Bytes { kind, count, data } => {
                put_u16(out, at + 2, le, *kind);
                put_u32(out, at + 4, le, *count);
                if data.len() <= 4 {
                    out[at + 8..at + 8 + data.len()].copy_from_slice(data);
                } else {
                    if out.len() % 2 == 1 {
                        out.push(0);
                    }
                    let offset = u32::try_from(out.len()).ok()?;
                    out.extend_from_slice(data);
                    put_u32(out, at + 8, le, offset);
                }
            }
            Value::Ifd(sub) => {
                put_u16(out, at + 2, le, 4);
                put_u32(out, at + 4, le, 1);
                let offset = write_ifd(out, le, sub)?;
                put_u32(out, at + 8, le, offset);
            }
        }
    }
    u32::try_from(start).ok()
}

/// Rebuild a standalone EXIF block from a TIFF file: IFD0's descriptive
/// tags plus the whole Exif, GPS and Interop IFDs, in the file's own byte
/// order so every value copies verbatim. `None` when there is nothing
/// worth keeping.
pub fn exif_from_tiff(file: &[u8]) -> Option<Vec<u8>> {
    let tiff = Tiff::new(file)?;
    let fields = read_ifd(&tiff, tiff.first_ifd()?, 0, Some(IFD0_KEEP))?;
    if fields.is_empty() {
        return None;
    }
    let mut out = if tiff.le {
        vec![0x49, 0x49, 0x2A, 0x00, 0, 0, 0, 0]
    } else {
        vec![0x4D, 0x4D, 0x00, 0x2A, 0, 0, 0, 0]
    };
    let ifd0 = write_ifd(&mut out, tiff.le, &fields)?;
    put_u32(&mut out, 4, tiff.le, ifd0);
    Some(out)
}

// --- XMP ----------------------------------------------------------------------

const XMP_NAMESPACE: &[u8] = b"http://ns.adobe.com/xap/1.0/\0";

fn strip_xmp_header(xmp: &mut Vec<u8>) {
    if xmp.starts_with(XMP_NAMESPACE) {
        xmp.drain(..XMP_NAMESPACE.len());
    }
    while xmp.last() == Some(&0) {
        xmp.pop();
    }
}

/// Rewrite `tiff:Orientation` to 1 in both XMP spellings (attribute and
/// element), in place, so the XMP agrees with the upright pixels.
pub fn normalize_xmp_orientation(xmp: &mut [u8]) {
    const KEY: &[u8] = b"tiff:Orientation";
    let mut from = 0;
    while let Some(found) = memchr::memmem::find(&xmp[from..], KEY) {
        let mut at = from + found + KEY.len();
        from = at;
        // `="6"` or `>6<`, possibly with whitespace around `=`.
        while xmp.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
            at += 1;
        }
        match xmp.get(at) {
            Some(b'=') => {
                at += 1;
                while xmp.get(at).is_some_and(|b| b.is_ascii_whitespace()) {
                    at += 1;
                }
                if matches!(xmp.get(at), Some(b'"' | b'\'')) {
                    at += 1;
                } else {
                    continue;
                }
            }
            Some(b'>') => at += 1,
            _ => continue,
        }
        if xmp.get(at).is_some_and(|b| (b'1'..=b'8').contains(b))
            && !xmp.get(at + 1).is_some_and(u8::is_ascii_digit)
        {
            xmp[at] = b'1';
        }
    }
}

/// Insert an XMP `APP1` segment after a JPEG's leading `APPn` segments.
/// Returns false (leaving the file alone) when the packet is too large
/// for one segment or the file is not a JPEG.
pub fn insert_jpeg_xmp(jpeg: &mut Vec<u8>, xmp: &[u8]) -> bool {
    let length = 2 + XMP_NAMESPACE.len() + xmp.len();
    if length > usize::from(u16::MAX) || !jpeg.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let mut at = 2;
    while at + 4 <= jpeg.len() && jpeg[at] == 0xFF && (0xE0..=0xEF).contains(&jpeg[at + 1]) {
        at += 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
    }
    if at > jpeg.len() {
        return false;
    }
    let mut segment = Vec::with_capacity(length + 2);
    segment.extend_from_slice(&[0xFF, 0xE1]);
    segment.extend_from_slice(&(length as u16).to_be_bytes());
    segment.extend_from_slice(XMP_NAMESPACE);
    segment.extend_from_slice(xmp);
    jpeg.splice(at..at, segment);
    true
}

/// Append an XMP `xml ` box (18181-2 9.5) to a JPEG-XL container. Boxes
/// after an explicit-length `jxlc` are conforming, and jpxl writes `jxlc`
/// with an explicit length.
pub fn append_jxl_xmp(container: &mut Vec<u8>, xmp: &[u8]) -> bool {
    const SIGNATURE: &[u8] = &[
        0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A,
    ];
    let Ok(size) = u32::try_from(8 + xmp.len()) else {
        return false;
    };
    if !container.starts_with(SIGNATURE) {
        return false;
    }
    container.extend_from_slice(&size.to_be_bytes());
    container.extend_from_slice(b"xml ");
    container.extend_from_slice(xmp);
    true
}

// --- ICC ----------------------------------------------------------------------

/// Whether an ICC profile describes RGB data (header colour-space `RGB `).
pub fn is_rgb_profile(icc: &[u8]) -> bool {
    icc.get(16..20) == Some(b"RGB ")
}

/// Convert interleaved RGB8 `pixels` from `icc` to sRGB, in place. Returns
/// false and leaves the pixels alone when the profile is already sRGB (or
/// close enough), is not RGB, or cannot be parsed.
pub fn convert_to_srgb(pixels: &mut [u8], icc: &[u8]) -> bool {
    let Some(transform) = srgb_transform(icc) else {
        return false;
    };
    // Row-sized chunks keep the scratch buffer small on 50 MP photos.
    const CHUNK: usize = 3 * 64 * 1024;
    let mut scratch = vec![0u8; CHUNK.min(pixels.len())];
    for chunk in pixels.chunks_mut(CHUNK) {
        let out = &mut scratch[..chunk.len()];
        if transform.transform(chunk, out).is_err() {
            return false;
        }
        chunk.copy_from_slice(out);
    }
    true
}

/// The profile → sRGB transform for `icc`, or `None` when there is nothing
/// to convert (already sRGB, not RGB, unparseable). A folder of photos
/// shares a handful of profiles, so parsed transforms (and the "nothing to
/// do" answers) are cached by profile bytes; parsing and building one costs
/// as much as a thumbnail's conversion itself.
fn srgb_transform(icc: &[u8]) -> Option<Arc<moxcms::Transform8BitExecutor>> {
    use moxcms::{ColorProfile, Layout, TransformOptions};
    type Cache = HashMap<Vec<u8>, Option<Arc<moxcms::Transform8BitExecutor>>>;
    static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
    if !is_rgb_profile(icc) {
        return None;
    }
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(cached) = cache.get(icc) {
        return cached.clone();
    }
    let built = ColorProfile::new_from_slice(icc).ok().and_then(|source| {
        let srgb = ColorProfile::new_srgb();
        if same_primaries(&source, &srgb) {
            return None;
        }
        source
            .create_transform_8bit(Layout::Rgb, &srgb, Layout::Rgb, TransformOptions::default())
            .ok()
    });
    // A bound, not an LRU: real libraries hold a few distinct profiles.
    if cache.len() >= 32 {
        cache.clear();
    }
    cache.insert(icc.to_vec(), built.clone());
    built
}

/// sRGB-primaried profiles (sRGB IEC61966-2.1 and its many re-issues) are
/// left alone: converting them would only cost time and rounding.
fn same_primaries(a: &moxcms::ColorProfile, b: &moxcms::ColorProfile) -> bool {
    let close = |p: &moxcms::Xyzd, q: &moxcms::Xyzd| {
        (p.x - q.x).abs() < 0.003 && (p.y - q.y).abs() < 0.003 && (p.z - q.z).abs() < 0.003
    };
    close(&a.red_colorant, &b.red_colorant)
        && close(&a.green_colorant, &b.green_colorant)
        && close(&a.blue_colorant, &b.blue_colorant)
}

// --- ISOBMFF (HEIF) -------------------------------------------------------------

/// Iterate the boxes in `data`: `(type, payload)`.
fn boxes(data: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut at = 0usize;
    std::iter::from_fn(move || {
        let header = data.get(at..at + 8)?;
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let kind = [header[4], header[5], header[6], header[7]];
        let (header_len, size) = match size32 {
            0 => (8, data.len() - at),
            1 => {
                let large = data.get(at + 8..at + 16)?;
                let size = u64::from_be_bytes(large.try_into().ok()?);
                (16, usize::try_from(size).ok()?)
            }
            n => (8, n),
        };
        if size < header_len {
            return None;
        }
        let end = at.checked_add(size)?.min(data.len());
        let payload = data.get(at + header_len..end)?;
        at = end;
        Some((kind, payload))
    })
}

fn be_uint(data: &[u8], at: usize, size: usize) -> Option<u64> {
    let bytes = data.get(at..at.checked_add(size)?)?;
    Some(bytes.iter().fold(0u64, |v, &b| (v << 8) | u64::from(b)))
}

struct ItemLocation {
    construction_method: u8,
    base_offset: u64,
    extents: Vec<(u64, u64)>,
}

fn parse_iloc(payload: &[u8]) -> Option<Vec<(u32, ItemLocation)>> {
    let version = *payload.first()?;
    let sizes = *payload.get(4)?;
    let more = *payload.get(5)?;
    let offset_size = usize::from(sizes >> 4);
    let length_size = usize::from(sizes & 0x0F);
    let base_offset_size = usize::from(more >> 4);
    let index_size = if version == 1 || version == 2 {
        usize::from(more & 0x0F)
    } else {
        0
    };
    let mut at = 6;
    let item_count = if version < 2 {
        let n = be_uint(payload, at, 2)?;
        at += 2;
        n
    } else {
        let n = be_uint(payload, at, 4)?;
        at += 4;
        n
    };
    let mut items = Vec::new();
    for _ in 0..item_count.min(4096) {
        let id = if version < 2 {
            let id = be_uint(payload, at, 2)?;
            at += 2;
            id
        } else {
            let id = be_uint(payload, at, 4)?;
            at += 4;
            id
        };
        let mut construction_method = 0;
        if version == 1 || version == 2 {
            construction_method = (be_uint(payload, at, 2)? & 0x0F) as u8;
            at += 2;
        }
        at += 2; // data_reference_index
        let base_offset = be_uint(payload, at, base_offset_size)?;
        at += base_offset_size;
        let extent_count = be_uint(payload, at, 2)?;
        at += 2;
        let mut extents = Vec::new();
        for _ in 0..extent_count {
            at += index_size;
            let offset = be_uint(payload, at, offset_size)?;
            at += offset_size;
            let length = be_uint(payload, at, length_size)?;
            at += length_size;
            extents.push((offset, length));
        }
        items.push((
            u32::try_from(id).ok()?,
            ItemLocation {
                construction_method,
                base_offset,
                extents,
            },
        ));
    }
    Some(items)
}

struct ItemInfo {
    id: u32,
    kind: [u8; 4],
    content_type: String,
}

fn parse_iinf(payload: &[u8]) -> Vec<ItemInfo> {
    let Some(&version) = payload.first() else {
        return Vec::new();
    };
    let start = if version == 0 { 6 } else { 8 };
    let Some(children) = payload.get(start..) else {
        return Vec::new();
    };
    boxes(children)
        .filter(|(kind, _)| kind == b"infe")
        .filter_map(|(_, infe)| {
            let version = *infe.first()?;
            if version < 2 {
                return None;
            }
            let (id, mut at) = if version == 2 {
                (be_uint(infe, 4, 2)? as u32, 6)
            } else {
                (be_uint(infe, 4, 4)? as u32, 8)
            };
            at += 2; // item_protection_index
            let kind: [u8; 4] = infe.get(at..at + 4)?.try_into().ok()?;
            at += 4;
            // item_name, then (for `mime` items) content_type.
            let name_end = at + infe.get(at..)?.iter().position(|&b| b == 0)?;
            at = name_end + 1;
            let content_type = if &kind == b"mime" {
                let rest = infe.get(at..).unwrap_or(&[]);
                let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                String::from_utf8_lossy(&rest[..end]).into_owned()
            } else {
                String::new()
            };
            Some(ItemInfo {
                id,
                kind,
                content_type,
            })
        })
        .collect()
}

/// `(item id, 1-based property indices)` from an `ipma` box.
fn parse_ipma(payload: &[u8]) -> Vec<(u32, Vec<u16>)> {
    let mut out = Vec::new();
    let Some(&version) = payload.first() else {
        return out;
    };
    let wide = payload.get(3).is_some_and(|flags| flags & 1 == 1);
    let Some(count) = be_uint(payload, 4, 4) else {
        return out;
    };
    let mut at = 8;
    for _ in 0..count.min(4096) {
        let id_size = if version < 1 { 2 } else { 4 };
        let Some(id) = be_uint(payload, at, id_size) else {
            break;
        };
        at += id_size;
        let Some(&n) = payload.get(at) else { break };
        at += 1;
        let mut props = Vec::new();
        for _ in 0..n {
            let index = if wide {
                let Some(v) = be_uint(payload, at, 2) else {
                    break;
                };
                at += 2;
                (v & 0x7FFF) as u16
            } else {
                let Some(&v) = payload.get(at) else { break };
                at += 1;
                u16::from(v & 0x7F)
            };
            props.push(index);
        }
        out.push((id as u32, props));
    }
    out
}

/// EXIF, XMP and the primary image's ICC profile from a HEIC/HEIF file.
pub fn heif_metadata(file: &[u8]) -> Metadata {
    let mut meta = Metadata::default();
    let Some((_, meta_box)) = boxes(file).find(|(kind, _)| kind == b"meta") else {
        return meta;
    };
    let Some(children) = meta_box.get(4..) else {
        return meta;
    };
    let mut primary = None;
    let mut infos = Vec::new();
    let mut locations = Vec::new();
    let mut idat: &[u8] = &[];
    let mut icc_by_index: Vec<(u16, &[u8])> = Vec::new();
    let mut associations = Vec::new();
    for (kind, payload) in boxes(children) {
        match &kind {
            b"pitm" => {
                primary = match payload.first() {
                    Some(0) => be_uint(payload, 4, 2),
                    Some(_) => be_uint(payload, 4, 4),
                    None => None,
                }
                .map(|id| id as u32);
            }
            b"iinf" => infos = parse_iinf(payload),
            b"iloc" => locations = parse_iloc(payload).unwrap_or_default(),
            b"idat" => idat = payload,
            b"iprp" => {
                for (kind, payload) in boxes(payload) {
                    match &kind {
                        b"ipco" => {
                            for (index, (kind, property)) in boxes(payload).enumerate() {
                                if &kind == b"colr"
                                    && matches!(property.get(..4), Some(b"prof" | b"rICC"))
                                {
                                    icc_by_index.push((index as u16 + 1, &property[4..]));
                                }
                            }
                        }
                        b"ipma" => associations.extend(parse_ipma(payload)),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let item_data = |id: u32| -> Option<Vec<u8>> {
        let (_, location) = locations.iter().find(|(item, _)| *item == id)?;
        let source = match location.construction_method {
            0 => file,
            1 => idat,
            _ => return None,
        };
        let mut data = Vec::new();
        for &(offset, length) in &location.extents {
            let start = usize::try_from(location.base_offset.checked_add(offset)?).ok()?;
            let end = if length == 0 {
                source.len()
            } else {
                start.checked_add(usize::try_from(length).ok()?)?
            };
            data.extend_from_slice(source.get(start..end)?);
            if data.len() > 16 * 1024 * 1024 {
                return None;
            }
        }
        Some(data)
    };
    for info in &infos {
        if &info.kind == b"Exif" && meta.exif.is_none() {
            // Payload: a 4-byte offset to the TIFF header, then the block.
            meta.exif = item_data(info.id).and_then(|data| {
                let skip = be_uint(&data, 0, 4)? as usize;
                let body = data.get(4usize.checked_add(skip)?..)?;
                clean_exif(body).or_else(|| clean_exif(data.get(4..)?))
            });
        } else if &info.kind == b"mime"
            && meta.xmp.is_none()
            && (info.content_type.contains("rdf+xml") || info.content_type.contains("xmp"))
        {
            meta.xmp = item_data(info.id).filter(|xmp| !xmp.is_empty());
        }
    }
    let primary_props: Vec<u16> = primary
        .and_then(|id| associations.iter().find(|(item, _)| *item == id))
        .map(|(_, props)| props.clone())
        .unwrap_or_default();
    meta.icc = icc_by_index
        .iter()
        .find(|(index, _)| primary_props.contains(index))
        .or_else(|| icc_by_index.first())
        .map(|(_, icc)| icc.to_vec());
    meta
}

/// Whether a file starts with a HEIF `ftyp` this app can decode (HEVC
/// still images; AVIF is not supported by the decoder).
pub fn is_heif(file: &[u8]) -> bool {
    if file.get(4..8) != Some(b"ftyp") {
        return false;
    }
    let Some(major) = file.get(8..12) else {
        return false;
    };
    const HEVC_BRANDS: &[&[u8]] = &[
        b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx", b"hevm", b"hevs",
    ];
    if HEVC_BRANDS.contains(&major) {
        return true;
    }
    // `mif1`/`msf1` are generic; look for an HEVC brand among the
    // compatible brands and reject AVIF.
    let size = be_uint(file, 0, 4).unwrap_or(0) as usize;
    let brands = file.get(16..size.min(file.len()).max(16)).unwrap_or(&[]);
    let compatible: Vec<&[u8]> = brands.chunks_exact(4).collect();
    (major == b"mif1" || major == b"msf1")
        && !compatible.iter().any(|b| *b == b"avif" || *b == b"avis")
        && compatible.iter().any(|b| HEVC_BRANDS.contains(b))
}

/// The BPG file signature.
pub fn is_bpg(file: &[u8]) -> bool {
    file.starts_with(&[0x42, 0x50, 0x47, 0xFB])
}

/// EXIF (tag 1), ICC (tag 2) and XMP (tag 3) extension blocks of a BPG.
pub fn bpg_metadata(file: &[u8]) -> Metadata {
    let mut meta = Metadata::default();
    let Ok(parsed) = still265::internal::bpg_format::BpgHeader::read(file) else {
        return meta;
    };
    for extension in &parsed.extensions {
        match extension.tag {
            1 if meta.exif.is_none() => meta.exif = clean_exif(extension.data),
            2 if meta.icc.is_none() => meta.icc = Some(extension.data.to_vec()),
            3 if meta.xmp.is_none() => meta.xmp = Some(extension.data.to_vec()),
            _ => {}
        }
    }
    meta
}

// --- RAW embedded previews ---------------------------------------------------------

/// The largest embedded DCT JPEG in a RAW file: the camera's own preview,
/// found by scanning for JPEG start markers and probing each candidate's
/// header. Lossless JPEGs (the sensor data of CR2/DNG) are skipped. This
/// one scan covers CR2, CR3, NEF, ARW, DNG, ORF, RAF, RW2, PEF and SRW.
pub fn raw_preview_jpeg(file: &[u8]) -> Option<&[u8]> {
    // Header probes cost microseconds, but a tiled DNG holds hundreds of
    // lossless-JPEG tiles that each look like a candidate, so the cap is
    // generous; it only bounds pathological files.
    const MAX_PROBES: usize = 4096;
    let mut best: Option<(u32, usize)> = None;
    for (tried, at) in memchr::memmem::find_iter(file, &[0xFF, 0xD8, 0xFF]).enumerate() {
        if tried >= MAX_PROBES {
            break;
        }
        let candidate = &file[at..];
        // jpeg-decoder panics on some malformed frame headers; a probe of a
        // false-positive marker must never take the thumbnail down.
        let probed = std::panic::catch_unwind(|| {
            let mut decoder = jpeg_decoder::Decoder::new(candidate);
            decoder.read_info().ok()?;
            decoder.info()
        });
        let Ok(Some(info)) = probed else {
            continue;
        };
        if info.coding_process == jpeg_decoder::CodingProcess::Lossless
            || info.pixel_format != jpeg_decoder::PixelFormat::RGB24
        {
            continue;
        }
        let area = u32::from(info.width) * u32::from(info.height);
        if best.is_none_or(|(best_area, _)| area > best_area) {
            best = Some((area, at));
        }
    }
    best.map(|(_, at)| &file[at..])
}

/// The orientation a RAW file records for its sensor data: IFD0 of a
/// TIFF-based RAW, or the `CMT1` IFD of a CR3. `None` when the container
/// does not say (RAF keeps it in the embedded JPEG instead).
pub fn raw_orientation(file: &[u8]) -> Option<u8> {
    if let Some(orientation) = tiff_orientation(file) {
        return Some(orientation);
    }
    let at = memchr::memmem::find(file.get(..file.len().min(1 << 20))?, b"CMT1")?;
    tiff_orientation(file.get(at + 4..)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A little-endian EXIF block: IFD0 {Make, Orientation=6, ExifIFD ->
    /// {PixelX=4000, PixelY=3000}}.
    fn sample_exif() -> Vec<u8> {
        let mut out = vec![0x49, 0x49, 0x2A, 0x00, 8, 0, 0, 0];
        // IFD0 at 8: 3 entries.
        out.extend_from_slice(&3u16.to_le_bytes());
        // Make "Cam\0" inline (ASCII, count 4).
        out.extend_from_slice(&0x010Fu16.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(b"Cam\0");
        // Orientation = 6.
        out.extend_from_slice(&0x0112u16.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[6, 0, 0, 0]);
        // ExifIFD pointer -> 50.
        out.extend_from_slice(&0x8769u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&50u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // next IFD
        assert_eq!(out.len(), 50);
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&0xA002u16.to_le_bytes());
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&4000u32.to_le_bytes());
        out.extend_from_slice(&0xA003u16.to_le_bytes());
        out.extend_from_slice(&3u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[0xB8, 0x0B, 0, 0]);
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    #[test]
    fn normalizing_resets_orientation_and_fixes_dimensions() {
        let mut exif = sample_exif();
        assert_eq!(exif_orientation(&exif), 6);
        normalize_exif(&mut exif, 3000, 4000, true);
        assert_eq!(exif_orientation(&exif), 1);
        let tiff = Tiff::new(&exif).expect("tiff");
        let sub = tiff
            .find(8, TAG_EXIF_IFD)
            .and_then(|e| tiff.uint(&e))
            .expect("exif ifd");
        let x = tiff
            .find(sub as usize, TAG_PIXEL_X)
            .and_then(|e| tiff.uint(&e));
        let y = tiff
            .find(sub as usize, TAG_PIXEL_Y)
            .and_then(|e| tiff.uint(&e));
        assert_eq!((x, y), (Some(3000), Some(4000)));
    }

    #[test]
    fn a_tiff_rebuild_keeps_descriptive_tags_and_sub_ifds() {
        let rebuilt = exif_from_tiff(&sample_exif()).expect("rebuilt");
        assert!(is_tiff_blob(&rebuilt));
        let tiff = Tiff::new(&rebuilt).expect("tiff");
        let ifd0 = tiff.first_ifd().expect("ifd0");
        // Orientation is not carried (pixels are upright); Make is.
        assert!(tiff.find(ifd0, TAG_ORIENTATION).is_none());
        let make = tiff.find(ifd0, 0x010F).expect("make");
        assert_eq!(&rebuilt[tiff.value_range(&make).expect("range")], b"Cam\0");
        let sub = tiff
            .find(ifd0, TAG_EXIF_IFD)
            .and_then(|e| tiff.uint(&e))
            .expect("exif");
        let x = tiff
            .find(sub as usize, TAG_PIXEL_X)
            .and_then(|e| tiff.uint(&e));
        assert_eq!(x, Some(4000));
    }

    #[test]
    fn xmp_orientation_is_rewritten_in_both_spellings() {
        let mut xmp =
            br#"<x tiff:Orientation="6"/><tiff:Orientation>8</tiff:Orientation>"#.to_vec();
        normalize_xmp_orientation(&mut xmp);
        assert_eq!(
            xmp,
            br#"<x tiff:Orientation="1"/><tiff:Orientation>1</tiff:Orientation>"#.to_vec()
        );
    }

    #[test]
    fn jpeg_xmp_lands_after_the_app_segments() {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0xAA, 0xBB, 0xFF, 0xDB];
        assert!(insert_jpeg_xmp(&mut jpeg, b"<x/>"));
        assert_eq!(&jpeg[8..10], &[0xFF, 0xE1]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xDB]);
    }

    #[test]
    fn clean_exif_strips_the_jpeg_marker() {
        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&sample_exif());
        assert_eq!(clean_exif(&payload), Some(sample_exif()));
        assert_eq!(clean_exif(b"junk"), None);
    }
}
