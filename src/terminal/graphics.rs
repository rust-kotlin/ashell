use std::{collections::HashMap, io::Cursor, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use gpui::RenderImage;
use image::{Frame, ImageFormat, ImageReader, Limits};

pub(super) const MAX_APC_BYTES: usize = 8192;
const MAX_UPLOAD_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGES: usize = 64;
const MAX_PLACEMENTS: usize = 128;

#[derive(Clone)]
pub(super) struct ImagePlacement {
    pub(super) image: Arc<RenderImage>,
    pub(super) row: usize,
    pub(super) col: usize,
    pub(super) rows: u16,
    pub(super) cols: u16,
    pub(super) z: i32,
}

struct StoredPlacement {
    id: u32,
    placement_id: u32,
    alternate_screen: bool,
    placement: ImagePlacement,
}

#[derive(Clone, Copy, Default)]
struct Parameters {
    action: Option<u8>,
    medium: Option<u8>,
    format: Option<u16>,
    delete: Option<u8>,
    quiet: Option<u8>,
    more: bool,
    id: u32,
    placement_id: u32,
    rows: u16,
    cols: u16,
    z: i32,
}

impl Parameters {
    fn parse(header: &str) -> Option<Self> {
        let mut parameters = Self::default();
        for field in header.split(',').filter(|field| !field.is_empty()) {
            let (key, value) = field.split_once('=')?;
            let one_byte = || match value.as_bytes() {
                [byte] => Some(*byte),
                _ => None,
            };
            match key {
                "a" => parameters.action = Some(one_byte()?),
                "t" => parameters.medium = Some(one_byte()?),
                "d" => parameters.delete = Some(one_byte()?),
                "f" => parameters.format = Some(value.parse().ok()?),
                "q" => parameters.quiet = Some(value.parse().ok()?),
                "m" => {
                    parameters.more = match one_byte()? {
                        b'0' => false,
                        b'1' => true,
                        _ => return None,
                    }
                }
                "i" => parameters.id = value.parse().ok()?,
                "p" => parameters.placement_id = value.parse().ok()?,
                "r" => parameters.rows = value.parse().ok()?,
                "c" => parameters.cols = value.parse().ok()?,
                "z" => parameters.z = value.parse().ok()?,
                _ => {}
            }
        }
        Some(parameters)
    }

    fn reply(&self, result: Result<(), &str>) -> Option<String> {
        let quiet = self.quiet.unwrap_or(0);
        if self.id == 0 || quiet >= 2 || (quiet == 1 && result.is_ok()) {
            return None;
        }
        let placement = if self.placement_id > 0 {
            format!(",p={}", self.placement_id)
        } else {
            String::new()
        };
        Some(format!(
            "\x1b_Gi={}{placement};{}\x1b\\",
            self.id,
            result.err().unwrap_or("OK")
        ))
    }
}

struct Upload {
    parameters: Parameters,
    encoded: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Graphics {
    upload: Option<Upload>,
    images: HashMap<u32, Arc<RenderImage>>,
    placements: Vec<StoredPlacement>,
    retired: Vec<Arc<RenderImage>>,
}

impl Graphics {
    pub(super) fn advance(
        &mut self,
        bytes: &[u8],
        cursor: (usize, usize),
        alternate_screen: bool,
    ) -> Option<String> {
        let command = std::str::from_utf8(bytes).ok()?;
        let (header, data) = command.split_once(';').unwrap_or((command, ""));
        let parameters = Parameters::parse(header)?;
        let action = parameters.action.unwrap_or(b't');
        match action {
            b'd' => {
                self.upload = None;
                self.delete(&parameters, alternate_screen);
                return None;
            }
            b'p' => {
                let result = self.place(&parameters, cursor, alternate_screen);
                return parameters.reply(result);
            }
            b'q' => {
                let result = match parameters.medium.unwrap_or(b'd') {
                    b'd' => Ok(()),
                    _ => Err("EINVAL: unsupported transmission medium"),
                };
                return parameters.reply(result);
            }
            b't' | b'T' => {}
            _ => return parameters.reply(Err("EINVAL: unsupported graphics action")),
        }

        // Continuations normally carry only m (and optionally q).
        let mut upload = if parameters.action.is_none()
            && parameters.format.is_none()
            && parameters.medium.is_none()
            && parameters.id == 0
        {
            self.upload.take().unwrap_or_else(|| Upload {
                parameters: Parameters::default(),
                encoded: Vec::new(),
            })
        } else {
            self.upload = None;
            Upload {
                parameters,
                encoded: Vec::new(),
            }
        };
        if let Some(quiet) = parameters.quiet {
            upload.parameters.quiet = Some(quiet);
        }
        if upload.parameters.medium.unwrap_or(b'd') != b'd' || upload.parameters.format != Some(100)
        {
            return upload
                .parameters
                .reply(Err("EINVAL: expected direct PNG data"));
        }
        if upload.encoded.len() + data.len() > MAX_UPLOAD_BYTES {
            return upload
                .parameters
                .reply(Err("ENOSPC: image upload exceeds limit"));
        }
        upload.encoded.extend_from_slice(data.as_bytes());
        if parameters.more {
            self.upload = Some(upload);
            return None;
        }
        let result = self.finish_upload(&upload, cursor, alternate_screen);
        upload.parameters.reply(result)
    }

    fn finish_upload(
        &mut self,
        upload: &Upload,
        cursor: (usize, usize),
        alternate_screen: bool,
    ) -> Result<(), &'static str> {
        let parameters = &upload.parameters;
        let image = decode_png(&upload.encoded).ok_or("EINVAL: invalid or oversized PNG")?;
        let incoming_bytes = image_bytes(&image);
        let replaced_bytes = self
            .images
            .get(&parameters.id)
            .map_or(0, |image| image_bytes(image));
        let mut cached_bytes = self
            .images
            .values()
            .map(|image| image_bytes(image))
            .sum::<usize>()
            - replaced_bytes;
        while cached_bytes + incoming_bytes > MAX_CACHED_BYTES
            || (self.images.len() >= MAX_IMAGES && !self.images.contains_key(&parameters.id))
        {
            let id = self
                .images
                .keys()
                .copied()
                .find(|id| {
                    *id != parameters.id
                        && self.placements.iter().all(|placement| placement.id != *id)
                })
                .ok_or("ENOSPC: image cache is full")?;
            if let Some(evicted) = self.images.remove(&id) {
                cached_bytes -= image_bytes(&evicted);
                self.retired.push(evicted);
            }
        }
        if let Some(previous) = self.images.insert(parameters.id, Arc::new(image)) {
            // Retransmitting an ID replaces the image and removes its old placements.
            self.placements
                .retain(|placement| placement.id != parameters.id);
            self.retired.push(previous);
        }
        if parameters.action == Some(b'T') {
            self.place(parameters, cursor, alternate_screen)?;
        }
        Ok(())
    }

    fn place(
        &mut self,
        parameters: &Parameters,
        (row, col): (usize, usize),
        alternate_screen: bool,
    ) -> Result<(), &'static str> {
        if parameters.rows == 0 || parameters.cols == 0 {
            return Err("EINVAL: placement needs a cell size");
        }
        let image = self
            .images
            .get(&parameters.id)
            .ok_or("ENOENT: unknown image ID")?;
        let replacement = self.placements.iter().position(|stored| {
            stored.alternate_screen == alternate_screen
                && stored.id == parameters.id
                && stored.placement_id == parameters.placement_id
        });
        if let Some(index) = replacement {
            self.placements.remove(index);
        } else if self.placements.len() >= MAX_PLACEMENTS {
            return Err("ENOSPC: too many image placements");
        }
        self.placements.push(StoredPlacement {
            id: parameters.id,
            placement_id: parameters.placement_id,
            alternate_screen,
            placement: ImagePlacement {
                image: Arc::clone(image),
                row,
                col,
                rows: parameters.rows,
                cols: parameters.cols,
                z: parameters.z,
            },
        });
        Ok(())
    }

    fn delete(&mut self, parameters: &Parameters, alternate_screen: bool) {
        let command = parameters.delete.unwrap_or(b'a');
        match command.to_ascii_lowercase() {
            b'a' => self
                .placements
                .retain(|placement| placement.alternate_screen != alternate_screen),
            b'i' => self.placements.retain(|placement| {
                placement.alternate_screen != alternate_screen
                    || placement.id != parameters.id
                    || (parameters.placement_id != 0
                        && placement.placement_id != parameters.placement_id)
            }),
            _ => return,
        }
        if command.is_ascii_uppercase() {
            self.images.retain(|&id, image| {
                let selected = command == b'A' || id == parameters.id;
                let keep = !selected || self.placements.iter().any(|placement| placement.id == id);
                if !keep {
                    self.retired.push(Arc::clone(image));
                }
                keep
            });
        }
    }

    pub(super) fn visible(&self, alternate_screen: bool) -> Vec<ImagePlacement> {
        let mut placements: Vec<_> = self
            .placements
            .iter()
            .filter(|stored| stored.alternate_screen == alternate_screen)
            .map(|stored| stored.placement.clone())
            .collect();
        placements.sort_by_key(|placement| placement.z);
        placements
    }

    pub(super) fn leave_alternate_screen(&mut self) {
        self.placements
            .retain(|placement| !placement.alternate_screen);
        self.upload = None;
    }

    pub(super) fn clear(&mut self) {
        self.upload = None;
        self.placements.clear();
        self.retired
            .extend(self.images.drain().map(|(_, image)| image));
    }

    pub(super) fn release_retired(&mut self, cx: &mut gpui::App) {
        if !self.retired.is_empty() {
            let retired = std::mem::take(&mut self.retired);
            // Defer until a window borrowed by the input handler is back in App.
            cx.defer(move |cx| {
                for image in retired {
                    cx.drop_image(image, None);
                }
            });
        }
    }
}

fn image_bytes(image: &RenderImage) -> usize {
    image.as_bytes(0).map_or(0, <[u8]>::len)
}

fn decode_png(encoded: &[u8]) -> Option<RenderImage> {
    let bytes = STANDARD.decode(encoded).ok()?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(MAX_IMAGE_BYTES as u64);
    reader.limits(limits);
    let mut pixels = reader.decode().ok()?.into_rgba8();
    if pixels.as_raw().len() > MAX_IMAGE_BYTES {
        return None;
    }
    // GPUI's sprite atlas expects BGRA pixels.
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(RenderImage::new([Frame::new(pixels)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png_base64() -> String {
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            1,
            1,
            image::Rgba([10, 20, 30, 255]),
        ))
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
        STANDARD.encode(png.into_inner())
    }

    #[test]
    fn queries_direct_medium_support() {
        let mut graphics = Graphics::default();
        let reply = graphics.advance(b"a=q,t=d,i=42", (0, 0), false);
        assert_eq!(reply.as_deref(), Some("\x1b_Gi=42;OK\x1b\\"));

        let reply_unsupported = graphics.advance(b"a=q,t=f,i=43", (0, 0), false);
        assert_eq!(
            reply_unsupported.as_deref(),
            Some("\x1b_Gi=43;EINVAL: unsupported transmission medium\x1b\\")
        );
    }

    #[test]
    fn replaces_existing_image_and_purges_old_placements() {
        let mut graphics = Graphics::default();
        let data = sample_png_base64();
        let cmd = format!("a=T,f=100,t=d,i=1,q=2,r=2,c=2;{data}");
        let reply = graphics.advance(cmd.as_bytes(), (1, 1), false);
        assert!(reply.is_none());
        assert_eq!(graphics.visible(false).len(), 1);

        // Transmitting same id replaces it and clears old placement
        let cmd_upload_only = format!("a=t,f=100,t=d,i=1,q=2;{data}");
        graphics.advance(cmd_upload_only.as_bytes(), (0, 0), false);
        assert!(graphics.visible(false).is_empty());
    }

    #[test]
    fn respects_quiet_modes_in_replies() {
        let mut graphics = Graphics::default();
        // q=1: quiet on success, reports on failure
        let reply_ok = graphics.advance(b"a=q,t=d,i=1,q=1", (0, 0), false);
        assert!(reply_ok.is_none());
        let reply_err = graphics.advance(b"a=q,t=f,i=1,q=1", (0, 0), false);
        assert!(reply_err.is_some());

        // q=2: always quiet
        let reply_err_quiet = graphics.advance(b"a=q,t=f,i=1,q=2", (0, 0), false);
        assert!(reply_err_quiet.is_none());
    }
}
