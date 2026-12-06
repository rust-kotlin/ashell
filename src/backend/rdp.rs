use std::{
    collections::{HashMap, VecDeque},
    fmt,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use ironrdp_cliprdr::{
    CliprdrClient, MAX_LOCKED_FILE_LISTS,
    backend::{ClipboardMessage, CliprdrBackend},
    pdu::{
        ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
        FileContentsFlags, FileContentsRequest, FileContentsResponse, FileDescriptor,
        FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
    },
};
use ironrdp_connector::{
    BitmapConfig, ClientConnector, Config, ConnectionOutcome, ConnectorError, ConnectorErrorKind,
    ConnectorResult, Credentials, DesktopSize, ServerName,
    connection_activation::{ConnectionActivationFactory, ConnectionActivationState},
    sspi::generator::NetworkRequest,
};
use ironrdp_core::{WriteBuf, impl_as_any};
use ironrdp_displaycontrol::{
    client::DisplayControlClient,
    pdu::{DisplayControlCapabilities, MonitorLayoutEntry},
};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{Database as InputDatabase, MousePosition, Operation, Scancode};
use ironrdp_pdu::{
    gcc::{ConnectionType, KeyboardType},
    rdp::{
        capability_sets::{
            BitmapCodecs, MajorPlatformType, RailSupportLevel, client_codecs_capabilities,
        },
        client_info::{PerformanceFlags, TimezoneInfo},
    },
};
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput, image::DecodedImage};
use ironrdp_tokio::{
    FramedWrite as _, NetworkClient, TokioFramed, connect_begin, connect_finalize,
    mark_as_upgraded, single_sequence_step, split_tokio_framed, unsplit_tokio_framed,
};
use rust_i18n::t;
use tokio::{
    io::AsyncWriteExt as _,
    sync::mpsc,
    time::{Instant, MissedTickBehavior},
};
use x509_cert::der::Decode as _;

use crate::{
    backend::rdp_clipboard::{
        ClipboardSignature, LOCAL_PNG_FORMAT_ID, LocalClipboardFileEntry, MAX_CLIPBOARD_TEXT_BYTES,
        RemoteClipboardStaging, RemoteDownloadStep, RemoteFileDownload, build_local_file_list,
        canonicalize_clipboard_paths, cf_dib_to_png, gpui_image_to_png, png_to_cf_dib,
        read_local_file_range, sha256_bytes, validate_remote_png,
    },
    session::{
        config::{
            ProxyStream, Session, connect_proxy, format_host_port_authority, normalize_host_literal,
        },
        known_hosts::{HostKeyCheckOutcome, RdpCertCheckContext, RdpCertVerifier},
    },
    terminal::{BackendEvent, BackendTx, GuardedBackendEventSender},
};

pub(crate) const DEFAULT_RDP_WIDTH: u32 = 1280;
pub(crate) const DEFAULT_RDP_HEIGHT: u32 = 800;
const MAX_RDP_WIDTH: u32 = 3840;
const MAX_RDP_HEIGHT: u32 = 2160;
const FRAME_COALESCE_INTERVAL: Duration = Duration::from_millis(16);
const RESIZE_DEBOUNCE_DURATION: Duration = Duration::from_millis(250);
const CLIPRDR_TIMEOUT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct RdpFrameImage(pub Arc<RenderImage>);

impl fmt::Debug for RdpFrameImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RdpFrameImage")
            .field("id", &self.0.id)
            .finish()
    }
}

#[derive(Debug)]
pub enum RdpCommand {
    Input(Vec<Operation>),
    ReleaseAllInput,
    Resize {
        width: u32,
        height: u32,
        scale_factor: u32,
    },
    SetClipboardText(String),
    SetClipboardImage {
        format: gpui::ImageFormat,
        bytes: Vec<u8>,
    },
    SetClipboardFiles(Vec<PathBuf>),
    Close,
}

pub struct RdpLaunchOptions {
    pub tab_id: String,
    pub session: Session,
    pub initial_width: u32,
    pub initial_height: u32,
    pub scale_factor: u32,
    pub cert_verifier: RdpCertVerifier,
    pub events: GuardedBackendEventSender,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RdpModifierState {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub platform: bool,
}

pub fn spawn_rdp_session(options: RdpLaunchOptions) -> BackendTx {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let tab_id = options.tab_id.clone();
    let events = options.events.clone();
    let err_tab_id = tab_id.clone();
    let err_events = events.clone();

    let spawn_result = std::thread::Builder::new()
        .name(format!("ashell-rdp-{}", &tab_id[..tab_id.len().min(8)]))
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    tracing::error!("[rdp:{tab_id}] failed to create tokio runtime: {err:#}");
                    let _ = events.send(BackendEvent::Closed {
                        tab_id,
                        reason: format!("failed to start RDP runtime: {err}"),
                    });
                    return;
                }
            };

            let local_set = tokio::task::LocalSet::new();
            local_set.block_on(&runtime, async move {
                if let Err(err) = run_rdp_session(options, cmd_rx).await {
                    tracing::error!("[rdp:{tab_id}] session terminated with error: {err:#}");
                    let _ = events.send(BackendEvent::Closed {
                        tab_id,
                        reason: format!("{err:#}"),
                    });
                }
            });
        });

    if let Err(err) = spawn_result {
        tracing::error!("[rdp:{err_tab_id}] failed to spawn RDP worker thread: {err:#}");
        let _ = err_events.send(BackendEvent::Closed {
            tab_id: err_tab_id,
            reason: format!("failed to start RDP worker thread: {err}"),
        });
    }

    BackendTx::Rdp(cmd_tx)
}

/// Normalize requested RDP desktop dimensions to protocol-valid bounds
/// (200..=3840 x 200..=2160, with even width per MS-RDPEDISP 2.2.2.2.1).
pub(crate) fn adjust_rdp_display_size(width: u32, height: u32) -> (u16, u16) {
    let raw_w = if width == 0 { DEFAULT_RDP_WIDTH } else { width };
    let raw_h = if height == 0 {
        DEFAULT_RDP_HEIGHT
    } else {
        height
    };
    let (w, h) = MonitorLayoutEntry::adjust_display_size(
        raw_w.min(MAX_RDP_WIDTH),
        raw_h.min(MAX_RDP_HEIGHT),
    );
    (w as u16, h as u16)
}

/// Compute `Contain` letterbox rectangle `(offset_x, offset_y, draw_w, draw_h)`
/// inside `(container_w, container_h)` for a remote desktop of `(image_w, image_h)`.
pub(crate) fn contain_fit_rect(
    container_w: f32,
    container_h: f32,
    image_w: u32,
    image_h: u32,
) -> Option<(f32, f32, f32, f32)> {
    if container_w <= 0.0 || container_h <= 0.0 || image_w == 0 || image_h == 0 {
        return None;
    }
    let img_w = image_w as f32;
    let img_h = image_h as f32;
    let scale = (container_w / img_w).min(container_h / img_h);
    let draw_w = img_w * scale;
    let draw_h = img_h * scale;
    let offset_x = (container_w - draw_w) * 0.5;
    let offset_y = (container_h - draw_h) * 0.5;
    Some((offset_x, offset_y, draw_w, draw_h))
}

/// Map pane-local pointer coordinates `(local_x, local_y)` onto RDP desktop coordinates
/// using the exact same `Contain` letterbox math as rendering.
pub(crate) fn map_pointer_to_rdp(
    local_x: f32,
    local_y: f32,
    container_w: f32,
    container_h: f32,
    image_w: u32,
    image_h: u32,
) -> Option<MousePosition> {
    let (offset_x, offset_y, draw_w, draw_h) =
        contain_fit_rect(container_w, container_h, image_w, image_h)?;
    if draw_w <= 0.0 || draw_h <= 0.0 {
        return None;
    }
    let norm_x = ((local_x - offset_x) / draw_w).clamp(0.0, 1.0);
    let norm_y = ((local_y - offset_y) / draw_h).clamp(0.0, 1.0);
    let max_x = image_w.saturating_sub(1);
    let max_y = image_h.saturating_sub(1);
    let x = (norm_x * max_x as f32).round().clamp(0.0, max_x as f32) as u16;
    let y = (norm_y * max_y as f32).round().clamp(0.0, max_y as f32) as u16;
    Some(MousePosition { x, y })
}

pub(crate) fn parse_rdp_credentials(domain: &str, user: &str) -> (Option<String>, String) {
    let domain_trimmed = domain.trim();
    let user_trimmed = user.trim();
    if !domain_trimmed.is_empty() {
        return (Some(domain_trimmed.to_string()), user_trimmed.to_string());
    }
    if let Some((inline_domain, inline_user)) = user_trimmed.split_once('\\') {
        let d = inline_domain.trim();
        let u = inline_user.trim();
        if !d.is_empty() && !u.is_empty() {
            return (Some(d.to_string()), u.to_string());
        }
    }
    (None, user_trimmed.to_string())
}

pub(crate) fn diff_modifier_operations(
    prev: &mut RdpModifierState,
    next: RdpModifierState,
) -> Vec<Operation> {
    let mut ops = Vec::new();
    let pairs = [
        (prev.shift, next.shift, Scancode::from_u16(0x002A)),
        (prev.control, next.control, Scancode::from_u16(0x001D)),
        (prev.alt, next.alt, Scancode::from_u16(0x0038)),
        (prev.platform, next.platform, Scancode::from_u16(0xE05B)),
    ];
    for (was, is, scancode) in pairs {
        if !was && is {
            ops.push(Operation::KeyPressed(scancode));
        } else if was && !is {
            ops.push(Operation::KeyReleased(scancode));
        }
    }
    *prev = next;
    ops
}

/// Map a GPUI key identifier to its AT Set 1 RDP scancode (with 0xE0 extended prefix when required).
pub(crate) fn keystroke_to_rdp_scancode(key: &str) -> Option<Scancode> {
    let code: u16 = match key.to_ascii_lowercase().as_str() {
        "escape" | "esc" => 0x0001,
        "1" | "!" => 0x0002,
        "2" | "@" => 0x0003,
        "3" | "#" => 0x0004,
        "4" | "$" => 0x0005,
        "5" | "%" => 0x0006,
        "6" | "^" => 0x0007,
        "7" | "&" => 0x0008,
        "8" | "*" => 0x0009,
        "9" | "(" => 0x000A,
        "0" | ")" => 0x000B,
        "-" | "_" => 0x000C,
        "=" | "+" => 0x000D,
        "backspace" => 0x000E,
        "tab" => 0x000F,
        "q" => 0x0010,
        "w" => 0x0011,
        "e" => 0x0012,
        "r" => 0x0013,
        "t" => 0x0014,
        "y" => 0x0015,
        "u" => 0x0016,
        "i" => 0x0017,
        "o" => 0x0018,
        "p" => 0x0019,
        "[" | "{" => 0x001A,
        "]" | "}" => 0x001B,
        "enter" | "return" => 0x001C,
        "control" | "ctrl" | "controlleft" => 0x001D,
        "a" => 0x001E,
        "s" => 0x001F,
        "d" => 0x0020,
        "f" => 0x0021,
        "g" => 0x0022,
        "h" => 0x0023,
        "j" => 0x0024,
        "k" => 0x0025,
        "l" => 0x0026,
        ";" | ":" => 0x0027,
        "'" | "\"" => 0x0028,
        "`" | "~" => 0x0029,
        "shift" | "shiftleft" => 0x002A,
        "\\" | "|" => 0x002B,
        "z" => 0x002C,
        "x" => 0x002D,
        "c" => 0x002E,
        "v" => 0x002F,
        "b" => 0x0030,
        "n" => 0x0031,
        "m" => 0x0032,
        "," | "<" => 0x0033,
        "." | ">" => 0x0034,
        "/" | "?" => 0x0035,
        "shiftright" => 0x0036,
        "alt" | "option" | "altleft" => 0x0038,
        "space" | " " => 0x0039,
        "capslock" => 0x003A,
        "f1" => 0x003B,
        "f2" => 0x003C,
        "f3" => 0x003D,
        "f4" => 0x003E,
        "f5" => 0x003F,
        "f6" => 0x0040,
        "f7" => 0x0041,
        "f8" => 0x0042,
        "f9" => 0x0043,
        "f10" => 0x0044,
        "numlock" => 0x0045,
        "scrolllock" => 0x0046,
        "f11" => 0x0057,
        "f12" => 0x0058,
        // Extended keys (0xE0 prefix)
        "controlright" => 0xE01D,
        "printscreen" => 0xE037,
        "altright" => 0xE038,
        "home" => 0xE047,
        "up" | "arrowup" => 0xE048,
        "pageup" => 0xE049,
        "left" | "arrowleft" => 0xE04B,
        "right" | "arrowright" => 0xE04D,
        "end" => 0xE04F,
        "down" | "arrowdown" => 0xE050,
        "pagedown" => 0xE051,
        "insert" => 0xE052,
        "delete" | "del" => 0xE053,
        "meta" | "super" | "platform" | "cmd" | "win" | "metaleft" => 0xE05B,
        "metaright" => 0xE05C,
        "contextmenu" | "menu" => 0xE05D,
        _ => return None,
    };
    Some(Scancode::from_u16(code))
}

pub(crate) fn key_down_to_rdp_operations(
    key: &str,
    key_char: Option<&str>,
    has_non_shift_modifier: bool,
) -> Vec<Operation> {
    if !has_non_shift_modifier
        && let Some(text) = key_char
        && !text.is_empty()
        && !text.is_ascii()
    {
        return unicode_text_to_rdp_operations(text);
    }

    if let Some(scancode) = keystroke_to_rdp_scancode(key) {
        return vec![Operation::KeyPressed(scancode)];
    }

    if !has_non_shift_modifier
        && let Some(text) = key_char
        && !text.is_empty()
    {
        return unicode_text_to_rdp_operations(text);
    }

    Vec::new()
}

pub(crate) fn key_up_to_rdp_operations(key: &str) -> Vec<Operation> {
    keystroke_to_rdp_scancode(key)
        .map(|scancode| vec![Operation::KeyReleased(scancode)])
        .unwrap_or_default()
}

pub(crate) fn unicode_text_to_rdp_operations(text: &str) -> Vec<Operation> {
    let mut ops = Vec::with_capacity(text.chars().count() * 2);
    for ch in text.chars() {
        match ch {
            '\r' => {}
            '\n' => {
                let enter = Scancode::from_u16(0x001C);
                ops.push(Operation::KeyPressed(enter));
                ops.push(Operation::KeyReleased(enter));
            }
            '\t' => {
                let tab = Scancode::from_u16(0x000F);
                ops.push(Operation::KeyPressed(tab));
                ops.push(Operation::KeyReleased(tab));
            }
            c if !c.is_control() => {
                ops.push(Operation::UnicodeKeyPressed(c));
                ops.push(Operation::UnicodeKeyReleased(c));
            }
            _ => {}
        }
    }
    ops
}

pub(crate) fn normalize_crlf_for_windows(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

pub(crate) fn normalize_lf_for_host(text: &str) -> String {
    let trimmed = text.trim_end_matches('\0');
    #[cfg(target_os = "windows")]
    {
        trimmed.to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        trimmed.replace("\r\n", "\n")
    }
}

struct NoopNetworkClient;

impl NetworkClient for NoopNetworkClient {
    async fn send(&mut self, _network_request: &NetworkRequest) -> ConnectorResult<Vec<u8>> {
        Err(ConnectorError::new("CredSSP", ConnectorErrorKind::General))
    }
}

#[derive(Debug, Clone, Default)]
enum LocalClipboardContent {
    #[default]
    None,
    Text(String),
    Image {
        png_bytes: Vec<u8>,
    },
    Files {
        descriptors: Vec<FileDescriptor>,
        entries: Vec<LocalClipboardFileEntry>,
    },
}

#[derive(Debug, Default)]
struct LocalClipboardState {
    content: LocalClipboardContent,
    locked_files: HashMap<u32, Vec<LocalClipboardFileEntry>>,
    last_remote_sig: Option<ClipboardSignature>,
    pending_file_advertise: bool,
    fileclip_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingRemotePaste {
    Text(ClipboardFormatId),
    Png,
    Dib,
    FileList,
}

enum PreparedLocalClipboard {
    Image {
        generation: u64,
        png_bytes: Vec<u8>,
    },
    Files {
        generation: u64,
        descriptors: Vec<FileDescriptor>,
        entries: Vec<LocalClipboardFileEntry>,
    },
}

fn local_image_formats() -> Vec<ClipboardFormat> {
    vec![
        ClipboardFormat::new(LOCAL_PNG_FORMAT_ID).with_name(ClipboardFormatName::new_static("PNG")),
        ClipboardFormat::new(ClipboardFormatId::CF_DIB),
    ]
}

fn select_remote_clipboard_format(
    available_formats: &[ClipboardFormat],
    fileclip_enabled: bool,
) -> Option<(ClipboardFormatId, PendingRemotePaste)> {
    if fileclip_enabled
        && let Some(file_fmt) = available_formats.iter().find(|fmt| {
            fmt.name
                .as_ref()
                .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
        })
    {
        return Some((file_fmt.id, PendingRemotePaste::FileList));
    }

    if available_formats
        .iter()
        .any(|fmt| fmt.id == ClipboardFormatId::CF_UNICODETEXT)
    {
        return Some((
            ClipboardFormatId::CF_UNICODETEXT,
            PendingRemotePaste::Text(ClipboardFormatId::CF_UNICODETEXT),
        ));
    }
    if available_formats
        .iter()
        .any(|fmt| fmt.id == ClipboardFormatId::CF_TEXT)
    {
        return Some((
            ClipboardFormatId::CF_TEXT,
            PendingRemotePaste::Text(ClipboardFormatId::CF_TEXT),
        ));
    }

    if let Some(png_fmt) = available_formats.iter().find(|fmt| {
        fmt.name.as_ref().is_some_and(|n| {
            let name = n.value();
            name.eq_ignore_ascii_case("PNG") || name.eq_ignore_ascii_case("image/png")
        })
    }) {
        return Some((png_fmt.id, PendingRemotePaste::Png));
    }
    if available_formats
        .iter()
        .any(|fmt| fmt.id == ClipboardFormatId::CF_DIBV5)
    {
        return Some((ClipboardFormatId::CF_DIBV5, PendingRemotePaste::Dib));
    }
    if available_formats
        .iter()
        .any(|fmt| fmt.id == ClipboardFormatId::CF_DIB)
    {
        return Some((ClipboardFormatId::CF_DIB, PendingRemotePaste::Dib));
    }

    None
}

#[derive(Debug)]
struct AshellCliprdrBackend {
    tab_id: String,
    runtime_handle: tokio::runtime::Handle,
    clip_tx: mpsc::UnboundedSender<ClipboardMessage>,
    events: GuardedBackendEventSender,
    local_state: Arc<Mutex<LocalClipboardState>>,
    pending_pastes: VecDeque<PendingRemotePaste>,
    staging: RemoteClipboardStaging,
    active_download: Option<RemoteFileDownload>,
    next_stream_id: u32,
}

impl_as_any!(AshellCliprdrBackend);

impl AshellCliprdrBackend {
    fn new(
        tab_id: String,
        runtime_handle: tokio::runtime::Handle,
        clip_tx: mpsc::UnboundedSender<ClipboardMessage>,
        events: GuardedBackendEventSender,
        local_state: Arc<Mutex<LocalClipboardState>>,
    ) -> Self {
        let staging = RemoteClipboardStaging::new(&tab_id);
        Self {
            tab_id,
            runtime_handle,
            clip_tx,
            events,
            local_state,
            pending_pastes: VecDeque::new(),
            staging,
            active_download: None,
            next_stream_id: 1,
        }
    }

    fn send_clipboard_notice(&self, text: String) {
        let _ = self.events.send(BackendEvent::RdpClipboardNotice {
            tab_id: self.tab_id.clone(),
            text,
        });
    }

    fn handle_download_step(&mut self, step: RemoteDownloadStep) {
        match step {
            RemoteDownloadStep::NeedRequest { request, progress } => {
                if let Some((current, total)) = progress {
                    self.send_clipboard_notice(
                        t!(
                            "rdp_clipboard_receiving_files",
                            current = current,
                            total = total
                        )
                        .to_string(),
                    );
                }
                let _ = self
                    .clip_tx
                    .send(ClipboardMessage::SendFileContentsRequest(request));
            }
            RemoteDownloadStep::Completed {
                staging_dir,
                top_level_paths,
                file_count,
                total_bytes,
            } => {
                tracing::debug!(
                    "[rdp:{}] staged {file_count} remote clipboard file(s) ({total_bytes} bytes)",
                    self.tab_id
                );
                self.staging.retain_completed_dir(staging_dir);
                let canonical = canonicalize_clipboard_paths(&top_level_paths);
                self.local_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .last_remote_sig = Some(ClipboardSignature::Files(canonical));
                let _ = self.events.send(BackendEvent::RdpClipboardFiles {
                    tab_id: self.tab_id.clone(),
                    paths: top_level_paths,
                    file_count,
                });
            }
            RemoteDownloadStep::Failed(err) => {
                tracing::warn!(
                    "[rdp:{}] remote clipboard file transfer failed: {err}",
                    self.tab_id
                );
                self.send_clipboard_notice(
                    t!("rdp_clipboard_files_failed", error = err).to_string(),
                );
            }
        }
    }
}

impl CliprdrBackend for AshellCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        ".ashell-cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        tracing::debug!("[rdp:{}] clipboard channel ready", self.tab_id);
        let maybe_files = {
            let mut state = self.local_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.pending_file_advertise && state.fileclip_enabled {
                state.pending_file_advertise = false;
                if let LocalClipboardContent::Files { descriptors, .. } = &state.content {
                    Some(descriptors.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(descriptors) = maybe_files
            && !descriptors.is_empty()
        {
            let _ = self
                .clip_tx
                .send(ClipboardMessage::SendInitiateFileCopy(descriptors));
        }
    }

    fn on_request_format_list(&mut self) {
        // During CLIPRDR Initialization, we must respond with `SendInitiateCopy` (file copies
        // require `Ready` state and are advertised in `on_ready()` right after).
        let formats = {
            let mut state = self.local_state.lock().unwrap_or_else(|e| e.into_inner());
            match &state.content {
                LocalClipboardContent::Text(text) if !text.is_empty() => {
                    vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
                }
                LocalClipboardContent::Image { .. } => local_image_formats(),
                LocalClipboardContent::Files { descriptors, .. } if !descriptors.is_empty() => {
                    state.pending_file_advertise = true;
                    Vec::new()
                }
                _ => Vec::new(),
            }
        };
        let _ = self
            .clip_tx
            .send(ClipboardMessage::SendInitiateCopy(formats));
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        let enabled =
            capabilities.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
        self.local_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fileclip_enabled = enabled;
        tracing::debug!(
            "[rdp:{}] negotiated clipboard capabilities: {capabilities:?}",
            self.tab_id
        );
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let fileclip_enabled = self
            .local_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fileclip_enabled;
        if let Some((format_id, kind)) =
            select_remote_clipboard_format(available_formats, fileclip_enabled)
        {
            self.pending_pastes.push_back(kind);
            let _ = self
                .clip_tx
                .send(ClipboardMessage::SendInitiatePaste(format_id));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let content = self
            .local_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .content
            .clone();

        match content {
            LocalClipboardContent::Text(text) if text.len() <= MAX_CLIPBOARD_TEXT_BYTES => {
                let win_text = normalize_crlf_for_windows(&text);
                let response = if request.format == ClipboardFormatId::CF_UNICODETEXT {
                    OwnedFormatDataResponse::new_unicode_string(&win_text)
                } else if request.format == ClipboardFormatId::CF_TEXT {
                    OwnedFormatDataResponse::new_string(&win_text)
                } else {
                    OwnedFormatDataResponse::new_error()
                };
                let _ = self
                    .clip_tx
                    .send(ClipboardMessage::SendFormatData(response));
            }
            LocalClipboardContent::Image { png_bytes } => {
                if request.format == LOCAL_PNG_FORMAT_ID {
                    let _ = self.clip_tx.send(ClipboardMessage::SendFormatData(
                        OwnedFormatDataResponse::new_data(png_bytes),
                    ));
                } else if request.format == ClipboardFormatId::CF_DIB {
                    let clip_tx = self.clip_tx.clone();
                    let tab_id = self.tab_id.clone();
                    self.runtime_handle.spawn_blocking(move || {
                        let response = match png_to_cf_dib(&png_bytes) {
                            Ok(dib) => OwnedFormatDataResponse::new_data(dib),
                            Err(err) => {
                                tracing::warn!(
                                    "[rdp:{tab_id}] failed to convert clipboard PNG to CF_DIB: {err:#}"
                                );
                                OwnedFormatDataResponse::new_error()
                            }
                        };
                        let _ = clip_tx.send(ClipboardMessage::SendFormatData(response));
                    });
                } else {
                    let _ = self.clip_tx.send(ClipboardMessage::SendFormatData(
                        OwnedFormatDataResponse::new_error(),
                    ));
                }
            }
            _ => {
                let _ = self.clip_tx.send(ClipboardMessage::SendFormatData(
                    OwnedFormatDataResponse::new_error(),
                ));
            }
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let kind = self
            .pending_pastes
            .pop_front()
            .unwrap_or(PendingRemotePaste::Text(ClipboardFormatId::CF_UNICODETEXT));
        if response.is_error() {
            return;
        }

        match kind {
            PendingRemotePaste::Text(format_id) => {
                if response.data().len() > MAX_CLIPBOARD_TEXT_BYTES {
                    return;
                }
                let decoded = if format_id == ClipboardFormatId::CF_TEXT {
                    response.to_string().ok()
                } else {
                    response
                        .to_unicode_string()
                        .ok()
                        .or_else(|| response.to_string().ok())
                };
                if let Some(raw_text) = decoded {
                    let text = normalize_lf_for_host(&raw_text);
                    self.local_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_remote_sig = Some(ClipboardSignature::Text(text.clone()));
                    let _ = self.events.send(BackendEvent::RdpClipboardText {
                        tab_id: self.tab_id.clone(),
                        text,
                    });
                }
            }
            PendingRemotePaste::Png | PendingRemotePaste::Dib => {
                let raw = response.data().to_vec();
                let is_png = kind == PendingRemotePaste::Png;
                let events = self.events.clone();
                let local_state = Arc::clone(&self.local_state);
                let tab_id = self.tab_id.clone();
                self.runtime_handle.spawn_blocking(move || {
                    let converted = if is_png {
                        validate_remote_png(&raw)
                    } else {
                        cf_dib_to_png(&raw)
                    };
                    match converted {
                        Ok(png_bytes) => {
                            let sig = ClipboardSignature::ImageHash(sha256_bytes(&png_bytes));
                            local_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .last_remote_sig = Some(sig);
                            let _ =
                                events.send(BackendEvent::RdpClipboardImage { tab_id, png_bytes });
                        }
                        Err(err) => {
                            tracing::warn!(
                                "[rdp:{tab_id}] failed to decode remote clipboard image: {err:#}"
                            );
                        }
                    }
                });
            }
            PendingRemotePaste::FileList => {
                tracing::warn!(
                    "[rdp:{}] remote file list metadata response could not be decoded",
                    self.tab_id
                );
            }
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        if matches!(
            self.pending_pastes.front(),
            Some(PendingRemotePaste::FileList)
        ) {
            self.pending_pastes.pop_front();
        }
        // Cancel any previous incomplete remote file download cleanly.
        self.active_download.take();

        let staging_dir = match self.staging.create_transfer_dir() {
            Ok(dir) => dir,
            Err(err) => {
                tracing::warn!(
                    "[rdp:{}] failed to create staging dir for remote clipboard files: {err:#}",
                    self.tab_id
                );
                self.send_clipboard_notice(
                    t!("rdp_clipboard_files_failed", error = err.to_string()).to_string(),
                );
                return;
            }
        };

        match RemoteFileDownload::start(staging_dir, files, clip_data_id, self.next_stream_id) {
            Ok((download_opt, step)) => {
                if let Some(dl) = &download_opt {
                    self.next_stream_id = dl.next_stream_id();
                }
                self.active_download = download_opt;
                self.handle_download_step(step);
            }
            Err(err) => {
                tracing::warn!(
                    "[rdp:{}] skipping remote clipboard file transfer: {err:#}",
                    self.tab_id
                );
                self.send_clipboard_notice(
                    t!("rdp_clipboard_files_failed", error = err.to_string()).to_string(),
                );
            }
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let entry = {
            let state = self.local_state.lock().unwrap_or_else(|e| e.into_inner());
            let Ok(idx) = usize::try_from(request.index) else {
                let _ = self
                    .clip_tx
                    .send(ClipboardMessage::SendFileContentsResponse(
                        FileContentsResponse::new_error(request.stream_id),
                    ));
                return;
            };
            let locked_entry = request
                .data_id
                .and_then(|id| state.locked_files.get(&id))
                .and_then(|list| list.get(idx))
                .cloned();
            locked_entry.or_else(|| match &state.content {
                LocalClipboardContent::Files { entries, .. } => entries.get(idx).cloned(),
                _ => None,
            })
        };

        let Some(entry) = entry else {
            let _ = self
                .clip_tx
                .send(ClipboardMessage::SendFileContentsResponse(
                    FileContentsResponse::new_error(request.stream_id),
                ));
            return;
        };
        if entry.is_dir {
            let _ = self
                .clip_tx
                .send(ClipboardMessage::SendFileContentsResponse(
                    FileContentsResponse::new_error(request.stream_id),
                ));
            return;
        }

        let clip_tx = self.clip_tx.clone();
        let tab_id = self.tab_id.clone();
        self.runtime_handle.spawn_blocking(move || {
            let response = if request.flags.contains(FileContentsFlags::SIZE) {
                let size = std::fs::metadata(&entry.path)
                    .map(|m| m.len())
                    .unwrap_or(entry.size);
                FileContentsResponse::new_size_response(request.stream_id, size)
            } else if request.flags.contains(FileContentsFlags::RANGE) {
                match read_local_file_range(&entry.path, request.position, request.requested_size) {
                    Ok(chunk) => FileContentsResponse::new_data_response(request.stream_id, chunk),
                    Err(err) => {
                        tracing::warn!(
                            "[rdp:{tab_id}] failed to read local clipboard file {}: {err:#}",
                            entry.path.display()
                        );
                        FileContentsResponse::new_error(request.stream_id)
                    }
                }
            } else {
                FileContentsResponse::new_error(request.stream_id)
            };
            let _ = clip_tx.send(ClipboardMessage::SendFileContentsResponse(response));
        });
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let Some(mut download) = self.active_download.take() else {
            return;
        };
        if download.active_stream_id() != Some(response.stream_id()) {
            self.active_download = Some(download);
            return;
        }
        let step = download.on_response(&response);
        self.next_stream_id = download.next_stream_id();
        if matches!(step, RemoteDownloadStep::NeedRequest { .. }) {
            self.active_download = Some(download);
        }
        self.handle_download_step(step);
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        let mut state = self.local_state.lock().unwrap_or_else(|e| e.into_inner());
        if state.locked_files.len() >= MAX_LOCKED_FILE_LISTS {
            return;
        }
        if let LocalClipboardContent::Files { entries, .. } = &state.content {
            let snapshot = entries.clone();
            state.locked_files.insert(data_id.0, snapshot);
        }
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        self.local_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .locked_files
            .remove(&data_id.0);
    }

    fn on_outgoing_locks_cleared(&mut self, clip_data_ids: &[LockDataId]) {
        if let Some(download) = &self.active_download
            && let Some(active_lock) = download.clip_data_id()
            && clip_data_ids.iter().any(|id| id.0 == active_lock)
        {
            self.active_download.take();
        }
    }
}

fn build_rdp_config(session: &Session, width: u16, height: u16, scale_factor: u32) -> Config {
    let (domain, username) = parse_rdp_credentials(&session.domain, &session.user);
    let codecs = client_codecs_capabilities(&[]).unwrap_or_else(|_| BitmapCodecs(Vec::new()));
    let platform = if cfg!(target_os = "macos") {
        MajorPlatformType::OSX
    } else if cfg!(target_os = "windows") {
        MajorPlatformType::WINDOWS
    } else {
        MajorPlatformType::UNIX
    };

    Config {
        desktop_size: DesktopSize { width, height },
        monitor_layout: None,
        desktop_scale_factor: MonitorLayoutEntry::adjust_desktop_scale_factor(scale_factor),
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username,
            password: session.password.clone(),
        },
        domain,
        client_build: 0,
        client_name: "ashell".to_string(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0x0000_0409,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: Some(BitmapConfig {
            lossy_compression: true,
            color_depth: 32,
            codecs,
        }),
        dig_product_id: String::new(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_string(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform,
        hardware_id: None,
        request_data: None,
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        performance_flags: PerformanceFlags::default(),
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
    }
}

fn snapshot_render_image(image: &DecodedImage) -> Option<RdpFrameImage> {
    let width = u32::from(image.width());
    let height = u32::from(image.height());
    if width == 0 || height == 0 {
        return None;
    }
    let mut bgra = image.data().to_vec();
    // Ensure all pixels are opaque: RDP 32-bit updates with ALLOW_SKIP_ALPHA and
    // unwritten regions can leave the 4th channel as 0x00.
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel[3] = 0xFF;
    }
    let buffer = RgbaImage::from_raw(width, height, bgra)?;
    Some(RdpFrameImage(Arc::new(RenderImage::new([Frame::new(
        buffer,
    )]))))
}

async fn wait_for_close_command(cmd_rx: &mut mpsc::UnboundedReceiver<RdpCommand>) {
    loop {
        match cmd_rx.recv().await {
            Some(RdpCommand::Close) | None => return,
            Some(_) => {}
        }
    }
}

fn send_status(events: &GuardedBackendEventSender, tab_id: &str, text: impl Into<String>) {
    let _ = events.send(BackendEvent::Status {
        tab_id: tab_id.to_string(),
        text: text.into(),
    });
}

async fn upgrade_rdp_tls_native(
    stream: Box<dyn ProxyStream>,
    tls_host: &str,
) -> Result<(
    tokio_native_tls::TlsStream<Box<dyn ProxyStream>>,
    Vec<u8>,
    x509_cert::Certificate,
)> {
    let connector = native_tls::TlsConnector::builder()
        // Allow TLS 1.0+ fallback for legacy Windows Server 2012 / 2008 R2 Schannel
        // while still negotiating TLS 1.2 whenever supported by the server.
        .min_protocol_version(Some(native_tls::Protocol::Tlsv10))
        // RDP hosts commonly present self-signed certificates; trust is enforced right
        // after the handshake (and before CredSSP/NLA) via SHA-256 fingerprint TOFU.
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .use_sni(false)
        .build()
        .context("build native TLS connector")?;

    let mut tls_stream = tokio_native_tls::TlsConnector::from(connector)
        .connect(tls_host, stream)
        .await
        .map_err(|err| anyhow!("RDP TLS handshake failed: {err}"))?;
    tls_stream
        .flush()
        .await
        .context("flush RDP TLS stream after handshake")?;

    let cert_der = tls_stream
        .get_ref()
        .peer_certificate()
        .context("read RDP server TLS certificate")?
        .ok_or_else(|| anyhow!("RDP server did not present a TLS certificate"))?
        .to_der()
        .context("encode RDP server TLS certificate as DER")?;
    let server_cert = x509_cert::Certificate::from_der(&cert_der)
        .context("parse RDP server X.509 certificate")?;

    Ok((tls_stream, cert_der, server_cert))
}

async fn run_rdp_session(
    options: RdpLaunchOptions,
    mut cmd_rx: mpsc::UnboundedReceiver<RdpCommand>,
) -> Result<()> {
    let RdpLaunchOptions {
        tab_id,
        session,
        initial_width,
        initial_height,
        scale_factor,
        cert_verifier,
        events,
    } = options;

    let (init_w, init_h) = adjust_rdp_display_size(initial_width, initial_height);
    let display_endpoint = format_host_port_authority(&session.host, session.port);
    send_status(
        &events,
        &tab_id,
        format!("{} ({display_endpoint})", t!("rdp_connecting")),
    );

    let tcp_stream = tokio::select! {
        res = connect_proxy(&session) => {
            res.with_context(|| format!("connect to {display_endpoint}"))?
        }
        _ = wait_for_close_command(&mut cmd_rx) => {
            return Ok(());
        }
    };

    let mut framed = TokioFramed::new(tcp_stream);
    let config = build_rdp_config(&session, init_w, init_h, scale_factor);

    let (dvc_ready_tx, mut dvc_ready_rx) = mpsc::unbounded_channel::<DisplayControlCapabilities>();
    let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<ClipboardMessage>();
    let (prep_clip_tx, mut prep_clip_rx) = mpsc::unbounded_channel::<PreparedLocalClipboard>();
    let local_clipboard_state: Arc<Mutex<LocalClipboardState>> =
        Arc::new(Mutex::new(LocalClipboardState::default()));
    let runtime_handle = tokio::runtime::Handle::current();

    let display_control = DisplayControlClient::new(move |caps| {
        let _ = dvc_ready_tx.send(caps);
        Ok(Vec::new())
    });
    let drdynvc = DrdynvcClient::new().with_dynamic_channel(display_control);
    let cliprdr_backend = AshellCliprdrBackend::new(
        tab_id.clone(),
        runtime_handle.clone(),
        clip_tx,
        events.clone(),
        Arc::clone(&local_clipboard_state),
    );
    let cliprdr = CliprdrClient::new(Box::new(cliprdr_backend));

    let client_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut connector = ClientConnector::new(config, client_addr)
        .with_static_channel(drdynvc)
        .with_static_channel(cliprdr);

    let should_upgrade = tokio::select! {
        res = connect_begin(&mut framed, &mut connector) => {
            res.map_err(|err| anyhow!("RDP negotiation failed: {}", err.report()))?
        }
        _ = wait_for_close_command(&mut cmd_rx) => {
            return Ok(());
        }
    };

    let (initial_stream, leftover) = framed.into_inner();
    let tls_host = normalize_host_literal(&session.host).to_string();

    let (tls_stream, cert_der, server_cert) = tokio::select! {
        res = upgrade_rdp_tls_native(initial_stream, &tls_host) => res?,
        _ = wait_for_close_command(&mut cmd_rx) => {
            return Ok(());
        }
    };

    // Enforce SHA-256 certificate TOFU verification immediately after the TLS handshake
    // and strictly before `connect_finalize` (CredSSP/NLA) sends any credentials.
    let cert_outcome = tokio::select! {
        outcome = cert_verifier.verify(
            RdpCertCheckContext {
                tab_id: &tab_id,
                session_name: &session.name,
                host: &session.host,
                port: session.port,
                cert_der: &cert_der,
                validation_error: "",
            },
            |request| events.send(BackendEvent::VerifyHostKey(request)).is_ok(),
        ) => outcome,
        _ = wait_for_close_command(&mut cmd_rx) => {
            return Ok(());
        }
    };
    if !matches!(
        cert_outcome,
        HostKeyCheckOutcome::Trusted | HostKeyCheckOutcome::ApprovedByUser
    ) {
        return Err(anyhow!("{}", t!("rdp_cert_rejected")));
    }

    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&server_cert)
        .ok_or_else(|| anyhow!("RDP server certificate does not expose a public key"))?
        .to_vec();

    let mut tls_framed: TokioFramed<tokio_native_tls::TlsStream<Box<dyn ProxyStream>>> =
        TokioFramed::new_with_leftover(tls_stream, leftover);
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut network_client = NoopNetworkClient;
    let server_name = ServerName::new(tls_host);

    let outcome = tokio::select! {
        res = connect_finalize(
            upgraded,
            connector,
            &mut tls_framed,
            &mut network_client,
            server_name,
            server_public_key,
            None,
        ) => {
            res.map_err(|err| anyhow!("RDP authentication/finalization failed: {}", err.report()))?
        }
        _ = wait_for_close_command(&mut cmd_rx) => {
            return Ok(());
        }
    };

    let connection_result = match outcome {
        ConnectionOutcome::Connected(result) => result,
        ConnectionOutcome::Redirected(redirection) => {
            return Err(anyhow!(
                "RDP server requested redirection to session {}",
                redirection.session_id
            ));
        }
    };

    let io_channel_id = connection_result.io_channel_id;
    let user_channel_id = connection_result.user_channel_id;
    let mut refresh_rect_support = connection_result.refresh_rect_support;
    let mut suppress_output_support = connection_result.suppress_output_support;
    let activation_factory = connection_result.activation_factory;
    let mut image = DecodedImage::new(
        PixelFormat::BgrA32,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );

    let mut active_stage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id,
        io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();
    active_stage.set_window_support_level(connection_result.window_support_level);

    let mut input_db = InputDatabase::new();
    let _ = events.send(BackendEvent::Connected {
        tab_id: tab_id.clone(),
    });
    send_status(&events, &tab_id, t!("rdp_connected").to_string());

    let (mut reader, mut writer) = split_tokio_framed(tls_framed);

    let mut frame_dirty = false;
    let mut frame_interval = tokio::time::interval(FRAME_COALESCE_INTERVAL);
    frame_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut clip_timeout_interval = tokio::time::interval(CLIPRDR_TIMEOUT_INTERVAL);
    clip_timeout_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut pending_resize: Option<(u16, u16, u32)> = None;
    let mut resize_deadline: Option<Instant> = None;
    let mut local_clipboard_gen: u64 = 0;

    let close_reason: String = loop {
        let resize_sleep = async {
            if let Some(deadline) = resize_deadline {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            read_result = reader.read_pdu() => {
                let (action, frame) = match read_result {
                    Ok(pair) => pair,
                    Err(err) => {
                        break format!("RDP connection closed: {err}");
                    }
                };
                let received_at = reader.last_read_at();
                let outputs = active_stage
                    .process(&mut image, action, &frame, received_at)
                    .map_err(|err| anyhow!("RDP session error: {}", err.report()))?;

                let mut should_reactivate = false;
                let mut terminate_reason: Option<String> = None;

                for output in outputs {
                    match output {
                        ActiveStageOutput::ResponseFrame(bytes) => {
                            if !bytes.is_empty() {
                                writer
                                    .write_all(&bytes)
                                    .await
                                    .context("write RDP response frame")?;
                            }
                        }
                        ActiveStageOutput::GraphicsUpdate(_) => {
                            frame_dirty = true;
                        }
                        ActiveStageOutput::DeactivateAll => {
                            should_reactivate = true;
                        }
                        ActiveStageOutput::Terminate(reason) => {
                            terminate_reason = Some(reason.description());
                        }
                        ActiveStageOutput::ServerRedirection(redirection) => {
                            terminate_reason = Some(format!(
                                "server requested redirection to session {}",
                                redirection.session_id
                            ));
                        }
                        ActiveStageOutput::PointerDefault
                        | ActiveStageOutput::PointerHidden
                        | ActiveStageOutput::PointerPosition { .. }
                        | ActiveStageOutput::PointerBitmap(_)
                        | ActiveStageOutput::MonitorLayout(_)
                        | ActiveStageOutput::WindowingOrders(_)
                        | ActiveStageOutput::WindowSurfaceUpdates(_)
                        | ActiveStageOutput::SaveSessionInfo { .. }
                        | ActiveStageOutput::SessionId(_)
                        | ActiveStageOutput::MultitransportRequest(_)
                        | ActiveStageOutput::AutoDetect(_)
                        | ActiveStageOutput::AutoReconnectCookie(_)
                        | ActiveStageOutput::LogonErrors(_)
                        | ActiveStageOutput::AutoReconnectFailed => {}
                    }
                }

                if active_stage.take_bitmap_recovery_request()
                    && let Ok(recovery_frames) = active_stage.request_full_redraw(
                        image.width(),
                        image.height(),
                        refresh_rect_support,
                        suppress_output_support,
                    )
                {
                    for recovery_frame in recovery_frames {
                        if !recovery_frame.is_empty() {
                            writer
                                .write_all(&recovery_frame)
                                .await
                                .context("write RDP recovery frame")?;
                        }
                    }
                }

                if let Some(reason) = terminate_reason {
                    break reason;
                }

                if should_reactivate {
                    let mut unified = unsplit_tokio_framed(reader, writer);
                    let reactivated = run_reactivation_sequence(
                        &mut unified,
                        &activation_factory,
                        &mut active_stage,
                        &mut image,
                    )
                    .await?;
                    refresh_rect_support = reactivated.refresh_rect_support;
                    suppress_output_support = reactivated.suppress_output_support;
                    frame_dirty = true;
                    (reader, writer) = split_tokio_framed(unified);
                }
            }

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(RdpCommand::Input(operations)) => {
                        let events_out = input_db.apply(operations);
                        if !events_out.is_empty() {
                            let stage_outputs = active_stage
                                .process_fastpath_input(&mut image, &events_out)
                                .map_err(|err| anyhow!("RDP input encode error: {}", err.report()))?;
                            write_stage_responses(&mut writer, stage_outputs).await?;
                        }
                    }
                    Some(RdpCommand::ReleaseAllInput) => {
                        let events_out = input_db.release_all();
                        if !events_out.is_empty() {
                            let stage_outputs = active_stage
                                .process_fastpath_input(&mut image, &events_out)
                                .map_err(|err| {
                                    anyhow!("RDP release-all encode error: {}", err.report())
                                })?;
                            write_stage_responses(&mut writer, stage_outputs).await?;
                        }
                    }
                    Some(RdpCommand::Resize {
                        width,
                        height,
                        scale_factor,
                    }) => {
                        let (adj_w, adj_h) = adjust_rdp_display_size(width, height);
                        let adj_scale = MonitorLayoutEntry::adjust_desktop_scale_factor(scale_factor);
                        if adj_w != image.width() || adj_h != image.height() {
                            pending_resize = Some((adj_w, adj_h, adj_scale));
                            resize_deadline = Some(Instant::now() + RESIZE_DEBOUNCE_DURATION);
                        } else {
                            pending_resize = None;
                            resize_deadline = None;
                        }
                    }
                    Some(RdpCommand::SetClipboardText(text)) => {
                        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                            continue;
                        }
                        let should_advertise = {
                            let mut state = local_clipboard_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            let unchanged = matches!(
                                &state.last_remote_sig,
                                Some(ClipboardSignature::Text(prev)) if prev == &text
                            ) || matches!(
                                &state.content,
                                LocalClipboardContent::Text(prev) if prev == &text
                            );
                            if unchanged {
                                false
                            } else {
                                state.pending_file_advertise = false;
                                state.content = LocalClipboardContent::Text(text);
                                true
                            }
                        };
                        if !should_advertise {
                            continue;
                        }
                        local_clipboard_gen = local_clipboard_gen.wrapping_add(1);
                        let svc_messages = active_stage
                            .get_svc_processor_mut::<CliprdrClient>()
                            .and_then(|cliprdr| {
                                if !cliprdr.is_ready() {
                                    return None;
                                }
                                cliprdr
                                    .initiate_copy(&[ClipboardFormat::new(
                                        ClipboardFormatId::CF_UNICODETEXT,
                                    )])
                                    .ok()
                            });
                        if let Some(messages) = svc_messages
                            && let Ok(encoded) = active_stage.process_svc_processor_messages(messages)
                            && !encoded.is_empty()
                        {
                            writer
                                .write_all(&encoded)
                                .await
                                .context("write RDP clipboard text advertise")?;
                        }
                    }
                    Some(RdpCommand::SetClipboardImage { format, bytes }) => {
                        let raw_hash = sha256_bytes(&bytes);
                        let matches_remote = local_clipboard_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .last_remote_sig
                            .as_ref()
                            == Some(&ClipboardSignature::ImageHash(raw_hash));
                        if matches_remote {
                            continue;
                        }
                        local_clipboard_gen = local_clipboard_gen.wrapping_add(1);
                        let generation = local_clipboard_gen;
                        let prep_tx = prep_clip_tx.clone();
                        let log_tab_id = tab_id.clone();
                        runtime_handle.spawn_blocking(move || match gpui_image_to_png(format, &bytes) {
                            Ok(png_bytes) => {
                                let _ = prep_tx.send(PreparedLocalClipboard::Image {
                                    generation,
                                    png_bytes,
                                });
                            }
                            Err(err) => {
                                tracing::debug!(
                                    "[rdp:{log_tab_id}] skipped local clipboard image: {err:#}"
                                );
                            }
                        });
                    }
                    Some(RdpCommand::SetClipboardFiles(paths)) => {
                        if paths.is_empty() {
                            continue;
                        }
                        let canonical = canonicalize_clipboard_paths(&paths);
                        let matches_remote = local_clipboard_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .last_remote_sig
                            .as_ref()
                            == Some(&ClipboardSignature::Files(canonical));
                        if matches_remote {
                            continue;
                        }
                        local_clipboard_gen = local_clipboard_gen.wrapping_add(1);
                        let generation = local_clipboard_gen;
                        let prep_tx = prep_clip_tx.clone();
                        runtime_handle.spawn_blocking(move || {
                            let (descriptors, entries) = build_local_file_list(&paths);
                            if !descriptors.is_empty() {
                                let _ = prep_tx.send(PreparedLocalClipboard::Files {
                                    generation,
                                    descriptors,
                                    entries,
                                });
                            }
                        });
                    }
                    Some(RdpCommand::Close) | None => {
                        if let Ok(outputs) = active_stage.graceful_shutdown() {
                            let _ = write_stage_responses(&mut writer, outputs).await;
                        }
                        break t!("rdp_session_closed").to_string();
                    }
                }
            }

            Some(prepared) = prep_clip_rx.recv() => {
                match prepared {
                    PreparedLocalClipboard::Image {
                        generation,
                        png_bytes,
                    } if generation == local_clipboard_gen => {
                        let png_hash = sha256_bytes(&png_bytes);
                        let should_advertise = {
                            let mut state = local_clipboard_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if state.last_remote_sig.as_ref()
                                == Some(&ClipboardSignature::ImageHash(png_hash))
                            {
                                false
                            } else {
                                state.pending_file_advertise = false;
                                state.content = LocalClipboardContent::Image { png_bytes };
                                true
                            }
                        };
                        if should_advertise {
                            let formats = local_image_formats();
                            let svc_messages = active_stage
                                .get_svc_processor_mut::<CliprdrClient>()
                                .and_then(|cliprdr| {
                                    if !cliprdr.is_ready() {
                                        return None;
                                    }
                                    cliprdr.initiate_copy(&formats).ok()
                                });
                            if let Some(messages) = svc_messages
                                && let Ok(encoded) =
                                    active_stage.process_svc_processor_messages(messages)
                                && !encoded.is_empty()
                            {
                                writer
                                    .write_all(&encoded)
                                    .await
                                    .context("write RDP clipboard image advertise")?;
                            }
                        }
                    }
                    PreparedLocalClipboard::Files {
                        generation,
                        descriptors,
                        entries,
                    } if generation == local_clipboard_gen => {
                        let is_ready = active_stage
                            .get_svc_processor_mut::<CliprdrClient>()
                            .is_some_and(|cliprdr| cliprdr.is_ready());
                        let fileclip_enabled = {
                            let mut state = local_clipboard_state
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            state.content = LocalClipboardContent::Files {
                                descriptors: descriptors.clone(),
                                entries,
                            };
                            if !is_ready {
                                state.pending_file_advertise = true;
                            }
                            state.fileclip_enabled
                        };
                        if is_ready && fileclip_enabled {
                            let svc_messages = active_stage
                                .get_svc_processor_mut::<CliprdrClient>()
                                .and_then(|cliprdr| cliprdr.initiate_file_copy(descriptors).ok());
                            if let Some(messages) = svc_messages
                                && let Ok(encoded) =
                                    active_stage.process_svc_processor_messages(messages)
                                && !encoded.is_empty()
                            {
                                writer
                                    .write_all(&encoded)
                                    .await
                                    .context("write RDP clipboard file advertise")?;
                            }
                        }
                    }
                    _ => {}
                }
            }

            Some(clip_msg) = clip_rx.recv() => {
                let svc_messages = match clip_msg {
                    ClipboardMessage::SendInitiateCopy(formats) => active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|cliprdr| cliprdr.initiate_copy(&formats).ok()),
                    ClipboardMessage::SendInitiateFileCopy(files) => active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|cliprdr| cliprdr.initiate_file_copy(files).ok()),
                    ClipboardMessage::SendFormatData(response) => active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|cliprdr| cliprdr.submit_format_data(response).ok()),
                    ClipboardMessage::SendInitiatePaste(format_id) => active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|cliprdr| cliprdr.initiate_paste(format_id).ok()),
                    ClipboardMessage::SendFileContentsRequest(request) => active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|cliprdr| cliprdr.request_file_contents(request).ok()),
                    ClipboardMessage::SendFileContentsResponse(response) => active_stage
                        .get_svc_processor_mut::<CliprdrClient>()
                        .and_then(|cliprdr| cliprdr.submit_file_contents(response).ok()),
                    ClipboardMessage::Error(_) => None,
                };
                if let Some(messages) = svc_messages
                    && let Ok(encoded) = active_stage.process_svc_processor_messages(messages)
                    && !encoded.is_empty()
                {
                    writer
                        .write_all(&encoded)
                        .await
                        .context("write RDP clipboard PDU")?;
                }
            }

            Some(_caps) = dvc_ready_rx.recv() => {
                if pending_resize.is_some() {
                    resize_deadline = Some(Instant::now());
                }
            }

            _ = resize_sleep, if resize_deadline.is_some() => {
                resize_deadline = None;
                if active_stage.display_control_ready() == Some(true)
                    && let Some((target_w, target_h, target_scale)) = pending_resize.take()
                    && (target_w != image.width() || target_h != image.height())
                    && let Some(Ok(encoded)) = active_stage.encode_resize(
                        u32::from(target_w),
                        u32::from(target_h),
                        Some(target_scale),
                        None,
                    )
                    && !encoded.is_empty()
                {
                    writer
                        .write_all(&encoded)
                        .await
                        .context("write RDP display resize PDU")?;
                }
            }

            _ = frame_interval.tick(), if frame_dirty => {
                frame_dirty = false;
                if let Some(render_image) = snapshot_render_image(&image) {
                    let _ = events.send(BackendEvent::RdpFrame {
                        tab_id: tab_id.clone(),
                        width: u32::from(image.width()),
                        height: u32::from(image.height()),
                        image: render_image,
                    });
                }
            }

            _ = clip_timeout_interval.tick() => {
                let svc_messages = active_stage
                    .get_svc_processor_mut::<CliprdrClient>()
                    .and_then(|cliprdr| cliprdr.drive_timeouts().ok());
                if let Some(messages) = svc_messages
                    && let Ok(encoded) = active_stage.process_svc_processor_messages(messages)
                    && !encoded.is_empty()
                {
                    writer
                        .write_all(&encoded)
                        .await
                        .context("write RDP clipboard timeout PDU")?;
                }
            }
        }
    };

    let _ = events.send(BackendEvent::Closed {
        tab_id,
        reason: close_reason,
    });
    Ok(())
}

struct ReactivatedCapabilities {
    refresh_rect_support: bool,
    suppress_output_support: bool,
}

async fn run_reactivation_sequence<S>(
    framed: &mut TokioFramed<S>,
    activation_factory: &ConnectionActivationFactory,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
) -> Result<ReactivatedCapabilities>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Sync + Unpin,
{
    let mut activation = activation_factory.create();
    let mut write_buf = WriteBuf::new();

    loop {
        single_sequence_step(framed, &mut activation, &mut write_buf)
            .await
            .map_err(|err| anyhow!("RDP reactivation step failed: {}", err.report()))?;

        match activation.connection_activation_state() {
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                refresh_rect_support,
                suppress_output_support,
                window_support_level,
                ..
            } => {
                if !active_stage.reactivate(
                    activation_factory.io_channel_id(),
                    activation_factory.user_channel_id(),
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                ) {
                    return Err(anyhow!(
                        "RDP reactivation rejected invalid static channel chunk size"
                    ));
                }
                active_stage.set_window_support_level(window_support_level);
                *image =
                    DecodedImage::new(PixelFormat::BgrA32, desktop_size.width, desktop_size.height);
                return Ok(ReactivatedCapabilities {
                    refresh_rect_support,
                    suppress_output_support,
                });
            }
            ConnectionActivationState::Redirected { redirection } => {
                return Err(anyhow!(
                    "RDP server redirected session {} during reactivation",
                    redirection.session_id
                ));
            }
            _ => {}
        }
    }
}

async fn write_stage_responses<S>(
    writer: &mut TokioFramed<S>,
    outputs: Vec<ActiveStageOutput>,
) -> Result<()>
where
    S: tokio::io::AsyncWrite + Send + Sync + Unpin,
{
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(bytes) = output
            && !bytes.is_empty()
        {
            writer
                .write_all(&bytes)
                .await
                .context("write RDP response frame")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjust_display_size_clamps_and_makes_width_even() {
        assert_eq!(adjust_rdp_display_size(0, 0), (1280, 800));
        assert_eq!(adjust_rdp_display_size(1281, 721), (1280, 721));
        assert_eq!(adjust_rdp_display_size(100, 100), (200, 200));
        assert_eq!(adjust_rdp_display_size(5000, 3000), (3840, 2160));
    }

    #[test]
    fn contain_fit_and_pointer_mapping_preserve_aspect_ratio() {
        // 16:9 desktop (1600x900) inside a 1600x1000 pane -> vertical letterboxing of 50px top/bottom
        let (ox, oy, dw, dh) = contain_fit_rect(1600.0, 1000.0, 1600, 900).unwrap();
        assert!((ox - 0.0).abs() < 0.01);
        assert!((oy - 50.0).abs() < 0.01);
        assert!((dw - 1600.0).abs() < 0.01);
        assert!((dh - 900.0).abs() < 0.01);

        let top_left = map_pointer_to_rdp(0.0, 50.0, 1600.0, 1000.0, 1600, 900).unwrap();
        assert_eq!(top_left, MousePosition { x: 0, y: 0 });

        let center = map_pointer_to_rdp(800.0, 500.0, 1600.0, 1000.0, 1600, 900).unwrap();
        assert_eq!(center, MousePosition { x: 800, y: 450 });

        // Clicking above the letterbox clamps cleanly to y=0
        let above = map_pointer_to_rdp(800.0, 10.0, 1600.0, 1000.0, 1600, 900).unwrap();
        assert_eq!(above, MousePosition { x: 800, y: 0 });

        let bottom_right = map_pointer_to_rdp(1600.0, 950.0, 1600.0, 1000.0, 1600, 900).unwrap();
        assert_eq!(bottom_right, MousePosition { x: 1599, y: 899 });
    }

    #[test]
    fn credentials_split_inline_domain_only_when_domain_field_empty() {
        assert_eq!(
            parse_rdp_credentials("CORP", "alice"),
            (Some("CORP".to_string()), "alice".to_string())
        );
        assert_eq!(
            parse_rdp_credentials("", r"CORP\alice"),
            (Some("CORP".to_string()), "alice".to_string())
        );
        assert_eq!(
            parse_rdp_credentials("EXPLICIT", r"OTHER\alice"),
            (Some("EXPLICIT".to_string()), r"OTHER\alice".to_string())
        );
        assert_eq!(
            parse_rdp_credentials("", "alice@corp.example"),
            (None, "alice@corp.example".to_string())
        );
    }

    #[test]
    fn scancode_mapping_sets_extended_flag_for_navigation_and_meta() {
        assert_eq!(
            keystroke_to_rdp_scancode("up"),
            Some(Scancode::from_u16(0xE048))
        );
        assert_eq!(
            keystroke_to_rdp_scancode("delete"),
            Some(Scancode::from_u16(0xE053))
        );
        assert_eq!(
            keystroke_to_rdp_scancode("meta"),
            Some(Scancode::from_u16(0xE05B))
        );
        assert_eq!(
            keystroke_to_rdp_scancode("a"),
            Some(Scancode::from_u16(0x001E))
        );
        assert_eq!(
            keystroke_to_rdp_scancode("!"),
            Some(Scancode::from_u16(0x0002))
        );
    }

    #[test]
    fn modifier_diff_emits_only_changed_keys() {
        let mut state = RdpModifierState::default();
        let pressed = diff_modifier_operations(
            &mut state,
            RdpModifierState {
                shift: true,
                control: true,
                alt: false,
                platform: false,
            },
        );
        assert_eq!(pressed.len(), 2);
        assert!(
            matches!(pressed[0], Operation::KeyPressed(sc) if sc == Scancode::from_u16(0x002A))
        );
        assert!(
            matches!(pressed[1], Operation::KeyPressed(sc) if sc == Scancode::from_u16(0x001D))
        );

        let released = diff_modifier_operations(
            &mut state,
            RdpModifierState {
                shift: false,
                control: true,
                alt: false,
                platform: false,
            },
        );
        assert_eq!(released.len(), 1);
        assert!(
            matches!(released[0], Operation::KeyReleased(sc) if sc == Scancode::from_u16(0x002A))
        );
    }

    #[test]
    fn non_ascii_key_uses_unicode_operations() {
        let ops = key_down_to_rdp_operations("a", Some("中"), false);
        assert_eq!(ops.len(), 2);
        assert!(matches!(ops[0], Operation::UnicodeKeyPressed('中')));
        assert!(matches!(ops[1], Operation::UnicodeKeyReleased('中')));
    }

    #[test]
    fn clipboard_crlf_normalization_handles_mixed_newlines() {
        assert_eq!(normalize_crlf_for_windows("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(normalize_crlf_for_windows("plain"), "plain");
    }

    #[test]
    fn remote_clipboard_format_selection_prioritizes_files_then_text_then_images() {
        let file_fmt = ClipboardFormat::new(ClipboardFormatId::new(0xC100))
            .with_name(ClipboardFormatName::FILE_LIST);
        let png_fmt = ClipboardFormat::new(ClipboardFormatId::new(0xC101))
            .with_name(ClipboardFormatName::new_static("PNG"));
        let text_fmt = ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT);
        let dib_fmt = ClipboardFormat::new(ClipboardFormatId::CF_DIB);
        let dibv5_fmt = ClipboardFormat::new(ClipboardFormatId::CF_DIBV5);

        // Files take priority when fileclip is negotiated.
        assert_eq!(
            select_remote_clipboard_format(&[text_fmt.clone(), file_fmt.clone()], true),
            Some((file_fmt.id, PendingRemotePaste::FileList))
        );
        // When fileclip is disabled, fall back to text.
        assert_eq!(
            select_remote_clipboard_format(&[text_fmt.clone(), file_fmt], false),
            Some((
                ClipboardFormatId::CF_UNICODETEXT,
                PendingRemotePaste::Text(ClipboardFormatId::CF_UNICODETEXT)
            ))
        );
        // Text + CF_DIB (e.g. Excel/Word) selects text rather than turning into an image.
        assert_eq!(
            select_remote_clipboard_format(&[dib_fmt.clone(), text_fmt], true),
            Some((
                ClipboardFormatId::CF_UNICODETEXT,
                PendingRemotePaste::Text(ClipboardFormatId::CF_UNICODETEXT)
            ))
        );
        // Pure image copies prefer PNG -> CF_DIBV5 -> CF_DIB.
        assert_eq!(
            select_remote_clipboard_format(
                &[dib_fmt.clone(), png_fmt.clone(), dibv5_fmt.clone()],
                true
            ),
            Some((png_fmt.id, PendingRemotePaste::Png))
        );
        assert_eq!(
            select_remote_clipboard_format(&[dib_fmt.clone(), dibv5_fmt], true),
            Some((ClipboardFormatId::CF_DIBV5, PendingRemotePaste::Dib))
        );
        assert_eq!(
            select_remote_clipboard_format(&[dib_fmt], true),
            Some((ClipboardFormatId::CF_DIB, PendingRemotePaste::Dib))
        );
    }
}
