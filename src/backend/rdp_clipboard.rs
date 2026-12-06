use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{Cursor, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context as _, Result, anyhow};
use image::{DynamicImage, GenericImageView as _, ImageFormat as ImgFormat, Rgb, RgbImage};
use ironrdp_cliprdr::{
    is_windows_device_name,
    pdu::{
        ClipboardFileAttributes, ClipboardFormatId, FileContentsFlags, FileContentsRequest,
        FileContentsResponse, FileDescriptor,
    },
};
use sha2::{Digest as _, Sha256};
use walkdir::WalkDir;

pub(crate) const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_LOCAL_CLIPBOARD_FILES: usize = 5_000;
pub(crate) const MAX_REMOTE_CLIPBOARD_FILES: usize = 512;
pub(crate) const MAX_REMOTE_CLIPBOARD_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
pub(crate) const REMOTE_FILE_CHUNK_SIZE: u32 = 256 * 1024;
pub(crate) const MAX_UPLOAD_CHUNK_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const LOCAL_PNG_FORMAT_ID: ClipboardFormatId = ClipboardFormatId(0xC010);
const MAX_WIRE_FILENAME_UTF16_UNITS: usize = 259;
const MAX_RETAINED_STAGING_DIRS: usize = 3;
const WINDOWS_EPOCH_DIFF_SECS: u64 = 11_644_473_600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClipboardSignature {
    Text(String),
    ImageHash([u8; 32]),
    Files(Vec<PathBuf>),
}

pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// Canonicalize existing paths so OS symlink aliases (e.g. macOS `/var` vs `/private/var`)
/// produce stable signatures for clipboard echo-loop suppression.
pub(crate) fn canonicalize_clipboard_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    paths
        .iter()
        .map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
        .collect()
}

pub(crate) fn gpui_image_to_png(format: gpui::ImageFormat, bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        return Err(anyhow!("clipboard image payload is empty"));
    }
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(anyhow!(
            "clipboard image exceeds {} MB limit",
            MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    let img_fmt = match format {
        gpui::ImageFormat::Png => ImgFormat::Png,
        gpui::ImageFormat::Jpeg => ImgFormat::Jpeg,
        gpui::ImageFormat::Webp => ImgFormat::WebP,
        gpui::ImageFormat::Gif => ImgFormat::Gif,
        gpui::ImageFormat::Bmp => ImgFormat::Bmp,
        gpui::ImageFormat::Tiff => ImgFormat::Tiff,
        other => {
            return Err(anyhow!("unsupported clipboard image format: {other:?}"));
        }
    };

    let decoded = image::load_from_memory_with_format(bytes, img_fmt)
        .with_context(|| format!("decode local clipboard {format:?} image"))?;
    if img_fmt == ImgFormat::Png {
        return Ok(bytes.to_vec());
    }

    encode_dynamic_image_as_png(&decoded)
}

pub(crate) fn validate_remote_png(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        return Err(anyhow!("remote clipboard PNG payload is empty"));
    }
    if bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(anyhow!("remote clipboard PNG exceeds size limit"));
    }
    let _ = image::load_from_memory_with_format(bytes, ImgFormat::Png)
        .context("validate remote clipboard PNG image")?;
    Ok(bytes.to_vec())
}

/// Encode PNG bytes as a standard 24-bit BI_RGB Windows `CF_DIB` payload
/// (BITMAPINFOHEADER + pixel bits, without the 14-byte BITMAPFILEHEADER).
pub(crate) fn png_to_cf_dib(png_bytes: &[u8]) -> Result<Vec<u8>> {
    if png_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(anyhow!("clipboard PNG exceeds size limit"));
    }
    let decoded = image::load_from_memory_with_format(png_bytes, ImgFormat::Png)
        .context("decode PNG for CF_DIB conversion")?;
    let rgb = composite_over_white(&decoded);
    let mut bmp = Vec::new();
    DynamicImage::ImageRgb8(rgb)
        .write_to(&mut Cursor::new(&mut bmp), ImgFormat::Bmp)
        .context("encode BMP for CF_DIB conversion")?;
    if bmp.len() <= 14 {
        return Err(anyhow!("encoded BMP output is unexpectedly truncated"));
    }
    Ok(bmp.split_off(14))
}

/// Convert Windows `CF_DIB` / `CF_DIBV5` bytes (DIB header + pixel data) into PNG bytes.
pub(crate) fn cf_dib_to_png(dib_bytes: &[u8]) -> Result<Vec<u8>> {
    if dib_bytes.len() < 40 {
        return Err(anyhow!("CF_DIB payload is smaller than BITMAPINFOHEADER"));
    }
    if dib_bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES * 2 {
        return Err(anyhow!("CF_DIB payload exceeds size limit"));
    }

    let header_size = u32::from_le_bytes(dib_bytes[0..4].try_into()?);
    let bit_count = u16::from_le_bytes(dib_bytes[14..16].try_into()?);
    let compression = u32::from_le_bytes(dib_bytes[16..20].try_into()?);
    let colors_used = u32::from_le_bytes(dib_bytes[32..36].try_into()?);

    if header_size < 40 || (header_size as usize) > dib_bytes.len() {
        return Err(anyhow!("invalid CF_DIB header size: {header_size}"));
    }

    let extra_palette_bytes: u32 = if bit_count <= 8 {
        let entries = if colors_used == 0 {
            1u32.checked_shl(u32::from(bit_count)).unwrap_or(256)
        } else {
            colors_used.min(256)
        };
        entries.saturating_mul(4)
    } else if header_size == 40 && compression == 3 {
        // BI_BITFIELDS on BITMAPINFOHEADER carries 3 DWORD color masks after the 40-byte header.
        12
    } else if header_size == 40 && compression == 6 {
        // BI_ALPHABITFIELDS on BITMAPINFOHEADER carries 4 DWORD color masks.
        16
    } else {
        colors_used.min(256).saturating_mul(4)
    };

    let pixel_offset = 14u32
        .checked_add(header_size)
        .and_then(|v| v.checked_add(extra_palette_bytes))
        .ok_or_else(|| anyhow!("CF_DIB pixel offset overflow"))?;
    let file_size = u32::try_from(14usize + dib_bytes.len())
        .map_err(|_| anyhow!("CF_DIB file size exceeds 32-bit BMP header limit"))?;

    if pixel_offset > file_size {
        return Err(anyhow!(
            "CF_DIB pixel offset {pixel_offset} exceeds payload size {file_size}"
        ));
    }

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib_bytes);

    let mut decoded = image::load_from_memory_with_format(&bmp, ImgFormat::Bmp)
        .context("decode Windows CF_DIB bitmap")?;

    // Classic Win32 GDI 32-bit BI_RGB DIBs frequently leave the 4th byte as 0x00 for every
    // pixel (unused padding rather than transparency). Promote all-zero alpha to opaque.
    if bit_count == 32
        && let DynamicImage::ImageRgba8(ref mut rgba) = decoded
        && rgba.pixels().all(|pixel| pixel[3] == 0)
    {
        for pixel in rgba.pixels_mut() {
            pixel[3] = 0xFF;
        }
    }

    encode_dynamic_image_as_png(&decoded)
}

fn composite_over_white(image: &DynamicImage) -> RgbImage {
    let (width, height) = image.dimensions();
    let rgba = image.to_rgba8();
    let mut rgb = RgbImage::new(width, height);
    for (dst, src) in rgb.pixels_mut().zip(rgba.pixels()) {
        let a = u16::from(src[3]);
        if a == 255 {
            *dst = Rgb([src[0], src[1], src[2]]);
        } else {
            let inv_a = 255 - a;
            let r = ((u16::from(src[0]) * a + 255 * inv_a + 127) / 255) as u8;
            let g = ((u16::from(src[1]) * a + 255 * inv_a + 127) / 255) as u8;
            let b = ((u16::from(src[2]) * a + 255 * inv_a + 127) / 255) as u8;
            *dst = Rgb([r, g, b]);
        }
    }
    rgb
}

fn encode_dynamic_image_as_png(image: &DynamicImage) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImgFormat::Png)
        .context("encode clipboard image as PNG")?;
    if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(anyhow!(
            "encoded PNG exceeds {} MB limit",
            MAX_CLIPBOARD_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    Ok(png)
}

#[derive(Debug, Clone)]
pub(crate) struct LocalClipboardFileEntry {
    pub(crate) path: PathBuf,
    pub(crate) is_dir: bool,
    pub(crate) size: u64,
}

fn system_time_to_filetime(time: std::time::SystemTime) -> Option<u64> {
    let unix = time.duration_since(UNIX_EPOCH).ok()?;
    let secs = unix.as_secs().checked_add(WINDOWS_EPOCH_DIFF_SECS)?;
    let ticks_from_secs = secs.checked_mul(10_000_000)?;
    let subsec_ticks = u64::from(unix.subsec_nanos() / 100);
    ticks_from_secs.checked_add(subsec_ticks)
}

fn wire_name_fits_limit(relative_path: Option<&str>, name: &str) -> bool {
    let units = match relative_path {
        Some(rel) if !rel.is_empty() => {
            rel.encode_utf16().count() + 1 + name.encode_utf16().count()
        }
        _ => name.encode_utf16().count(),
    };
    !name.is_empty() && units <= MAX_WIRE_FILENAME_UTF16_UNITS
}

/// Expand local clipboard file/directory paths into parallel `FileDescriptor` +
/// `LocalClipboardFileEntry` tables ready for `Cliprdr::initiate_file_copy`.
pub(crate) fn build_local_file_list(
    root_paths: &[PathBuf],
) -> (Vec<FileDescriptor>, Vec<LocalClipboardFileEntry>) {
    let mut descriptors = Vec::new();
    let mut entries = Vec::new();
    let mut seen_roots = HashSet::new();
    let mut used_top_names = HashSet::new();

    for raw_root in root_paths {
        if descriptors.len() >= MAX_LOCAL_CLIPBOARD_FILES {
            break;
        }
        let canonical_root = fs::canonicalize(raw_root).unwrap_or_else(|_| raw_root.clone());
        if !seen_roots.insert(canonical_root) {
            continue;
        }
        let Ok(root_meta) = fs::metadata(raw_root) else {
            continue;
        };
        let Some(root_name) = raw_root.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if root_name.is_empty() || !used_top_names.insert(root_name.to_ascii_lowercase()) {
            continue;
        }

        if root_meta.is_file() {
            if !wire_name_fits_limit(None, root_name) {
                continue;
            }
            let size = root_meta.len();
            let mut desc = FileDescriptor::new(root_name)
                .with_attributes(ClipboardFileAttributes::ARCHIVE)
                .with_file_size(size);
            if let Ok(mtime) = root_meta.modified()
                && let Some(ft) = system_time_to_filetime(mtime)
            {
                desc = desc.with_last_write_time(ft);
            }
            descriptors.push(desc);
            entries.push(LocalClipboardFileEntry {
                path: raw_root.clone(),
                is_dir: false,
                size,
            });
            continue;
        }

        if root_meta.is_dir() {
            let parent_dir = raw_root.parent();
            for entry in WalkDir::new(raw_root)
                .follow_links(false)
                .into_iter()
                .flatten()
            {
                if descriptors.len() >= MAX_LOCAL_CLIPBOARD_FILES {
                    break;
                }
                let entry_path = entry.path();
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                if !meta.is_dir() && !meta.is_file() {
                    continue;
                }

                let rel_from_parent = match parent_dir {
                    Some(parent) => entry_path.strip_prefix(parent).ok(),
                    None => None,
                };
                let Some(rel_path) = rel_from_parent else {
                    continue;
                };
                let components: Option<Vec<&str>> = rel_path
                    .components()
                    .map(|c| c.as_os_str().to_str())
                    .collect();
                let Some(components) = components else {
                    continue;
                };
                let Some((name, dir_parts)) = components.split_last() else {
                    continue;
                };
                let relative_wire = if dir_parts.is_empty() {
                    None
                } else {
                    Some(dir_parts.join("\\"))
                };
                if !wire_name_fits_limit(relative_wire.as_deref(), name) {
                    continue;
                }

                let is_dir = meta.is_dir();
                let size = if is_dir { 0 } else { meta.len() };
                let attrs = if is_dir {
                    ClipboardFileAttributes::DIRECTORY
                } else {
                    ClipboardFileAttributes::ARCHIVE
                };
                let mut desc = FileDescriptor::new(*name).with_attributes(attrs);
                if !is_dir {
                    desc = desc.with_file_size(size);
                }
                if let Some(rel) = relative_wire {
                    desc = desc.with_relative_path(rel);
                }
                if let Ok(mtime) = meta.modified()
                    && let Some(ft) = system_time_to_filetime(mtime)
                {
                    desc = desc.with_last_write_time(ft);
                }

                descriptors.push(desc);
                entries.push(LocalClipboardFileEntry {
                    path: entry_path.to_path_buf(),
                    is_dir,
                    size,
                });
            }
        }
    }

    (descriptors, entries)
}

pub(crate) fn read_local_file_range(
    path: &Path,
    offset: u64,
    requested_size: u32,
) -> Result<Vec<u8>> {
    let max_len = (requested_size as usize).min(MAX_UPLOAD_CHUNK_BYTES);
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    file.seek(SeekFrom::Start(offset))
        .with_context(|| format!("seek {} to {offset}", path.display()))?;

    let mut buffer = vec![0u8; max_len];
    let mut filled = 0usize;
    while filled < max_len {
        let n = file
            .read(&mut buffer[filled..])
            .with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buffer.truncate(filled);
    Ok(buffer)
}

fn validate_safe_component(comp: &str) -> Result<()> {
    if comp.is_empty()
        || comp == "."
        || comp == ".."
        || comp.contains('/')
        || comp.contains('\\')
        || comp.contains('\0')
        || comp.contains(':')
        || is_windows_device_name(comp)
    {
        return Err(anyhow!(
            "unsafe remote clipboard filename component: {comp:?}"
        ));
    }
    Ok(())
}

/// Resolve a sanitized remote `FileDescriptor` inside `staging_dir`, returning
/// `(full_path, top_level_entry_path)`.
pub(crate) fn resolve_remote_descriptor_path(
    staging_dir: &Path,
    desc: &FileDescriptor,
) -> Result<(PathBuf, PathBuf)> {
    let mut components = Vec::new();
    if let Some(rel) = desc.relative_path.as_deref() {
        for part in rel.split(['\\', '/']) {
            if part.is_empty() {
                continue;
            }
            validate_safe_component(part)?;
            components.push(part);
        }
    }
    validate_safe_component(&desc.name)?;
    components.push(&desc.name);

    let top_level = staging_dir.join(components[0]);
    let mut full = staging_dir.to_path_buf();
    for comp in &components {
        full.push(comp);
    }
    if !full.starts_with(staging_dir) {
        return Err(anyhow!(
            "resolved remote clipboard path escapes staging directory"
        ));
    }
    Ok((full, top_level))
}

/// Owns a per-RDP-tab temporary staging root and cleans up old transfers + tab root on drop.
#[derive(Debug)]
pub(crate) struct RemoteClipboardStaging {
    root_dir: PathBuf,
    counter: u64,
    retained_dirs: VecDeque<PathBuf>,
}

impl RemoteClipboardStaging {
    pub(crate) fn new(tab_id: &str) -> Self {
        let prefix: String = tab_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(16)
            .collect();
        let tab_slug = if prefix.is_empty() {
            "tab".to_string()
        } else {
            prefix
        };
        let root_dir = std::env::temp_dir()
            .join("ashell-rdp-clip")
            .join(format!("pid-{}", std::process::id()))
            .join(tab_slug);
        Self {
            root_dir,
            counter: 0,
            retained_dirs: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_root(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            counter: 0,
            retained_dirs: VecDeque::new(),
        }
    }

    pub(crate) fn create_transfer_dir(&mut self) -> Result<PathBuf> {
        self.counter = self.counter.wrapping_add(1);
        let dir = self.root_dir.join(format!("clip-{}", self.counter));
        fs::create_dir_all(&dir)
            .with_context(|| format!("create RDP clipboard staging dir {}", dir.display()))?;
        let canonical = fs::canonicalize(&dir).unwrap_or(dir);
        Ok(canonical)
    }

    pub(crate) fn retain_completed_dir(&mut self, dir: PathBuf) {
        self.retained_dirs.push_back(dir);
        while self.retained_dirs.len() > MAX_RETAINED_STAGING_DIRS {
            if let Some(oldest) = self.retained_dirs.pop_front() {
                let _ = fs::remove_dir_all(oldest);
            }
        }
    }
}

impl Drop for RemoteClipboardStaging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root_dir);
    }
}

#[derive(Debug)]
struct PendingRemoteFile {
    index: i32,
    path: PathBuf,
    expected_size: Option<u64>,
}

#[derive(Debug)]
struct ActiveRemoteFile {
    index: i32,
    stream_id: u32,
    file: File,
    expected_size: Option<u64>,
    next_offset: u64,
    last_requested: u32,
    awaiting_size: bool,
}

#[derive(Debug)]
pub(crate) enum RemoteDownloadStep {
    NeedRequest {
        request: FileContentsRequest,
        progress: Option<(usize, usize)>,
    },
    Completed {
        staging_dir: PathBuf,
        top_level_paths: Vec<PathBuf>,
        file_count: usize,
        total_bytes: u64,
    },
    Failed(String),
}

#[derive(Debug)]
pub(crate) struct RemoteFileDownload {
    clip_data_id: Option<u32>,
    staging_dir: PathBuf,
    top_level_paths: Vec<PathBuf>,
    queue: VecDeque<PendingRemoteFile>,
    active: Option<ActiveRemoteFile>,
    completed_files: usize,
    total_files: usize,
    bytes_downloaded: u64,
    next_stream_id: u32,
    cleanup_on_drop: bool,
}

impl RemoteFileDownload {
    pub(crate) fn start(
        staging_dir: PathBuf,
        files: &[FileDescriptor],
        clip_data_id: Option<u32>,
        next_stream_id: u32,
    ) -> Result<(Option<Self>, RemoteDownloadStep)> {
        if files.is_empty() {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(anyhow!("remote clipboard file list is empty"));
        }
        if files.len() > MAX_REMOTE_CLIPBOARD_FILES {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(anyhow!(
                "remote clipboard contains {} entries (limit: {})",
                files.len(),
                MAX_REMOTE_CLIPBOARD_FILES
            ));
        }

        let mut known_total_bytes = 0u64;
        for desc in files {
            if let Some(size) = desc.file_size {
                known_total_bytes = known_total_bytes.saturating_add(size);
                if known_total_bytes > MAX_REMOTE_CLIPBOARD_TOTAL_BYTES {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(anyhow!(
                        "remote clipboard files exceed {} MB limit",
                        MAX_REMOTE_CLIPBOARD_TOTAL_BYTES / (1024 * 1024)
                    ));
                }
            }
        }

        let mut top_level_paths = Vec::new();
        let mut seen_top = HashSet::new();
        let mut queue = VecDeque::new();
        let mut total_files = 0usize;

        for (idx, desc) in files.iter().enumerate() {
            let Ok(lindex) = i32::try_from(idx) else {
                break;
            };
            let (full_path, top_path) = match resolve_remote_descriptor_path(&staging_dir, desc) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(err);
                }
            };
            if seen_top.insert(top_path.clone()) {
                top_level_paths.push(top_path);
            }

            let is_dir = desc
                .attributes
                .is_some_and(|attrs| attrs.contains(ClipboardFileAttributes::DIRECTORY));
            if is_dir {
                if let Err(err) = fs::create_dir_all(&full_path) {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(err).context("create staged remote directory");
                }
            } else {
                if let Some(parent) = full_path.parent()
                    && let Err(err) = fs::create_dir_all(parent)
                {
                    let _ = fs::remove_dir_all(&staging_dir);
                    return Err(err).context("create parent directory for staged remote file");
                }
                total_files += 1;
                if desc.file_size == Some(0) {
                    if let Err(err) = File::create(&full_path) {
                        let _ = fs::remove_dir_all(&staging_dir);
                        return Err(err).context("create empty staged remote file");
                    }
                } else {
                    queue.push_back(PendingRemoteFile {
                        index: lindex,
                        path: full_path,
                        expected_size: desc.file_size,
                    });
                }
            }
        }

        let completed_files = total_files.saturating_sub(queue.len());
        let mut download = Self {
            clip_data_id,
            staging_dir,
            top_level_paths,
            queue,
            active: None,
            completed_files,
            total_files,
            bytes_downloaded: 0,
            next_stream_id: next_stream_id.max(1),
            cleanup_on_drop: true,
        };

        let step = download.advance_next();
        match step {
            RemoteDownloadStep::NeedRequest { .. } => Ok((Some(download), step)),
            RemoteDownloadStep::Completed { .. } | RemoteDownloadStep::Failed(_) => {
                Ok((None, step))
            }
        }
    }

    pub(crate) fn clip_data_id(&self) -> Option<u32> {
        self.clip_data_id
    }

    pub(crate) fn next_stream_id(&self) -> u32 {
        self.next_stream_id
    }

    pub(crate) fn active_stream_id(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.stream_id)
    }

    fn alloc_stream_id(&mut self) -> u32 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1);
        if self.next_stream_id == 0 {
            self.next_stream_id = 1;
        }
        id
    }

    fn advance_next(&mut self) -> RemoteDownloadStep {
        loop {
            let Some(next) = self.queue.pop_front() else {
                self.cleanup_on_drop = false;
                let file_count = self.total_files.max(self.top_level_paths.len());
                return RemoteDownloadStep::Completed {
                    staging_dir: self.staging_dir.clone(),
                    top_level_paths: self.top_level_paths.clone(),
                    file_count,
                    total_bytes: self.bytes_downloaded,
                };
            };

            let file = match File::create(&next.path) {
                Ok(file) => file,
                Err(err) => {
                    return RemoteDownloadStep::Failed(format!(
                        "create staged file {}: {err}",
                        next.path.display()
                    ));
                }
            };

            if next.expected_size == Some(0) {
                self.completed_files += 1;
                continue;
            }

            let stream_id = self.alloc_stream_id();
            let (request, awaiting_size, last_requested) = match next.expected_size {
                Some(total) => {
                    let chunk = total.min(u64::from(REMOTE_FILE_CHUNK_SIZE)) as u32;
                    (
                        FileContentsRequest {
                            stream_id,
                            index: next.index,
                            flags: FileContentsFlags::RANGE,
                            position: 0,
                            requested_size: chunk,
                            data_id: self.clip_data_id,
                        },
                        false,
                        chunk,
                    )
                }
                None => (
                    FileContentsRequest {
                        stream_id,
                        index: next.index,
                        flags: FileContentsFlags::SIZE,
                        position: 0,
                        requested_size: 8,
                        data_id: self.clip_data_id,
                    },
                    true,
                    8,
                ),
            };

            self.active = Some(ActiveRemoteFile {
                index: next.index,
                stream_id,
                file,
                expected_size: next.expected_size,
                next_offset: 0,
                last_requested,
                awaiting_size,
            });
            let progress =
                (self.total_files > 0).then_some((self.completed_files + 1, self.total_files));
            return RemoteDownloadStep::NeedRequest { request, progress };
        }
    }

    pub(crate) fn on_response(
        &mut self,
        response: &FileContentsResponse<'_>,
    ) -> RemoteDownloadStep {
        let Some(mut active) = self.active.take() else {
            return RemoteDownloadStep::Failed("no active remote file download".to_string());
        };
        if response.stream_id() != active.stream_id {
            self.active = Some(active);
            return RemoteDownloadStep::Failed(format!(
                "unexpected FileContentsResponse stream_id {}",
                response.stream_id()
            ));
        }
        if response.is_error() {
            return RemoteDownloadStep::Failed(
                "remote server returned error while transferring clipboard file".to_string(),
            );
        }

        if active.awaiting_size {
            let size = match response.data_as_size() {
                Ok(size) => size,
                Err(err) => {
                    return RemoteDownloadStep::Failed(format!(
                        "invalid remote clipboard file size response: {err}"
                    ));
                }
            };
            if self.bytes_downloaded.saturating_add(size) > MAX_REMOTE_CLIPBOARD_TOTAL_BYTES {
                return RemoteDownloadStep::Failed(format!(
                    "remote clipboard files exceed {} MB limit",
                    MAX_REMOTE_CLIPBOARD_TOTAL_BYTES / (1024 * 1024)
                ));
            }
            if size == 0 {
                drop(active.file);
                self.completed_files += 1;
                return self.advance_next();
            }
            active.expected_size = Some(size);
            active.awaiting_size = false;
            let chunk = size.min(u64::from(REMOTE_FILE_CHUNK_SIZE)) as u32;
            let stream_id = self.alloc_stream_id();
            active.stream_id = stream_id;
            active.last_requested = chunk;
            let request = FileContentsRequest {
                stream_id,
                index: active.index,
                flags: FileContentsFlags::RANGE,
                position: 0,
                requested_size: chunk,
                data_id: self.clip_data_id,
            };
            self.active = Some(active);
            return RemoteDownloadStep::NeedRequest {
                request,
                progress: None,
            };
        }

        let data = response.data();
        if data.is_empty() || data.len() > active.last_requested as usize {
            return RemoteDownloadStep::Failed(
                "remote clipboard file chunk was empty or exceeded requested size".to_string(),
            );
        }
        let expected_size = active.expected_size.unwrap_or(0);
        let remaining = expected_size.saturating_sub(active.next_offset);
        let take = (data.len() as u64).min(remaining) as usize;
        if self.bytes_downloaded.saturating_add(take as u64) > MAX_REMOTE_CLIPBOARD_TOTAL_BYTES {
            return RemoteDownloadStep::Failed(format!(
                "remote clipboard files exceed {} MB limit",
                MAX_REMOTE_CLIPBOARD_TOTAL_BYTES / (1024 * 1024)
            ));
        }

        if let Err(err) = active.file.write_all(&data[..take]) {
            return RemoteDownloadStep::Failed(format!("write staged clipboard file: {err}"));
        }
        active.next_offset = active.next_offset.saturating_add(take as u64);
        self.bytes_downloaded = self.bytes_downloaded.saturating_add(take as u64);

        if active.next_offset >= expected_size {
            let _ = active.file.flush();
            drop(active.file);
            self.completed_files += 1;
            return self.advance_next();
        }

        let next_remaining = expected_size.saturating_sub(active.next_offset);
        let next_chunk = next_remaining.min(u64::from(REMOTE_FILE_CHUNK_SIZE)) as u32;
        let stream_id = self.alloc_stream_id();
        active.stream_id = stream_id;
        active.last_requested = next_chunk;
        let request = FileContentsRequest {
            stream_id,
            index: active.index,
            flags: FileContentsFlags::RANGE,
            position: active.next_offset,
            requested_size: next_chunk,
            data_id: self.clip_data_id,
        };
        self.active = Some(active);
        RemoteDownloadStep::NeedRequest {
            request,
            progress: None,
        }
    }
}

impl Drop for RemoteFileDownload {
    fn drop(&mut self) {
        self.active.take();
        if self.cleanup_on_drop {
            let _ = fs::remove_dir_all(&self.staging_dir);
        }
    }
}

/// Write local file/directory paths onto the host OS clipboard so the user can paste
/// them directly into Finder / Explorer / Linux file managers.
pub(crate) fn write_host_clipboard_files(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }

    #[cfg(target_os = "macos")]
    {
        use objc2::{rc::Retained, runtime::ProtocolObject};
        use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
        use objc2_foundation::{NSArray, NSString, NSURL};

        let pb = NSPasteboard::generalPasteboard();
        pb.clearContents();
        let mut objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> =
            Vec::with_capacity(paths.len());
        for path in paths {
            let path_str = path.to_string_lossy();
            let ns_path = NSString::from_str(&path_str);
            let url = NSURL::fileURLWithPath_isDirectory(&ns_path, path.is_dir());
            objects.push(ProtocolObject::from_retained(url));
        }
        let array = NSArray::from_retained_slice(&objects);
        if !pb.writeObjects(&array) {
            return Err(anyhow!("NSPasteboard::writeObjects failed for file URLs"));
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        write_windows_hdrop(paths)
    }

    #[cfg(target_os = "linux")]
    {
        const URI_PATH_SET: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
            .add(b' ')
            .add(b'#')
            .add(b'%')
            .add(b'?');
        let mut uri_list = String::new();
        for path in paths {
            let raw = path.to_string_lossy();
            let encoded = percent_encoding::utf8_percent_encode(&raw, URI_PATH_SET);
            uri_list.push_str("file://");
            uri_list.push_str(&encoded.to_string());
            uri_list.push_str("\r\n");
        }
        write_linux_clipboard_mime("text/uri-list", uri_list.as_bytes())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = paths;
        Err(anyhow!(
            "file clipboard write is not supported on this platform"
        ))
    }
}

/// Optional native OS clipboard writer for PNG images where GPUI's default writer lacks
/// full format coverage (Windows `CF_DIB` compatibility for Paint/legacy apps, and Linux
/// image MIME types). Returns `Ok(true)` if written natively, `Ok(false)` to let GPUI write.
pub(crate) fn write_host_clipboard_image_native(png_bytes: &[u8]) -> Result<bool> {
    #[cfg(target_os = "windows")]
    {
        let dib_bytes = png_to_cf_dib(png_bytes).ok();
        write_windows_image(png_bytes, dib_bytes.as_deref())?;
        Ok(true)
    }

    #[cfg(target_os = "linux")]
    {
        write_linux_clipboard_mime("image/png", png_bytes)?;
        Ok(true)
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = png_bytes;
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn write_linux_clipboard_mime(mime: &str, data: &[u8]) -> Result<()> {
    use std::process::{Command, Stdio};

    let try_spawn = |program: &str, args: &[&str]| -> Result<()> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("spawn {program}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(data)?;
        }
        // `wl-copy` and `xclip` stay resident or fork to serve selection requests, so
        // do not wait indefinitely on them after closing stdin.
        Ok(())
    };

    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && try_spawn("wl-copy", &["--type", mime]).is_ok()
    {
        return Ok(());
    }
    try_spawn("xclip", &["-selection", "clipboard", "-t", mime])
}

#[cfg(target_os = "windows")]
struct WinClipboardGuard;

#[cfg(target_os = "windows")]
impl WinClipboardGuard {
    fn open() -> Result<Self> {
        use windows::Win32::{Foundation::HWND, System::DataExchange::OpenClipboard};
        for attempt in 0..10 {
            if unsafe { OpenClipboard(HWND::default()) }.is_ok() {
                return Ok(Self);
            }
            if attempt < 9 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Err(anyhow!("failed to open Windows clipboard"))
    }
}

#[cfg(target_os = "windows")]
impl Drop for WinClipboardGuard {
    fn drop(&mut self) {
        use windows::Win32::System::DataExchange::CloseClipboard;
        let _ = unsafe { CloseClipboard() };
    }
}

#[cfg(target_os = "windows")]
fn set_windows_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<()> {
    use windows::Win32::{
        Foundation::{GlobalFree, HANDLE},
        System::{
            DataExchange::SetClipboardData,
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        },
    };

    if bytes.is_empty() {
        return Err(anyhow!("Windows clipboard payload is empty"));
    }

    unsafe {
        let hglobal =
            GlobalAlloc(GMEM_MOVEABLE, bytes.len()).context("GlobalAlloc for Windows clipboard")?;
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            let _ = GlobalFree(hglobal);
            return Err(anyhow!("GlobalLock returned null"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        let _ = GlobalUnlock(hglobal);
        if let Err(err) = SetClipboardData(format, HANDLE(hglobal.0)) {
            let _ = GlobalFree(hglobal);
            return Err(anyhow!("SetClipboardData({format}) failed: {err}"));
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn write_windows_hdrop(paths: &[PathBuf]) -> Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::{
        Foundation::BOOL,
        System::{DataExchange::EmptyClipboard, Ole::CF_HDROP},
        UI::Shell::DROPFILES,
    };

    let mut utf16_units: Vec<u16> = Vec::new();
    for path in paths {
        utf16_units.extend(path.as_os_str().encode_wide());
        utf16_units.push(0);
    }
    utf16_units.push(0);

    let header_size = std::mem::size_of::<DROPFILES>();
    let dropfiles = DROPFILES {
        pFiles: header_size as u32,
        fWide: BOOL(1),
        ..Default::default()
    };
    let mut payload = Vec::with_capacity(header_size + utf16_units.len() * 2);
    let header_bytes = unsafe {
        std::slice::from_raw_parts((&dropfiles as *const DROPFILES).cast::<u8>(), header_size)
    };
    payload.extend_from_slice(header_bytes);
    for unit in utf16_units {
        payload.extend_from_slice(&unit.to_le_bytes());
    }

    let _guard = WinClipboardGuard::open()?;
    unsafe { EmptyClipboard().context("EmptyClipboard")? };
    set_windows_clipboard_bytes(u32::from(CF_HDROP.0), &payload)
}

#[cfg(target_os = "windows")]
fn write_windows_image(png_bytes: &[u8], dib_bytes: Option<&[u8]>) -> Result<()> {
    use windows::Win32::System::{
        DataExchange::{EmptyClipboard, RegisterClipboardFormatW},
        Ole::CF_DIB,
    };

    let _guard = WinClipboardGuard::open()?;
    unsafe { EmptyClipboard().context("EmptyClipboard")? };

    let png_fmt = unsafe { RegisterClipboardFormatW(windows::core::w!("PNG")) };
    if png_fmt != 0 {
        set_windows_clipboard_bytes(png_fmt, png_bytes)?;
    }
    if let Some(dib) = dib_bytes {
        set_windows_clipboard_bytes(u32::from(CF_DIB.0), dib)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn make_sample_png_with_alpha() -> Vec<u8> {
        let mut img = RgbaImage::new(4, 3);
        for (x, y, pixel) in img.enumerate_pixels_mut() {
            *pixel = if x == 0 && y == 0 {
                Rgba([255, 0, 0, 255])
            } else if x == 1 && y == 0 {
                Rgba([0, 255, 0, 0]) // transparent -> composites to white in CF_DIB
            } else {
                Rgba([10, 40, 200, 255])
            };
        }
        let mut out = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), ImgFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn png_and_cf_dib_roundtrip_preserves_dimensions_and_composites_alpha() {
        let png = make_sample_png_with_alpha();
        let dib = png_to_cf_dib(&png).unwrap();
        assert!(dib.len() >= 40);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 24);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0);

        let restored_png = cf_dib_to_png(&dib).unwrap();
        let decoded = image::load_from_memory_with_format(&restored_png, ImgFormat::Png).unwrap();
        assert_eq!(decoded.dimensions(), (4, 3));
        assert_eq!(decoded.get_pixel(0, 0), Rgba([255, 0, 0, 255]));
        // Transparent pixel was composited over white for 24-bit CF_DIB
        assert_eq!(decoded.get_pixel(1, 0), Rgba([255, 255, 255, 255]));
        assert_eq!(decoded.get_pixel(2, 1), Rgba([10, 40, 200, 255]));
    }

    #[test]
    fn cf_dib_32bit_all_zero_alpha_is_promoted_to_opaque() {
        // Construct a minimal 1x1 32-bit BI_RGB DIB with alpha=0x00 (classic Win32 GDI output).
        let mut dib = vec![0u8; 44];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes()); // biSize
        dib[4..8].copy_from_slice(&1i32.to_le_bytes()); // biWidth
        dib[8..12].copy_from_slice(&1i32.to_le_bytes()); // biHeight
        dib[12..14].copy_from_slice(&1u16.to_le_bytes()); // biPlanes
        dib[14..16].copy_from_slice(&32u16.to_le_bytes()); // biBitCount
        dib[16..20].copy_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dib[40..44].copy_from_slice(&[0x33, 0x66, 0x99, 0x00]); // B, G, R, A=0

        let png = cf_dib_to_png(&dib).unwrap();
        let decoded = image::load_from_memory_with_format(&png, ImgFormat::Png).unwrap();
        assert_eq!(decoded.get_pixel(0, 0), Rgba([0x99, 0x66, 0x33, 0xFF]));
    }

    #[test]
    fn build_local_file_list_expands_files_and_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        let single = dir.path().join("note.txt");
        fs::write(&single, b"hello world").unwrap();

        let folder = dir.path().join("project");
        let sub = folder.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let nested = sub.join("data.bin");
        fs::write(&nested, b"0123456789").unwrap();

        let (descriptors, entries) = build_local_file_list(&[single.clone(), folder.clone()]);
        assert_eq!(descriptors.len(), entries.len());
        assert_eq!(descriptors.len(), 4);

        assert_eq!(descriptors[0].name, "note.txt");
        assert_eq!(descriptors[0].relative_path, None);
        assert_eq!(descriptors[0].file_size, Some(11));

        let nested_idx = descriptors
            .iter()
            .position(|d| d.name == "data.bin")
            .unwrap();
        assert_eq!(
            descriptors[nested_idx].relative_path.as_deref(),
            Some("project\\sub")
        );
        assert_eq!(descriptors[nested_idx].file_size, Some(10));

        let slice = read_local_file_range(&entries[nested_idx].path, 3, 4).unwrap();
        assert_eq!(slice, b"3456");
    }

    #[test]
    fn remote_file_download_streams_chunks_and_rejects_unsafe_names() {
        let tmp = tempfile::tempdir().unwrap();
        let mut staging = RemoteClipboardStaging::with_root(tmp.path().join("staging"));

        // Reject Windows reserved device names
        let bad_dir = staging.create_transfer_dir().unwrap();
        let bad_desc = FileDescriptor::new("CON.txt").with_file_size(4);
        assert!(RemoteFileDownload::start(bad_dir, &[bad_desc], Some(1), 1).is_err());

        // Stream a directory + empty file + multi-chunk file + size-queried file
        let transfer_dir = staging.create_transfer_dir().unwrap();
        let files = vec![
            FileDescriptor::new("bundle").with_attributes(ClipboardFileAttributes::DIRECTORY),
            FileDescriptor::new("empty.txt")
                .with_relative_path("bundle")
                .with_file_size(0),
            FileDescriptor::new("chunked.bin")
                .with_relative_path("bundle")
                .with_file_size(5),
            FileDescriptor::new("unknown_size.txt"),
        ];

        let (dl_opt, step) =
            RemoteFileDownload::start(transfer_dir.clone(), &files, Some(7), 10).unwrap();
        let mut dl = dl_opt.expect("download should be active");

        // Request 1: chunked.bin first chunk
        let req1 = match step {
            RemoteDownloadStep::NeedRequest { request, .. } => request,
            other => panic!("expected NeedRequest, got {other:?}"),
        };
        assert_eq!(req1.index, 2);
        assert_eq!(req1.flags, FileContentsFlags::RANGE);
        assert_eq!(req1.data_id, Some(7));

        // Partial chunk (2 bytes out of 5) -> requests remaining 3 bytes
        let step2 = dl.on_response(&FileContentsResponse::new_data_response(
            req1.stream_id,
            b"AB".as_slice(),
        ));
        let req2 = match step2 {
            RemoteDownloadStep::NeedRequest { request, .. } => request,
            other => panic!("expected second range request, got {other:?}"),
        };
        assert_eq!(req2.position, 2);
        assert_eq!(req2.requested_size, 3);

        // Complete chunked.bin -> advances to unknown_size.txt SIZE query
        let step3 = dl.on_response(&FileContentsResponse::new_data_response(
            req2.stream_id,
            b"CDE".as_slice(),
        ));
        let req3 = match step3 {
            RemoteDownloadStep::NeedRequest { request, .. } => request,
            other => panic!("expected SIZE request, got {other:?}"),
        };
        assert_eq!(req3.index, 3);
        assert_eq!(req3.flags, FileContentsFlags::SIZE);

        // Answer SIZE = 4 -> requests RANGE(0..4)
        let step4 = dl.on_response(&FileContentsResponse::new_size_response(req3.stream_id, 4));
        let req4 = match step4 {
            RemoteDownloadStep::NeedRequest { request, .. } => request,
            other => panic!("expected RANGE after SIZE, got {other:?}"),
        };
        assert_eq!(req4.flags, FileContentsFlags::RANGE);
        assert_eq!(req4.requested_size, 4);

        // Answer RANGE -> Completed!
        let step5 = dl.on_response(&FileContentsResponse::new_data_response(
            req4.stream_id,
            b"WXYZ".as_slice(),
        ));
        match step5 {
            RemoteDownloadStep::Completed {
                top_level_paths,
                file_count,
                total_bytes,
                ..
            } => {
                assert_eq!(file_count, 3);
                assert_eq!(total_bytes, 9);
                assert_eq!(top_level_paths.len(), 2);
                assert_eq!(
                    fs::read(transfer_dir.join("bundle").join("empty.txt")).unwrap(),
                    b""
                );
                assert_eq!(
                    fs::read(transfer_dir.join("bundle").join("chunked.bin")).unwrap(),
                    b"ABCDE"
                );
                assert_eq!(
                    fs::read(transfer_dir.join("unknown_size.txt")).unwrap(),
                    b"WXYZ"
                );
            }
            other => panic!("expected Completed, got {other:?}"),
        }
    }
}
