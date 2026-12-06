pub mod config;
pub mod known_hosts;
pub mod ssh_config;
pub mod ssh_keys;

use base64::Engine as _;
use gpui::{
    AppContext as _, Context, Entity, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    SharedString, Window, px,
};
use gpui_component::{Theme, WindowExt as _, input::InputState};
use rust_i18n::t;
use std::time::Duration;
use uuid::Uuid;

use self::config::{
    AuthMethod, LocalTerminalShell, SavedPaneLayout, SavedTabGroup, SavedTabsState,
    SavedTerminalTab, Session,
};

use crate::{
    Ashell, PaneLayout, SelectorEntry, TabGroup,
    app::constants::{DEFAULT_COLS, DEFAULT_ROWS},
    backend::{local, ssh},
    terminal::{BackendCommand, RenderSnapshot, TabKind, TerminalTab},
    text_encoding::TextEncoding,
};

const MIN_TERMINAL_GRID_DIMENSION: u16 = 2;
pub(crate) const FONT_SIZE_STEP: f32 = 0.5;

pub(crate) fn format_font_size(size: f32) -> String {
    format!("{size}px")
}

fn valid_terminal_layout_size(cols: u16, rows: u16) -> bool {
    cols >= MIN_TERMINAL_GRID_DIMENSION && rows >= MIN_TERMINAL_GRID_DIMENSION
}

pub(crate) fn compact_local_path(path: &std::path::Path) -> String {
    if let Some(base_dirs) = directories::BaseDirs::new() {
        if let Some(relative_path) = relative_to_home(path, base_dirs.home_dir()) {
            if relative_path.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~{}{}", std::path::MAIN_SEPARATOR, relative_path.display());
        }
    }

    path.display().to_string()
}

fn relative_to_home(path: &std::path::Path, home: &std::path::Path) -> Option<std::path::PathBuf> {
    if let Ok(relative) = path.strip_prefix(home) {
        return Some(relative.to_path_buf());
    }

    #[cfg(windows)]
    {
        let mut path_components = path.components();
        for home_component in home.components() {
            let path_component = path_components.next()?;
            if !path_component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&home_component.as_os_str().to_string_lossy())
            {
                return None;
            }
        }
        return Some(path_components.as_path().to_path_buf());
    }

    #[cfg(not(windows))]
    None
}

pub(crate) fn decode_local_path_title(encoded: &str) -> Option<std::path::PathBuf> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let path = String::from_utf8(bytes).ok()?;
    let path = std::path::PathBuf::from(path);
    path.is_absolute().then_some(path)
}

pub(crate) fn parse_local_directory_title(title: &str) -> Option<std::path::PathBuf> {
    if let Some(encoded) = title.strip_prefix("ASHELL_CWD_B64:") {
        return decode_local_path_title(encoded);
    }

    let path = title.strip_prefix("ASHELL_CWD:")?.trim();
    let path = std::path::PathBuf::from(path);
    path.is_absolute().then_some(path)
}

pub(crate) fn local_terminal_shell_label(shell: LocalTerminalShell) -> String {
    match shell {
        LocalTerminalShell::WindowsPowerShell => {
            t!("local_terminal_windows_powershell").to_string()
        }
        LocalTerminalShell::PowerShell7 => t!("local_terminal_powershell_7").to_string(),
        LocalTerminalShell::CommandPrompt => t!("local_terminal_cmd").to_string(),
        LocalTerminalShell::GitBash => t!("local_terminal_git_bash").to_string(),
    }
}

fn default_local_directory() -> Option<std::path::PathBuf> {
    directories::BaseDirs::new()
        .map(|dirs| dirs.home_dir().to_path_buf())
        .filter(|path| path.is_dir())
}

fn initial_local_title() -> String {
    default_local_directory()
        .map(|path| compact_local_path(&path))
        .unwrap_or_else(|| {
            if cfg!(windows) {
                "PowerShell".to_string()
            } else {
                "Local".to_string()
            }
        })
}

fn connecting_sftp_state() -> crate::terminal::SftpUiState {
    let mut expanded_directories = std::collections::HashSet::new();
    expanded_directories.insert("/".to_string());
    crate::terminal::SftpUiState {
        current_path: "/".into(),
        expanded_directories,
        home_dir: "/".into(),
        ..Default::default()
    }
}

fn save_pane_layout(layout: &PaneLayout) -> SavedPaneLayout {
    match layout {
        PaneLayout::Single(tab_id) => SavedPaneLayout::Single {
            tab_id: tab_id.clone(),
        },
        PaneLayout::Horizontal(children, ratio) => SavedPaneLayout::Horizontal {
            children: children.iter().map(save_pane_layout).collect(),
            ratio: *ratio,
        },
        PaneLayout::Vertical(children, ratio) => SavedPaneLayout::Vertical {
            children: children.iter().map(save_pane_layout).collect(),
            ratio: *ratio,
        },
    }
}

fn restore_pane_layout(layout: &SavedPaneLayout) -> PaneLayout {
    match layout {
        SavedPaneLayout::Single { tab_id } => PaneLayout::Single(tab_id.clone()),
        SavedPaneLayout::Horizontal { children, ratio } => PaneLayout::Horizontal(
            children.iter().map(restore_pane_layout).collect(),
            (*ratio).clamp(0.1, 0.9),
        ),
        SavedPaneLayout::Vertical { children, ratio } => PaneLayout::Vertical(
            children.iter().map(restore_pane_layout).collect(),
            (*ratio).clamp(0.1, 0.9),
        ),
    }
}

impl Ashell {
    pub(crate) fn normalize_local_terminal_shell(&mut self) -> Option<LocalTerminalShell> {
        let selected = self.config.local_terminal_shell();
        if local::local_terminal_shell_available(selected) {
            return None;
        }

        let fallback =
            if local::local_terminal_shell_available(LocalTerminalShell::WindowsPowerShell) {
                LocalTerminalShell::WindowsPowerShell
            } else {
                LocalTerminalShell::CommandPrompt
            };
        if selected == fallback {
            return None;
        }

        self.config.set_local_terminal_shell(fallback);
        self.save_preferences_background();
        Some(fallback)
    }

    fn local_shell_for_launch(&mut self) -> (LocalTerminalShell, bool) {
        let selected = self.config.local_terminal_shell();
        if let Some(fallback) = self.normalize_local_terminal_shell() {
            return (fallback, true);
        }
        (selected, false)
    }

    pub(crate) fn apply_local_directory_change(&mut self, tab_id: &str, path: std::path::PathBuf) {
        let title = compact_local_path(&path);
        let is_local = if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            if tab.kind == TabKind::Local {
                if tab.local_cwd.as_ref() == Some(&path) && tab.title == title {
                    return;
                }
                tab.title = title.clone();
                tab.local_cwd = Some(path);
                true
            } else {
                false
            }
        } else {
            false
        };

        if !is_local {
            return;
        }

        if let Some(group) = self
            .tab_groups
            .iter_mut()
            .find(|group| group.pane_root.contains(tab_id))
        {
            let is_focused = self.active_tab.as_deref() == Some(tab_id);
            let is_single_pane = matches!(&group.pane_root, PaneLayout::Single(_));
            if is_focused || is_single_pane {
                group.title = title;
            }
        }
        self.save_tabs_state_background();
    }

    pub(crate) fn capture_tabs_state(&mut self) {
        if !self.config.remember_tabs() {
            self.config.set_saved_tabs(None);
            return;
        }

        self.sync_pane_root_to_group();
        let default_local_cwd = default_local_directory();
        let groups = self
            .tab_groups
            .iter()
            .filter_map(|group| {
                let pane_ids = group.pane_root.tab_ids();
                let tabs = pane_ids
                    .iter()
                    .filter_map(|tab_id| {
                        let tab = self.tabs.iter().find(|tab| tab.id.as_str() == *tab_id)?;
                        match tab.kind {
                            TabKind::Local => Some(SavedTerminalTab::Local {
                                id: tab.id.clone(),
                                cwd: tab.local_cwd.clone().or_else(|| default_local_cwd.clone()),
                                terminal_encoding: tab.text_encoding(),
                            }),
                            TabKind::Ssh => {
                                tab.session.clone().map(|session| SavedTerminalTab::Ssh {
                                    id: tab.id.clone(),
                                    session,
                                })
                            }
                            TabKind::Serial => {
                                tab.session.clone().map(|session| SavedTerminalTab::Serial {
                                    id: tab.id.clone(),
                                    session,
                                })
                            }
                            TabKind::Rdp => {
                                tab.session.clone().map(|session| SavedTerminalTab::Rdp {
                                    id: tab.id.clone(),
                                    session,
                                })
                            }
                        }
                    })
                    .collect::<Vec<_>>();

                if tabs.len() != pane_ids.len() {
                    tracing::warn!(
                        "[session] skipped tab group '{}' because its panes could not be saved",
                        group.id
                    );
                    return None;
                }

                Some(SavedTabGroup {
                    id: group.id.clone(),
                    title: group.title.clone(),
                    pane_root: save_pane_layout(&group.pane_root),
                    tabs,
                })
            })
            .collect();

        self.config.set_saved_tabs(Some(SavedTabsState {
            groups,
            active_group: self.active_group.clone(),
            active_tab: self.active_tab.clone(),
        }));
    }

    pub(crate) fn save_tabs_state_background(&mut self) {
        if self.config.remember_tabs() {
            self.capture_tabs_state();
            self.save_preferences_background();
        }
    }

    pub(crate) fn restore_saved_tabs(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.config.remember_tabs() {
            return;
        }
        let Some(saved_state) = self.config.saved_tabs().cloned() else {
            return;
        };

        let requested_active_group = saved_state.active_group;
        let requested_active_tab = saved_state.active_tab;
        let mut restored_group_ids = std::collections::HashSet::new();
        let mut restored_tab_ids = std::collections::HashSet::new();

        for saved_group in saved_state.groups {
            let SavedTabGroup {
                id: group_id,
                title,
                pane_root,
                tabs,
            } = saved_group;
            if group_id.is_empty() || !restored_group_ids.insert(group_id.clone()) {
                continue;
            }

            let mut group_tab_ids = std::collections::HashSet::new();
            for saved_tab in tabs {
                let (tab_id, mut tab) = match saved_tab {
                    SavedTerminalTab::Local {
                        id,
                        cwd,
                        terminal_encoding,
                    } => {
                        if id.is_empty() || restored_tab_ids.contains(&id) {
                            continue;
                        }
                        let cwd = cwd
                            .filter(|path| path.is_absolute() && path.is_dir())
                            .or_else(default_local_directory);
                        let title = cwd
                            .as_deref()
                            .map(compact_local_path)
                            .unwrap_or_else(initial_local_title);
                        let backend_events =
                            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
                        // The restored pane does not have reliable dimensions until its
                        // first layout pass. Starting the shell now at DEFAULT_COLS would
                        // make zsh redraw its prompt after the real PTY resize.
                        let mut tab = TerminalTab::new_local(
                            id.clone(),
                            title,
                            crate::terminal::BackendTx::Pending,
                            backend_events,
                        );
                        tab.local_cwd = cwd;
                        tab.set_text_encoding(terminal_encoding);
                        (id, tab)
                    }
                    SavedTerminalTab::Ssh { id, session } => {
                        if id.is_empty() || restored_tab_ids.contains(&id) {
                            continue;
                        }
                        let backend_events =
                            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
                        let mut tab = TerminalTab::new_ssh(
                            id.clone(),
                            &session,
                            crate::terminal::BackendTx::Pending,
                            backend_events,
                        );
                        let pending_reason = t!("ssh_reconnect_pending").to_string();
                        tab.status = pending_reason.clone();
                        tab.disconnected_reason = Some(pending_reason);
                        (id, tab)
                    }
                    SavedTerminalTab::Serial { id, session } => {
                        if id.is_empty() || restored_tab_ids.contains(&id) {
                            continue;
                        }
                        let backend_events =
                            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
                        let backend = crate::backend::serial::spawn_serial_client(
                            self.runtime.handle(),
                            id.clone(),
                            session.clone(),
                            backend_events.clone(),
                        );
                        (
                            id.clone(),
                            TerminalTab::new_serial(
                                id,
                                &session,
                                crate::terminal::BackendTx::Serial(backend),
                                backend_events,
                            ),
                        )
                    }
                    SavedTerminalTab::Rdp { id, session } => {
                        if id.is_empty() || restored_tab_ids.contains(&id) {
                            continue;
                        }
                        let backend_events =
                            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
                        let mut tab = TerminalTab::new_rdp(
                            id.clone(),
                            &session,
                            crate::terminal::BackendTx::Pending,
                            backend_events,
                        );
                        let pending_reason = t!("ssh_reconnect_pending").to_string();
                        tab.status = pending_reason.clone();
                        tab.disconnected_reason = Some(pending_reason);
                        (id, tab)
                    }
                };
                tab.resize(DEFAULT_COLS, DEFAULT_ROWS);
                group_tab_ids.insert(tab_id.clone());
                restored_tab_ids.insert(tab_id);
                self.tabs.push(tab);
            }

            let mut pane_root = restore_pane_layout(&pane_root);
            let missing_tabs = pane_root
                .tab_ids()
                .into_iter()
                .filter(|tab_id| !group_tab_ids.contains(*tab_id))
                .map(str::to_string)
                .collect::<Vec<_>>();
            for tab_id in missing_tabs {
                pane_root.remove_tab(&tab_id);
            }
            let layout_tab_ids = pane_root
                .tab_ids()
                .into_iter()
                .filter(|tab_id| !tab_id.is_empty())
                .map(str::to_string)
                .collect::<std::collections::HashSet<_>>();
            let orphaned_tab_ids = group_tab_ids
                .difference(&layout_tab_ids)
                .cloned()
                .collect::<Vec<_>>();
            for tab_id in orphaned_tab_ids {
                if let Some(tab) = self.tabs.iter().find(|tab| tab.id == tab_id) {
                    tab.send_backend(BackendCommand::Close);
                }
                self.tabs.retain(|tab| tab.id != tab_id);
                restored_tab_ids.remove(&tab_id);
            }
            if pane_root.first_tab_id().is_none_or(str::is_empty) {
                continue;
            }

            self.tab_groups.push(TabGroup {
                id: group_id.clone(),
                title,
                pane_root,
                // Restored SSH sessions remain offline until the user confirms
                // reconnecting, so their SFTP worker must remain stopped too.
                sftp: None,
                sftp_tab_id: None,
            });
        }

        let active_group = requested_active_group
            .filter(|id| self.tab_groups.iter().any(|group| group.id == *id))
            .or_else(|| self.tab_groups.first().map(|group| group.id.clone()));
        let Some(active_group) = active_group else {
            return;
        };
        let Some(active_layout) = self
            .tab_groups
            .iter()
            .find(|group| group.id == active_group)
            .map(|group| group.pane_root.clone())
        else {
            return;
        };

        self.active_group = Some(active_group.clone());
        self.pane_root = active_layout;
        let active_tab = requested_active_tab
            .filter(|id| self.pane_root.contains(id))
            .or_else(|| self.pane_root.first_tab_id().map(str::to_string));
        if let Some(active_tab) = active_tab {
            self.focus_pane_with_id(active_tab);
        }
        if let Some(group_index) = self
            .tab_groups
            .iter()
            .position(|group| group.id == active_group)
        {
            self.tabs_scroll_handle.scroll_to_item(group_index);
        }
        self.pending_sftp_path_sync = Some("/".into());
        self.sync_sftp_to_active_tab();
        self.sync_system_tab_to_active_group();
        self.status = "tabs restored".into();
        cx.notify();
    }

    pub(crate) fn resize_terminal_for_layout(
        &mut self,
        tab_id: &str,
        size: portable_pty::PtySize,
        font_size: f32,
        cx: &mut Context<Self>,
    ) -> Option<RenderSnapshot> {
        if !valid_terminal_layout_size(size.cols, size.rows) {
            return None;
        }

        let tab_index = self.tabs.iter().position(|tab| tab.id == tab_id)?;

        let tab = &mut self.tabs[tab_index];
        let font_changed = tab
            .layout_font_size
            .replace(font_size)
            .is_some_and(|size| size != font_size);
        let defer_resize = tab.kind == TabKind::Local
            && (tab.backend_start_pending() || (!font_changed && tab.pty_size() != size));
        if !defer_resize {
            self.pending_local_terminal_resizes.remove(tab_id);
            if self.pending_local_terminal_resizes.is_empty() {
                self.local_terminal_resize_task = None;
            }
            let keyword_highlight = self.config.keyword_highlight();
            if tab.resize_pty(size) {
                return Some(tab.render_snapshot(keyword_highlight));
            }
            return None;
        }

        if self.pending_local_terminal_resizes.get(tab_id) == Some(&size) {
            return None;
        }
        self.pending_local_terminal_resizes
            .insert(tab_id.to_string(), size);

        self.local_terminal_resize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            let _ = this.update(cx, |this, cx| {
                let pending = std::mem::take(&mut this.pending_local_terminal_resizes);
                this.local_terminal_resize_task = None;
                let mut changed = false;
                for (tab_id, size) in pending {
                    let Some(tab_index) = this
                        .tabs
                        .iter()
                        .position(|tab| tab.id == tab_id && tab.kind == TabKind::Local)
                    else {
                        continue;
                    };

                    if this.tabs[tab_index].backend_start_pending() {
                        changed |= this.start_pending_local_terminal(tab_index, size);
                    } else {
                        changed |= this.tabs[tab_index].resize_pty(size);
                    }
                }
                if changed {
                    cx.notify();
                }
            });
        }));
        None
    }

    /// Starts a local shell only after its pane has a stable grid size.
    fn start_pending_local_terminal(
        &mut self,
        tab_index: usize,
        size: portable_pty::PtySize,
    ) -> bool {
        if !self.tabs[tab_index].backend_start_pending() {
            return false;
        }

        // Resize the emulator before spawning the shell so its first output is
        // interpreted with exactly the same dimensions as the PTY.
        self.tabs[tab_index].resize_pty(size);
        let tab_id = self.tabs[tab_index].id.clone();
        let local_cwd = self.tabs[tab_index]
            .local_cwd
            .clone()
            .or_else(default_local_directory);
        let backend_events = self.tabs[tab_index].backend_events();
        let (shell, fallback) = self.local_shell_for_launch();

        match local::spawn_local_terminal_at(
            tab_id.clone(),
            size,
            backend_events,
            local_cwd.as_deref(),
            shell,
        ) {
            Ok(backend) => {
                self.tabs[tab_index].set_backend(backend);
                self.tabs[tab_index].connected = true;
                self.tabs[tab_index].status = if fallback {
                    t!(
                        "local_terminal_shell_fallback",
                        terminal = local_terminal_shell_label(shell)
                    )
                    .to_string()
                } else {
                    "local shell".into()
                };
                self.tabs[tab_index].disconnected_reason = None;
                self.tabs[tab_index].local_cwd = local_cwd;
            }
            Err(err) => {
                let reason = format!("failed to start local terminal: {err:#}");
                tracing::warn!("[session] {reason}");
                self.tabs[tab_index].connected = false;
                self.tabs[tab_index].status = reason.clone();
                self.tabs[tab_index].disconnected_reason = Some(reason.clone());
                self.status = reason.into();
            }
        }

        true
    }

    pub(crate) fn open_local(&mut self, cx: &mut Context<Self>) {
        let previous_active_tab = self.active_tab.clone();
        let id = Uuid::new_v4().to_string();
        let initial_directory = default_local_directory();
        let backend_events =
            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
        let (shell, fallback) = self.local_shell_for_launch();
        let title = initial_local_title();
        // ConPTY reflows startup output when resized, so wait for the first
        // stable layout before spawning the shell at its final grid size.
        let mut tab = TerminalTab::new_local(
            id.clone(),
            title.clone(),
            crate::terminal::BackendTx::Pending,
            backend_events,
        );
        tab.local_cwd = initial_directory;
        tab.set_text_encoding(self.config.local_terminal_encoding());
        self.tabs.push(tab);
        self.active_tab = Some(id.clone());
        self.pane_root = PaneLayout::Single(id.clone());
        self.focused_pane_path = vec![];
        let group_id = Uuid::new_v4().to_string();
        self.tab_groups.push(TabGroup {
            id: group_id.clone(),
            title,
            pane_root: PaneLayout::Single(id),
            sftp: None,
            sftp_tab_id: None,
        });
        self.active_group = Some(group_id);
        self.tabs_scroll_handle.scroll_to_item(self.tabs.len() - 1);
        self.sync_system_tab_to_active_group();
        self.status = if fallback {
            t!(
                "local_terminal_shell_fallback",
                terminal = local_terminal_shell_label(shell)
            )
            .to_string()
            .into()
        } else {
            "local terminal opened".into()
        };
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn connect_ssh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_protocol == "serial" {
            let session_name = self.session_name_input.read(cx).value().trim().to_string();
            let session_group = self.session_group.trim().to_string();
            let port_name = self.host_input.read(cx).value().trim().to_string();
            let baud_rate = self
                .baud_rate_input
                .read(cx)
                .value()
                .trim()
                .parse::<u32>()
                .unwrap_or(115200);

            if port_name.is_empty() {
                self.status = "Serial port path is required".into();
                cx.notify();
                return;
            }

            let name = if session_name.is_empty() {
                port_name.clone()
            } else {
                session_name
            };

            let is_editing = self.editing_session_id.is_some();
            let existing_id = self.editing_session_id.clone();
            let existing_last_used = existing_id
                .as_deref()
                .and_then(|id| self.config.get(id))
                .and_then(|session| session.last_used.clone());

            let mut session = Session::serial(port_name, baud_rate);
            session.name = name;
            session.group = session_group;
            if let Some(id) = existing_id {
                session.id = id;
            }
            session.last_used = existing_last_used;

            self.config.upsert(session.clone());
            if let Err(err) = self.config.save() {
                tracing::warn!("failed to save config: {err:#}");
            }

            if !is_editing {
                self.open_serial_session(session, cx);
            }
            self.editing_session_id = None;
            self.active_dialog = None;
            window.close_dialog(cx);
            cx.notify();
            return;
        }

        if self.session_protocol == "rdp" {
            let session_name = self.session_name_input.read(cx).value().trim().to_string();
            let session_group = self.session_group.trim().to_string();
            let host = self.host_input.read(cx).value().trim().to_string();
            let port = self
                .port_input
                .read(cx)
                .value()
                .trim()
                .parse::<u16>()
                .unwrap_or(3389);
            let domain = self.domain_input.read(cx).value().trim().to_string();
            let user = self.user_input.read(cx).value().trim().to_string();
            let password = self.password_input.read(cx).value().to_string();

            if host.is_empty() {
                self.status = t!("rdp_host_required").into();
                cx.notify();
                return;
            }

            if self.ssh_proxy_type != "none" {
                let proxy_host = self.proxy_host_input.read(cx).value().trim().to_string();
                let proxy_port_str = self.proxy_port_input.read(cx).value().trim().to_string();
                let proxy_port = proxy_port_str.parse::<u16>().ok();
                if proxy_host.is_empty() || proxy_port.is_none() {
                    self.status = "Proxy host and port are required".into();
                    cx.notify();
                    return;
                }
            }

            let name = if session_name.is_empty() {
                host.clone()
            } else {
                session_name
            };
            let is_editing = self.editing_session_id.is_some();
            let existing_id = self.editing_session_id.clone();
            let existing_last_used = existing_id
                .as_deref()
                .and_then(|id| self.config.get(id))
                .and_then(|session| session.last_used.clone());

            let mut session = Session::rdp(host, port, domain, user, password);
            session.name = name;
            session.group = session_group;
            if let Some(id) = existing_id {
                session.id = id;
            }
            session.last_used = existing_last_used;
            session.proxy_type = self.ssh_proxy_type.clone();
            session.proxy_host = self.proxy_host_input.read(cx).value().trim().to_string();
            session.proxy_port = self
                .proxy_port_input
                .read(cx)
                .value()
                .trim()
                .parse::<u16>()
                .ok();
            session.proxy_user = self.proxy_user_input.read(cx).value().trim().to_string();
            session.proxy_password = self.proxy_password_input.read(cx).value().to_string();

            self.config.upsert(session.clone());
            if let Err(err) = self.config.save() {
                tracing::warn!("failed to save config: {err:#}");
            }

            if !is_editing {
                self.open_rdp_session(session, window, cx);
            }
            self.editing_session_id = None;
            self.active_dialog = None;
            window.close_dialog(cx);
            cx.notify();
            return;
        }

        tracing::info!("[ui] user initiating new ssh connection from form");
        let session_name = self.session_name_input.read(cx).value().trim().to_string();
        let session_group = self.session_group.trim().to_string();
        let host = self.host_input.read(cx).value().trim().to_string();
        let port = self
            .port_input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .unwrap_or(22);
        let user = self.user_input.read(cx).value().trim().to_string();
        let password = self.password_input.read(cx).value().to_string();
        let key_path = self.key_path_input.read(cx).value().trim().to_string();
        let key_inline = self.key_inline_input.read(cx).value().to_string();
        let passphrase = self.passphrase_input.read(cx).value().to_string();

        if host.is_empty() || user.is_empty() {
            self.status = t!("host_and_user_required").into();
            cx.notify();
            return;
        }

        if self.ssh_proxy_type != "none" {
            let proxy_host = self.proxy_host_input.read(cx).value().trim().to_string();
            let proxy_port_str = self.proxy_port_input.read(cx).value().trim().to_string();
            let proxy_port = proxy_port_str.parse::<u16>().ok();
            if proxy_host.is_empty() || proxy_port.is_none() {
                self.status = "Proxy host and port are required".into();
                cx.notify();
                return;
            }
        }

        let name = if session_name.is_empty() {
            host.clone()
        } else {
            session_name
        };
        let is_editing = self.editing_session_id.is_some();
        let existing_id = self.editing_session_id.clone();
        let existing_last_used = existing_id
            .as_deref()
            .and_then(|id| self.config.get(id))
            .and_then(|session| session.last_used.clone());

        let mut session = match self.ssh_auth_method {
            AuthMethod::Password => Session::password(host, port, user, password),
            AuthMethod::Key => Session::key(host, port, user, key_path, key_inline, passphrase),
            AuthMethod::Config => {
                // Force key_inline to empty — config mode never uses inline key content.
                // The backend will try default keys from ~/.ssh/ if no explicit key path is set.
                let mut session =
                    Session::key(host, port, user, key_path, String::new(), String::new());
                session.auth = AuthMethod::Config;
                session
            }
        };
        session.name = name;
        session.group = session_group;
        if let Some(id) = existing_id {
            session.id = id;
        }
        session.last_used = existing_last_used;
        session.proxy_type = self.ssh_proxy_type.clone();
        session.proxy_host = self.proxy_host_input.read(cx).value().trim().to_string();
        session.proxy_port = self
            .proxy_port_input
            .read(cx)
            .value()
            .trim()
            .parse::<u16>()
            .ok();
        session.proxy_user = self.proxy_user_input.read(cx).value().trim().to_string();
        session.proxy_password = self.proxy_password_input.read(cx).value().to_string();
        session.terminal_encoding = self.ssh_terminal_encoding;
        self.config.upsert(session.clone());
        if let Err(err) = self.config.save() {
            tracing::warn!("failed to save config: {err:#}");
        }

        if !is_editing {
            self.open_ssh_session(session, window, cx);
        }
        self.editing_session_id = None;
        self.active_dialog = None;
        window.close_dialog(cx);
        cx.notify();
    }

    pub(crate) fn set_input_value(
        input: &Entity<InputState>,
        value: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        input.update(cx, |state, cx| state.set_value(value, window, cx));
    }

    pub(crate) fn reset_ssh_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_session_id = None;
        self.ssh_auth_method = AuthMethod::Password;
        self.ssh_config_selected = None;
        self.session_protocol = "ssh".to_string();
        self.ssh_terminal_encoding = TextEncoding::Utf8;
        self.session_group.clear();
        Self::set_input_value(&self.session_name_input, "", window, cx);
        Self::set_input_value(&self.host_input, "", window, cx);
        Self::set_input_value(&self.port_input, "22", window, cx);
        Self::set_input_value(&self.domain_input, "", window, cx);
        Self::set_input_value(&self.user_input, "root", window, cx);
        Self::set_input_value(&self.password_input, "", window, cx);
        Self::set_input_value(&self.key_path_input, "", window, cx);
        Self::set_input_value(&self.key_inline_input, "", window, cx);
        Self::set_input_value(&self.passphrase_input, "", window, cx);
        Self::set_input_value(&self.baud_rate_input, "115200", window, cx);
        self.ssh_proxy_type = "none".to_string();
        Self::set_input_value(&self.proxy_host_input, "", window, cx);
        Self::set_input_value(&self.proxy_port_input, "", window, cx);
        Self::set_input_value(&self.proxy_user_input, "", window, cx);
        Self::set_input_value(&self.proxy_password_input, "", window, cx);
    }

    pub(crate) fn load_session_into_form(
        &mut self,
        session: &Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_session_id = Some(session.id.clone());
        self.ssh_auth_method = session.auth;
        self.session_protocol = session.protocol.clone();
        self.ssh_terminal_encoding = session.terminal_encoding;
        self.session_group = session.group.clone();
        Self::set_input_value(&self.session_name_input, session.name.clone(), window, cx);
        Self::set_input_value(&self.host_input, session.host.clone(), window, cx);
        Self::set_input_value(&self.port_input, session.port.to_string(), window, cx);
        Self::set_input_value(&self.domain_input, session.domain.clone(), window, cx);
        Self::set_input_value(&self.user_input, session.user.clone(), window, cx);
        Self::set_input_value(&self.password_input, session.password.clone(), window, cx);
        Self::set_input_value(
            &self.key_path_input,
            session.private_key_path.clone(),
            window,
            cx,
        );
        Self::set_input_value(
            &self.key_inline_input,
            session.private_key_inline.clone(),
            window,
            cx,
        );
        Self::set_input_value(
            &self.passphrase_input,
            session.passphrase.clone(),
            window,
            cx,
        );
        Self::set_input_value(
            &self.baud_rate_input,
            session.baud_rate.to_string(),
            window,
            cx,
        );
        self.ssh_proxy_type = if session.proxy_type.is_empty() {
            "none".to_string()
        } else {
            session.proxy_type.clone()
        };
        Self::set_input_value(
            &self.proxy_host_input,
            session.proxy_host.clone(),
            window,
            cx,
        );
        Self::set_input_value(
            &self.proxy_port_input,
            session
                .proxy_port
                .map(|p| p.to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        Self::set_input_value(
            &self.proxy_user_input,
            session.proxy_user.clone(),
            window,
            cx,
        );
        Self::set_input_value(
            &self.proxy_password_input,
            session.proxy_password.clone(),
            window,
            cx,
        );
    }

    pub(crate) fn pick_ssh_key_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let start_dir = directories::BaseDirs::new()
            .map(|d| d.home_dir().join(".ssh"))
            .unwrap_or_else(|| std::path::PathBuf::from("/"));

        let file_dialog = rfd::AsyncFileDialog::new()
            .set_directory(start_dir)
            .pick_file();

        cx.spawn_in(window, async move |this, cx| {
            if let Some(file) = file_dialog.await {
                let _ = gpui::AsyncWindowContext::update(cx, |window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        Self::set_input_value(
                            &this.key_path_input,
                            file.path().to_string_lossy().to_string(),
                            window,
                            cx,
                        );
                    });
                });
            }
            Ok::<(), anyhow::Error>(())
        })
        .detach();
    }

    pub(crate) fn open_new_ssh_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reset_ssh_form(window, cx);
        self.show_ssh_dialog(window, cx);
    }

    pub(crate) fn edit_saved_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.config.get(&session_id).cloned() else {
            self.status = "saved session not found".into();
            cx.notify();
            return;
        };
        self.load_session_into_form(&session, window, cx);
        self.show_ssh_dialog(window, cx);
    }

    pub(crate) fn clone_saved_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.config.get(&session_id).cloned() else {
            self.status = "saved session not found".into();
            cx.notify();
            return;
        };
        self.load_session_into_form(&session, window, cx);
        self.editing_session_id = None;
        Self::set_input_value(
            &self.session_name_input,
            format!("{}-copy", session.name),
            window,
            cx,
        );
        self.show_ssh_dialog(window, cx);
    }

    pub(crate) fn terminal_cell_width(&self) -> f32 {
        (self.terminal_font_size * 0.646).max(6.0)
    }

    pub(crate) fn terminal_line_height(&self) -> f32 {
        (self.terminal_font_size * 1.385).max(self.terminal_font_size + 2.0)
    }

    pub(crate) fn change_terminal_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = (self.terminal_font_size + delta).clamp(10.0, 24.0);
        if size == self.terminal_font_size {
            return;
        }
        self.terminal_font_size = size;
        self.config.set_terminal_font_size(self.terminal_font_size);
        self.save_preferences_background();
        self.status = format!("terminal font size: {}", format_font_size(size)).into();
        cx.notify();
    }

    pub(crate) fn change_ui_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = (self.ui_font_size + delta).clamp(10.0, 28.0);
        if size == self.ui_font_size {
            return;
        }
        self.ui_font_size = size;
        self.config.set_ui_font_size(self.ui_font_size);
        self.save_preferences_background();
        Theme::global_mut(cx).font_size = px(self.ui_font_size);
        self.status = format!("UI font size: {}", format_font_size(size)).into();
        cx.notify();
    }

    pub(crate) fn change_ui_font_family(
        &mut self,
        family: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ui_font_family = family.into();
        self.config.set_ui_font_family(family);
        self.save_preferences_background();
        crate::app::theme::set_theme_font_names(Theme::global_mut(cx), &self.ui_font_family);
        cx.notify();
        window.refresh();
    }

    pub(crate) fn change_terminal_font_family(&mut self, family: &str, cx: &mut Context<Self>) {
        self.terminal_font_family = family.into();
        self.config.set_terminal_font_family(family);
        self.save_preferences_background();
        cx.notify();
    }

    pub(crate) fn change_cursor_style(
        &mut self,
        style: crate::session::config::CursorStyle,
        cx: &mut Context<Self>,
    ) {
        self.cursor_style = style;
        self.config.set_cursor_style(style);
        self.save_preferences_background();
        cx.notify();
    }

    pub(crate) fn reset_layout(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.config.set_layout_state(None, None, None);
        self.config.set_sftp_tree_panels(None);
        self.config.set_sftp_file_columns(None);
        self.config.set_sftp_file_columns_customized(false);
        self.save_preferences_background();

        self.is_layout_reset = true;
        self.workspace_panels = cx.new(|_| crate::app::resizable::ResizableState::default());
        self.body_panels = cx.new(|_| crate::app::resizable::ResizableState::default());
        self.sftp_tree_panels = cx.new(|_| crate::app::resizable::ResizableState::default());
        self.sftp_file_columns = cx.new(|_| crate::app::resizable::ResizableState::default());

        cx.notify();
    }

    pub(crate) fn set_ssh_auth_method(&mut self, method: AuthMethod, cx: &mut Context<Self>) {
        self.ssh_auth_method = method;
        if method == AuthMethod::Config {
            self.refresh_ssh_config();
            self.ssh_config_selected = None;
        }
        cx.notify();
    }

    pub(crate) fn set_session_protocol(&mut self, protocol: String, cx: &mut Context<Self>) {
        self.session_protocol = protocol;
        cx.notify();
    }

    pub(crate) fn set_session_group(&mut self, group: String, cx: &mut Context<Self>) {
        self.session_group = group;
        cx.notify();
    }

    pub(crate) fn set_ssh_terminal_encoding(
        &mut self,
        encoding: TextEncoding,
        cx: &mut Context<Self>,
    ) {
        if self.ssh_terminal_encoding != encoding {
            self.ssh_terminal_encoding = encoding;
            cx.notify();
        }
    }

    pub(crate) fn set_terminal_encoding(
        &mut self,
        tab_id: String,
        encoding: TextEncoding,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) else {
            return;
        };
        if !matches!(tab.kind, TabKind::Local | TabKind::Ssh) || tab.text_encoding() == encoding {
            return;
        }

        tab.set_text_encoding(encoding);
        let saved_session = (tab.kind == TabKind::Ssh)
            .then(|| tab.session.clone())
            .flatten();
        if let Some(session) = saved_session.as_ref() {
            self.config.upsert(session.clone());
        }
        if self.config.remember_tabs() {
            self.capture_tabs_state();
        }
        if (saved_session.is_some() || self.config.remember_tabs())
            && let Err(err) = self.config.save()
        {
            tracing::warn!("failed to save terminal encoding: {err:#}");
        }

        self.status = t!("terminal_encoding_changed", encoding = encoding.label())
            .to_string()
            .into();
        cx.notify();
    }

    pub(crate) fn change_local_terminal_encoding(
        &mut self,
        encoding: TextEncoding,
        cx: &mut Context<Self>,
    ) {
        if self.config.local_terminal_encoding() == encoding {
            return;
        }

        self.config.set_local_terminal_encoding(encoding);
        for tab in self
            .tabs
            .iter_mut()
            .filter(|tab| tab.kind == TabKind::Local)
        {
            tab.set_text_encoding(encoding);
        }
        if self.config.remember_tabs() {
            self.capture_tabs_state();
        }
        self.save_preferences_background();
        self.status = t!(
            "local_terminal_encoding_changed",
            encoding = encoding.label()
        )
        .to_string()
        .into();
        cx.notify();
    }

    pub(crate) fn change_local_terminal_shell(
        &mut self,
        shell: LocalTerminalShell,
        cx: &mut Context<Self>,
    ) {
        if !local::local_terminal_shell_available(shell) {
            let (fallback, _) = self.local_shell_for_launch();
            self.status = t!(
                "local_terminal_shell_fallback",
                terminal = local_terminal_shell_label(fallback)
            )
            .to_string()
            .into();
            cx.notify();
            return;
        }
        if self.config.local_terminal_shell() == shell {
            return;
        }

        self.config.set_local_terminal_shell(shell);
        self.save_preferences_background();
        self.status = t!(
            "local_terminal_shell_changed",
            terminal = local_terminal_shell_label(shell)
        )
        .to_string()
        .into();
        cx.notify();
    }

    pub(crate) fn refresh_ssh_config(&mut self) {
        self.ssh_config_entries =
            crate::session::ssh_config::parse_ssh_config().unwrap_or_default();
    }

    pub(crate) fn select_ssh_config_entry(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ssh_config_selected = Some(index);
        if let Some(entry) = self.ssh_config_entries.get(index) {
            Self::set_input_value(
                &self.session_name_input,
                entry.host_alias.clone(),
                window,
                cx,
            );
            Self::set_input_value(&self.host_input, entry.hostname.clone(), window, cx);
            Self::set_input_value(&self.port_input, entry.port.to_string(), window, cx);
            // If no user specified in config, use current system user
            let user = if entry.user.is_empty() {
                std::env::var("USER")
                    .or_else(|_| std::env::var("USERNAME"))
                    .unwrap_or_else(|_| "root".to_string())
            } else {
                entry.user.clone()
            };
            Self::set_input_value(&self.user_input, user, window, cx);
            Self::set_input_value(
                &self.key_path_input,
                entry.identity_files.first().cloned().unwrap_or_default(),
                window,
                cx,
            );
            Self::set_input_value(&self.password_input, String::new(), window, cx);
            Self::set_input_value(&self.key_inline_input, String::new(), window, cx);
            Self::set_input_value(&self.passphrase_input, String::new(), window, cx);
            // Auto-connect on selection
            self.connect_ssh(window, cx);
        }
    }

    pub(crate) fn set_ssh_proxy_type(&mut self, proxy_type: String, cx: &mut Context<Self>) {
        self.ssh_proxy_type = proxy_type;
        cx.notify();
    }

    pub(crate) fn connect_saved_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tracing::info!(
            "[ui] user clicked to connect saved session '{}'",
            session_id
        );
        let Some(session) = self.config.get(&session_id).cloned() else {
            self.status = "saved session not found".into();
            cx.notify();
            return;
        };
        match session.protocol.as_str() {
            "serial" => self.open_serial_session(session, cx),
            "rdp" => self.open_rdp_session(session, window, cx),
            _ => self.open_ssh_session(session, window, cx),
        }
    }

    pub(crate) fn selector_entries(&self) -> Vec<SelectorEntry> {
        let mut entries = vec![SelectorEntry::Local];
        entries.extend(
            self.config
                .sessions()
                .iter()
                .map(|session| SelectorEntry::Saved(session.id.clone())),
        );
        entries
    }

    pub(crate) fn default_selector_index(&self) -> usize {
        0
    }

    pub(crate) fn move_selector_selection(&mut self, delta: i32, cx: &mut Context<Self>) {
        let entries = self.selector_entries();
        if entries.is_empty() {
            return;
        }
        let current = self.selector_selection.min(entries.len().saturating_sub(1)) as i32;
        let next = (current + delta).clamp(0, entries.len() as i32 - 1) as usize;
        if next != self.selector_selection {
            self.selector_selection = next;
            if next >= 1 {
                self.selector_scroll_handle.scroll_to_item(next - 1);
            }
            cx.notify();
        }
    }

    pub(crate) fn activate_selector_selection(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = self.selector_entries();
        let Some(entry) = entries.get(self.selector_selection).cloned() else {
            return;
        };

        self.active_dialog = None;
        match entry {
            SelectorEntry::Local => {
                self.open_local(cx);
                window.close_dialog(cx);
            }
            SelectorEntry::Saved(session_id) => {
                self.connect_saved_session(session_id, window, cx);
                window.close_dialog(cx);
            }
        }
        cx.notify();
    }

    pub(crate) fn on_selector_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.to_ascii_lowercase();
        match key.as_str() {
            "up" | "arrowup" => {
                self.move_selector_selection(-1, cx);
                window.prevent_default();
                cx.stop_propagation();
            }
            "down" | "arrowdown" => {
                self.move_selector_selection(1, cx);
                window.prevent_default();
                cx.stop_propagation();
            }
            "enter" | "return" => {
                self.activate_selector_selection(window, cx);
                window.prevent_default();
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    pub(crate) fn open_ssh_session(
        &mut self,
        session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_active_tab = self.active_tab.clone();
        tracing::info!(
            "[session] opening ssh tab for session '{}' ({}@{})",
            session.name,
            session.user,
            session.host
        );
        let id = Uuid::new_v4().to_string();
        let backend_events =
            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
        let backend = ssh::spawn_ssh_terminal(
            self.runtime.handle(),
            id.clone(),
            session.clone(),
            (DEFAULT_COLS, DEFAULT_ROWS),
            self.config.cache.ssh_report_directory,
            self.host_key_verifier.clone(),
            backend_events.clone(),
        );
        self.tabs.push(TerminalTab::new_ssh(
            id.clone(),
            &session,
            backend,
            backend_events,
        ));
        self.active_tab = Some(id.clone());
        self.connection_progress = Some(crate::app::ConnectionProgress {
            tab_id: id.clone(),
            title: rust_i18n::t!("connecting").into(),
            lines: vec![rust_i18n::t!("starting_connection").into()],
            failed: false,
        });
        self.pane_root = PaneLayout::Single(id.clone());
        self.focused_pane_path = vec![];
        let group_id = Uuid::new_v4().to_string();
        self.tab_groups.push(TabGroup {
            id: group_id.clone(),
            title: session.name.clone(),
            pane_root: PaneLayout::Single(id.clone()),
            sftp: Some(connecting_sftp_state()),
            sftp_tab_id: Some(id.clone()),
        });
        self.active_group = Some(group_id.clone());
        self.ensure_tab_visible(self.tab_groups.len() - 1, window, cx);
        if let Some(session_id) = self.active_session_id() {
            if let Some(index) = self
                .config
                .sessions()
                .iter()
                .position(|s| s.id == session_id)
            {
                self.saved_scroll_handle.scroll_to_item(index);
            }
        }
        cx.notify();
        let sftp_handle = crate::sftp::spawn_sftp(
            self.runtime.handle(),
            id.clone(),
            session,
            self.host_key_verifier.clone(),
            self.events_tx.clone(),
        );
        self.sftp_handles.insert(group_id.clone(), sftp_handle);
        self.active_tab = Some(id.clone());
        self.pending_sftp_path_sync = Some("/".into());
        self.status = "ssh tab opened".into();
        self.sync_system_tab_to_active_group();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn open_serial_session(&mut self, session: Session, cx: &mut Context<Self>) {
        let previous_active_tab = self.active_tab.clone();
        tracing::info!(
            "[session] opening serial tab for session '{}' ({})",
            session.name,
            session.host
        );
        let id = Uuid::new_v4().to_string();
        let backend_events =
            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
        let backend = crate::backend::serial::spawn_serial_client(
            self.runtime.handle(),
            id.clone(),
            session.clone(),
            backend_events.clone(),
        );
        self.tabs.push(TerminalTab::new_serial(
            id.clone(),
            &session,
            crate::terminal::BackendTx::Serial(backend),
            backend_events,
        ));
        self.active_tab = Some(id.clone());
        self.connection_progress = Some(crate::app::ConnectionProgress {
            tab_id: id.clone(),
            title: rust_i18n::t!("connecting").into(),
            lines: vec![rust_i18n::t!("starting_connection").into()],
            failed: false,
        });
        self.pane_root = PaneLayout::Single(id.clone());
        self.focused_pane_path = vec![];
        let group_id = Uuid::new_v4().to_string();
        self.tab_groups.push(TabGroup {
            id: group_id.clone(),
            title: session.name.clone(),
            pane_root: PaneLayout::Single(id.clone()),
            sftp: None,
            sftp_tab_id: None,
        });
        self.active_group = Some(group_id.clone());
        self.tabs_scroll_handle.scroll_to_item(self.tabs.len() - 1);
        self.sync_system_tab_to_active_group();
        if let Some(session_id) = self.active_session_id() {
            if let Some(index) = self
                .config
                .sessions()
                .iter()
                .position(|s| s.id == session_id)
            {
                self.saved_scroll_handle.scroll_to_item(index);
            }
        }
        self.status = "serial tab opened".into();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn open_rdp_session(
        &mut self,
        session: Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_active_tab = self.active_tab.clone();
        tracing::info!(
            "[session] opening rdp tab for session '{}' ({}:{})",
            session.name,
            session.host,
            session.port
        );
        let id = Uuid::new_v4().to_string();
        let (initial_width, initial_height) = self.initial_rdp_dimensions(None);
        let (adj_w, adj_h) =
            crate::backend::rdp::adjust_rdp_display_size(initial_width, initial_height);
        let backend_events =
            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
        let backend = crate::backend::rdp::spawn_rdp_session(
            crate::backend::rdp::RdpLaunchOptions {
                tab_id: id.clone(),
                session: session.clone(),
                initial_width,
                initial_height,
                scale_factor: 100,
                cert_verifier: self.rdp_cert_verifier.clone(),
                events: backend_events.clone(),
            },
        );
        self.rdp_surfaces.insert(
            id.clone(),
            crate::app::RdpSurfaceState {
                last_requested_size: Some((u32::from(adj_w), u32::from(adj_h))),
                ..Default::default()
            },
        );
        self.tabs.push(TerminalTab::new_rdp(
            id.clone(),
            &session,
            backend,
            backend_events,
        ));
        self.active_tab = Some(id.clone());
        self.connection_progress = Some(crate::app::ConnectionProgress {
            tab_id: id.clone(),
            title: rust_i18n::t!("connecting").into(),
            lines: vec![rust_i18n::t!("starting_connection").into()],
            failed: false,
        });
        self.pane_root = PaneLayout::Single(id.clone());
        self.focused_pane_path = vec![];
        let group_id = Uuid::new_v4().to_string();
        self.tab_groups.push(TabGroup {
            id: group_id.clone(),
            title: session.name.clone(),
            pane_root: PaneLayout::Single(id.clone()),
            sftp: None,
            sftp_tab_id: None,
        });
        self.active_group = Some(group_id);
        self.ensure_tab_visible(self.tab_groups.len() - 1, window, cx);
        self.sync_system_tab_to_active_group();
        if let Some(session_id) = self.active_session_id()
            && let Some(index) = self
                .config
                .sessions()
                .iter()
                .position(|s| s.id == session_id)
        {
            self.saved_scroll_handle.scroll_to_item(index);
        }
        self.status = "rdp tab opened".into();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn remove_saved_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        self.config.remove(&session_id);
        self.selected_connection_ids.remove(&session_id);
        self.selected_command_history
            .retain(|(id, _)| id != &session_id);
        if let Err(err) = self.config.save() {
            tracing::warn!("failed to save config: {err:#}");
        }
        self.status = "session removed".into();
        cx.notify();
    }

    pub(crate) fn toggle_connection_selection(
        &mut self,
        session_id: String,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        if selected {
            self.selected_connection_ids.insert(session_id);
        } else {
            self.selected_connection_ids.remove(&session_id);
        }
        cx.notify();
    }

    pub(crate) fn set_connection_management_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.connection_management_mode == enabled {
            return;
        }
        self.connection_management_mode = enabled;
        if !enabled {
            self.selected_connection_ids.clear();
        }
        cx.notify();
    }

    pub(crate) fn set_connection_selection(
        &mut self,
        session_ids: Vec<String>,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        if selected {
            self.selected_connection_ids.extend(session_ids);
        } else {
            for session_id in session_ids {
                self.selected_connection_ids.remove(&session_id);
            }
        }
        cx.notify();
    }

    pub(crate) fn remove_selected_sessions(&mut self, cx: &mut Context<Self>) {
        let selected = self
            .selected_connection_ids
            .iter()
            .filter(|id| self.config.get((*id).as_str()).is_some())
            .cloned()
            .collect::<Vec<_>>();
        if selected.is_empty() {
            self.selected_connection_ids.clear();
            cx.notify();
            return;
        }

        let count = selected.len();
        for session_id in selected {
            self.config.remove(&session_id);
            self.selected_command_history
                .retain(|(id, _)| id != &session_id);
        }
        self.selected_connection_ids.clear();
        if let Err(err) = self.config.save() {
            tracing::warn!("failed to save selected sessions: {err:#}");
        }
        self.status = t!("connections_deleted", count = count).into();
        cx.notify();
    }

    pub(crate) fn move_selected_connections_to_group(
        &mut self,
        group: String,
        cx: &mut Context<Self>,
    ) {
        let previous_config = self.config.cache.clone();
        let count = self
            .config
            .move_connections_to_group(&self.selected_connection_ids, &group);
        if let Err(err) = self.config.save() {
            self.config.cache = previous_config;
            tracing::warn!("failed to save connection groups: {err:#}");
            self.status = format!("{}: {err:#}", t!("save")).into();
            cx.notify();
            return;
        }
        let group_name = if group.trim().is_empty() {
            t!("ungrouped").to_string()
        } else {
            group.trim().to_string()
        };
        self.status = t!(
            "connections_moved_to_group",
            count = count,
            name = group_name
        )
        .into();
        cx.notify();
    }

    pub(crate) fn delete_connection_group(&mut self, group: String, cx: &mut Context<Self>) {
        let previous_config = self.config.cache.clone();
        let count = self.config.delete_connection_group(&group);
        if let Err(err) = self.config.save() {
            self.config.cache = previous_config;
            tracing::warn!("failed to save deleted connection group: {err:#}");
            self.status = format!("{}: {err:#}", t!("save")).into();
            cx.notify();
            return;
        }
        self.status = t!("connection_group_deleted", count = count).into();
        cx.notify();
    }

    pub(crate) fn toggle_connection_group(&mut self, group: String, cx: &mut Context<Self>) {
        self.config.toggle_connection_group_collapsed(&group);
        self.save_preferences_background();
        cx.notify();
    }

    pub(crate) fn close_command_history(&mut self, cx: &mut Context<Self>) {
        let changed = self.show_command_history || !self.selected_command_history.is_empty();
        self.show_command_history = false;
        self.selected_command_history.clear();
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn toggle_command_history_selection(
        &mut self,
        session_id: String,
        index: usize,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (session_id, index);
        if selected {
            self.selected_command_history.insert(key);
        } else {
            self.selected_command_history.remove(&key);
        }
        cx.notify();
    }

    pub(crate) fn set_command_history_selection(
        &mut self,
        entries: Vec<(String, usize)>,
        selected: bool,
        cx: &mut Context<Self>,
    ) {
        for entry in entries {
            if selected {
                self.selected_command_history.insert(entry);
            } else {
                self.selected_command_history.remove(&entry);
            }
        }
        cx.notify();
    }

    pub(crate) fn remove_selected_command_history(&mut self, cx: &mut Context<Self>) {
        let mut selected = self.selected_command_history.drain().collect::<Vec<_>>();
        selected.sort_by(|(left_session, left_index), (right_session, right_index)| {
            left_session
                .cmp(right_session)
                .then_with(|| right_index.cmp(left_index))
        });

        let mut count = 0;
        for (session_id, index) in selected {
            if self.config.remove_command_history(&session_id, index) {
                count += 1;
            }
        }
        if count > 0 {
            self.save_preferences_background();
            self.status = t!("commands_deleted", count = count).into();
        }
        cx.notify();
    }

    /// Retry a single disconnected tab by its ID.
    /// For SSH tabs: spawns a new SSH connection and restarts SFTP.
    /// For local tabs: spawns a new local shell.
    ///
    /// The existing `TerminalTab` (including its `term` scrollback history)
    /// is preserved — only the backend is swapped via `set_backend()`.
    pub(crate) fn retry_disconnected_tab(&mut self, tab_id: &str, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        if self.tabs[ix].connected || self.tabs[ix].disconnected_reason.is_none() {
            return;
        }

        let is_ssh = self.tabs[ix].session.is_some();
        let session = self.tabs[ix].session.clone();
        let cols = self.tabs[ix].cols;
        let rows = self.tabs[ix].rows;
        let mut local_shell_fallback = false;

        let backend_events = self.tabs[ix].advance_backend_events();
        // Advance the event generation before closing the old backend so its
        // final events cannot be mistaken for events from the replacement.
        self.tabs[ix].send_backend(BackendCommand::Close);

        if let Some(session) = session {
            let tab_kind = self.tabs[ix].kind;
            match tab_kind {
                crate::terminal::TabKind::Serial => {
                    let backend = crate::backend::serial::spawn_serial_client(
                        self.runtime.handle(),
                        tab_id.to_string(),
                        session.clone(),
                        backend_events.clone(),
                    );
                    self.tabs[ix].set_backend(crate::terminal::BackendTx::Serial(backend));
                }
                crate::terminal::TabKind::Ssh => {
                    let backend = ssh::spawn_ssh_terminal(
                        self.runtime.handle(),
                        tab_id.to_string(),
                        session.clone(),
                        (cols, rows),
                        self.config.cache.ssh_report_directory,
                        self.host_key_verifier.clone(),
                        backend_events.clone(),
                    );
                    self.tabs[ix].set_backend(backend);
                }
                crate::terminal::TabKind::Rdp => {
                    let (initial_width, initial_height) =
                        self.initial_rdp_dimensions(Some(tab_id));
                    let (adj_w, adj_h) =
                        crate::backend::rdp::adjust_rdp_display_size(initial_width, initial_height);
                    let surface = self.rdp_surfaces.entry(tab_id.to_string()).or_default();
                    surface.last_requested_size = Some((u32::from(adj_w), u32::from(adj_h)));
                    surface.last_clipboard_sig = None;
                    surface.clipboard_notice = None;
                    let backend = crate::backend::rdp::spawn_rdp_session(
                        crate::backend::rdp::RdpLaunchOptions {
                            tab_id: tab_id.to_string(),
                            session: session.clone(),
                            initial_width,
                            initial_height,
                            scale_factor: 100,
                            cert_verifier: self.rdp_cert_verifier.clone(),
                            events: backend_events.clone(),
                        },
                    );
                    self.tabs[ix].set_backend(backend);
                }
                _ => {}
            }
            self.tabs[ix].connected = false;
            self.tabs[ix].status = "connecting".into();
            self.tabs[ix].disconnected_reason = None;

            if tab_kind == crate::terminal::TabKind::Ssh
                && self.active_tab.as_deref() == Some(tab_id)
            {
                self.restart_active_sftp();
            }
        } else {
            // Local tab: spawn new local shell
            let local_cwd = self.tabs[ix]
                .local_cwd
                .clone()
                .or_else(default_local_directory);
            let (shell, fallback) = self.local_shell_for_launch();
            local_shell_fallback = fallback;
            match local::spawn_local_terminal_at(
                tab_id.to_string(),
                self.tabs[ix].pty_size(),
                backend_events,
                local_cwd.as_deref(),
                shell,
            ) {
                Ok(backend) => {
                    // Swap the backend — preserves terminal history.
                    self.tabs[ix].set_backend(backend);
                    self.tabs[ix].connected = true;
                    self.tabs[ix].status = if fallback {
                        t!(
                            "local_terminal_shell_fallback",
                            terminal = local_terminal_shell_label(shell)
                        )
                        .to_string()
                    } else {
                        "local shell".into()
                    };
                    self.tabs[ix].disconnected_reason = None;
                    self.tabs[ix].local_cwd = local_cwd;
                }
                Err(err) => {
                    self.status = format!("failed to reopen local terminal: {err:#}").into();
                    cx.notify();
                    return;
                }
            }
        }

        self.status = if is_ssh {
            "ssh tab retrying".to_string()
        } else if local_shell_fallback {
            t!(
                "local_terminal_shell_fallback",
                terminal = local_terminal_shell_label(self.config.local_terminal_shell())
            )
            .to_string()
        } else {
            "local tab reopened".to_string()
        }
        .into();
        cx.notify();
    }

    pub(crate) fn activate_tab(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let previous_active_tab = self.active_tab.clone();
        // Save current group state
        if let Some(group_id) = self.active_group.clone() {
            if let Some(group) = self.tab_groups.iter_mut().find(|g| g.id == group_id) {
                group.pane_root = self.pane_root.clone();
            }
        }
        self.active_tab = Some(id.clone());
        // Find which group this tab belongs to and restore its pane_root
        let tab_group_index = self
            .tab_groups
            .iter()
            .position(|group| group.pane_root.contains(&id));
        if let Some(index) = tab_group_index {
            let group = &self.tab_groups[index];
            self.pane_root = group.pane_root.clone();
            self.active_group = Some(group.id.clone());
            // Focus the activated tab in the pane tree
            self.focus_pane_with_id(id.clone());
            self.tabs_scroll_handle.scroll_to_item(index);
        } else {
            self.pane_root = PaneLayout::Single(id.clone());
            self.focused_pane_path = vec![];
        }
        if self.tabs.iter().any(|t| t.id == id) {
            if let Some(session_id) = self.active_session_id() {
                if let Some(index) = self
                    .config
                    .sessions()
                    .iter()
                    .position(|s| s.id == session_id)
                {
                    self.saved_scroll_handle.scroll_to_item(index);
                }
            }
        }
        self.focus_handle.focus(window, cx);
        if !matches!(self.active_kind(), Some(TabKind::Ssh)) {
            self.show_command_history = false;
            self.selected_command_history.clear();
        }
        self.sync_sftp_to_active_tab();
        self.sync_system_tab_to_active_group();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn close_tab(&mut self, id: String, cx: &mut Context<Self>) {
        self.handle_tab_close(id, cx);
        cx.notify();
    }

    pub(crate) fn handle_tab_close(&mut self, id: String, cx: &mut Context<Self>) {
        self.dismiss_host_key_prompts_for_tab(&id);
        self.terminal_mouse_presses
            .retain(|_, press| press.tab_id() != id);
        if self
            .terminal_mouse_hover_cell
            .as_ref()
            .is_some_and(|(tab_id, _)| tab_id == &id)
        {
            self.terminal_mouse_hover_cell = None;
        }
        self.terminal_bounds.remove(&id);
        self.drop_rdp_surface(&id, cx);
        let previous_active_tab = self.active_tab.clone();
        if self
            .connection_progress
            .as_ref()
            .is_some_and(|p| p.tab_id == id)
        {
            self.connection_progress = None;
        }
        let group_ix = self
            .tab_groups
            .iter()
            .position(|g| g.pane_root.contains(&id));
        let Some(ref group) = group_ix.map(|i| self.tab_groups[i].clone()) else {
            // Fallback: find and close individual tab
            tracing::info!(
                "[handle_tab_close] no group found for tab '{}', closing individually",
                id
            );
            if let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) {
                let mut tab = self.tabs.remove(ix);
                tab.send_backend(BackendCommand::Close);
                tab.clear_terminal_activity();
                tab.release_retired_images(cx);
            }
            self.save_tabs_state_background();
            return;
        };

        let pane_ids = group.pane_root.tab_ids();
        let pane_ids_str = pane_ids.to_vec();
        let is_group_close = pane_ids.len() <= 1;
        tracing::info!(
            "[handle_tab_close] id='{}' group_panes={:?} is_group_close={}",
            id,
            pane_ids_str,
            is_group_close
        );

        let was_active = self.active_tab.as_deref() == Some(id.as_str());
        let mut next_active_id = None;
        if was_active {
            let tabs_in_group = group.pane_root.tab_ids();
            if let Some(pos) = tabs_in_group.iter().position(|&s| s == id.as_str()) {
                if pos > 0 {
                    next_active_id = Some(tabs_in_group[pos - 1].to_string());
                } else if pos + 1 < tabs_in_group.len() {
                    next_active_id = Some(tabs_in_group[pos + 1].to_string());
                }
            }
            if next_active_id.is_none() {
                // Find next group's active tab
                let all_groups = &self.tab_groups;
                if let Some(pos) = all_groups.iter().position(|g| g.id == group.id) {
                    if pos > 0 {
                        next_active_id = all_groups[pos - 1]
                            .pane_root
                            .first_tab_id()
                            .map(String::from);
                    } else if pos + 1 < all_groups.len() {
                        next_active_id = all_groups[pos + 1]
                            .pane_root
                            .first_tab_id()
                            .map(String::from);
                    }
                }
            }
        }
        if is_group_close {
            // Close all tabs in the group
            let tab_ids: Vec<String> = group
                .pane_root
                .tab_ids()
                .iter()
                .map(|s| s.to_string())
                .collect();
            for tab_id in &tab_ids {
                self.drop_rdp_surface(tab_id, cx);
                if let Some(ix) = self.tabs.iter().position(|tab| tab.id == *tab_id) {
                    let mut tab = self.tabs.remove(ix);
                    tab.send_backend(BackendCommand::Close);
                    tab.clear_terminal_activity();
                    tab.release_retired_images(cx);
                }
            }
            if let Some(handle) = self.sftp_handles.remove(&group.id) {
                handle.close();
            }
            self.tab_groups.remove(group_ix.unwrap());
            self.pane_root.remove_tab(&id);
        } else {
            // Just remove this tab from the group
            if let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) {
                let mut tab = self.tabs.remove(ix);
                tab.send_backend(BackendCommand::Close);
                tab.clear_terminal_activity();
                tab.release_retired_images(cx);
            }
            if let Some(g) = self
                .tab_groups
                .iter_mut()
                .find(|g| g.pane_root.contains(&id))
            {
                g.pane_root.remove_tab(&id);
            }
            self.pane_root.remove_tab(&id);
            self.sync_pane_root_to_group();
        }

        if self.tabs.is_empty() || self.tab_groups.is_empty() {
            self.pane_root = PaneLayout::Single(String::new());
            self.focused_pane_path = vec![];
            self.active_tab = None;
            self.active_group = None;
            self.tab_groups.clear();
            for mut tab in self.tabs.drain(..) {
                tab.clear_terminal_activity();
                tab.release_retired_images(cx);
            }
            let remaining_rdp_ids: Vec<String> = self.rdp_surfaces.keys().cloned().collect();
            for rdp_id in remaining_rdp_ids {
                self.drop_rdp_surface(&rdp_id, cx);
            }
            self.system_tab_id = None;
            self.reset_system_monitor_state();
            self.show_command_history = false;
            self.selected_command_history.clear();
            for (_, handle) in self.sftp_handles.drain() {
                handle.close();
            }
            self.clear_closed_terminal_notifications();
            self.update_terminal_focus(previous_active_tab.as_deref());
            self.save_tabs_state_background();
            return;
        }

        if was_active
            || self
                .active_tab
                .as_ref()
                .is_some_and(|active_id| !self.tabs.iter().any(|tab| &tab.id == active_id))
        {
            // Activate next available pane
            let new_id = next_active_id.or_else(|| {
                self.pane_root
                    .first_tab_id()
                    .map(String::from)
                    .or_else(|| self.tabs.first().map(|t| t.id.clone()))
            });
            if let Some(new_id) = new_id {
                self.active_tab = Some(new_id.clone());
                if let Some(g) = self
                    .tab_groups
                    .iter()
                    .find(|g| g.pane_root.contains(&new_id))
                {
                    self.active_group = Some(g.id.clone());
                    self.pane_root = g.pane_root.clone();
                }
                self.focus_pane_with_id(new_id);
            }
        } else {
            // Pane root structure may have changed (e.g. sibling removed), recalc path
            if let Some(active_id) = self.active_tab.clone() {
                self.focus_pane_with_id(active_id);
            }
        }
        if !matches!(self.active_kind(), Some(TabKind::Ssh)) {
            self.show_command_history = false;
            self.selected_command_history.clear();
        }
        self.sync_sftp_to_active_tab();
        self.sync_system_tab_to_active_group();
        self.clear_closed_terminal_notifications();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
    }

    pub(crate) fn focus_terminal(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // If the search bar is visible and the click is inside it, let the
        // search bar handle the event instead of switching pane focus.
        if self.search_active {
            if let Some(bounds) = self.search_bar_bounds {
                if bounds.contains(&event.position) {
                    return;
                }
            }
        }
        self.focus_handle.focus(window, cx);
        // Check if click is in a different pane and focus it
        let current_active = self.active_tab.clone();
        let clicked_tab_id = self
            .terminal_input_tab_at(event.position)
            .map(str::to_owned);
        if let Some(tab_id) = clicked_tab_id {
            if current_active.as_deref() != Some(tab_id.as_str()) {
                self.focus_pane_with_id(tab_id.clone());
                cx.notify();
            }
        }
        if event.button == MouseButton::Left {
            if self.on_terminal_mouse_down(event, window, cx) {
                return;
            }
            if event.modifiers.number_of_modifiers() == 1
                && event.modifiers.alt
                && self.handle_modified_terminal_click(event, window, cx)
            {
                return;
            }
            if self.config.right_click_copy_paste() {
                if let Some(text) = self.active_terminal_selection_text() {
                    if !text.is_empty() {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                        if let Some(active_id) = &self.active_tab {
                            if let Some(tab) = self.tabs.iter_mut().find(|tab| &tab.id == active_id)
                            {
                                tab.clear_selection();
                            }
                        }
                    }
                }
            }
            self.begin_terminal_selection(event, cx);
        }
        cx.notify();
    }

    pub(crate) fn active_terminal_tab(&self) -> Option<&TerminalTab> {
        let id = self.active_tab.as_ref()?;
        self.tabs.iter().find(|tab| &tab.id == id)
    }

    pub(crate) fn active_kind(&self) -> Option<TabKind> {
        self.active_tab
            .as_ref()
            .and_then(|id| self.tabs.iter().find(|t| &t.id == id))
            .map(|tab| tab.kind)
    }

    pub(crate) fn active_ssh_session(&self) -> Option<(String, Session)> {
        if let Some(active_id) = self.active_tab.as_ref() {
            if let Some(tab) = self.tabs.iter().find(|tab| &tab.id == active_id) {
                if tab.kind == TabKind::Ssh {
                    if let Some(session) = tab.session.clone() {
                        return Some((tab.id.clone(), session));
                    }
                }
            }
        }
        if let Some(group_id) = self.active_group.as_ref() {
            if let Some(group) = self.tab_groups.iter().find(|g| &g.id == group_id) {
                let pane_tab_ids = group.pane_root.tab_ids();
                for tab in &self.tabs {
                    if pane_tab_ids.contains(&tab.id.as_str()) && tab.kind == TabKind::Ssh {
                        if let Some(session) = tab.session.clone() {
                            return Some((tab.id.clone(), session));
                        }
                    }
                }
            }
        }
        None
    }

    pub(crate) fn active_session_id(&self) -> Option<&str> {
        self.active_tab
            .as_ref()
            .and_then(|id| self.tabs.iter().find(|tab| &tab.id == id))
            .and_then(|tab| tab.session.as_ref())
            .map(|session| session.id.as_str())
    }

    pub(crate) fn session_detail(&self, session: &Session) -> String {
        match session.protocol.as_str() {
            "serial" => format!("Serial: {}@{}", session.host, session.baud_rate),
            "rdp" => {
                if session.user.is_empty() {
                    format!("RDP: {}:{}", session.host, session.port)
                } else if session.domain.is_empty() {
                    format!("RDP: {}@{}:{}", session.user, session.host, session.port)
                } else {
                    format!(
                        "RDP: {}\\{}@{}:{}",
                        session.domain, session.user, session.host, session.port
                    )
                }
            }
            _ => format!("{}@{}:{}", session.user, session.host, session.port),
        }
    }

    pub(crate) fn split_current_pane(&mut self, direction: &str, cx: &mut Context<Self>) {
        let previous_active_tab = self.active_tab.clone();
        tracing::info!(
            "[split] direction={} pane_root={:?} focused_path={:?} active_tab={:?} tabs={}",
            direction,
            self.pane_root,
            self.focused_pane_path,
            self.active_tab,
            self.tabs.len(),
        );
        let current_id = match self.pane_root.focused_tab_id(&self.focused_pane_path) {
            Some(id) if !id.is_empty() => id.to_string(),
            _ => return,
        };
        // Find current tab to clone its type/session.
        let (current_kind, current_session, local_cwd) = {
            let Some(current_tab) = self.tabs.iter().find(|t| t.id == current_id) else {
                return;
            };
            (
                current_tab.kind,
                current_tab.session.clone(),
                current_tab
                    .local_cwd
                    .clone()
                    .or_else(default_local_directory),
            )
        };
        let (shell, local_shell_fallback) = if current_kind == TabKind::Local {
            self.local_shell_for_launch()
        } else {
            (LocalTerminalShell::default(), false)
        };
        let new_id = Uuid::new_v4().to_string();
        let backend_events =
            crate::terminal::GuardedBackendEventSender::new(self.events_tx.clone());
        let mut tab = match current_kind {
            TabKind::Local => {
                let title = local_cwd
                    .as_deref()
                    .map(compact_local_path)
                    .unwrap_or_else(initial_local_title);
                // The split pane's dimensions are unknown until its first layout pass.
                let mut tab = TerminalTab::new_local(
                    new_id.clone(),
                    title,
                    crate::terminal::BackendTx::Pending,
                    backend_events.clone(),
                );
                tab.local_cwd = local_cwd;
                tab.set_text_encoding(self.config.local_terminal_encoding());
                tab
            }
            TabKind::Ssh => {
                let Some(session) = current_session else {
                    self.status = "cannot split: no session info".into();
                    cx.notify();
                    return;
                };
                let backend = ssh::spawn_ssh_terminal(
                    self.runtime.handle(),
                    new_id.clone(),
                    session.clone(),
                    (DEFAULT_COLS, DEFAULT_ROWS),
                    self.config.cache.ssh_report_directory,
                    self.host_key_verifier.clone(),
                    backend_events.clone(),
                );
                TerminalTab::new_ssh(new_id.clone(), &session, backend, backend_events.clone())
            }
            TabKind::Serial => {
                let Some(session) = current_session else {
                    self.status = "cannot split: no session info".into();
                    cx.notify();
                    return;
                };
                let backend = crate::backend::serial::spawn_serial_client(
                    self.runtime.handle(),
                    new_id.clone(),
                    session.clone(),
                    backend_events.clone(),
                );
                TerminalTab::new_serial(
                    new_id.clone(),
                    &session,
                    crate::terminal::BackendTx::Serial(backend),
                    backend_events,
                )
            }
            TabKind::Rdp => {
                let Some(session) = current_session else {
                    self.status = "cannot split: no session info".into();
                    cx.notify();
                    return;
                };
                let (initial_width, initial_height) = self.initial_rdp_dimensions(None);
                let (adj_w, adj_h) =
                    crate::backend::rdp::adjust_rdp_display_size(initial_width, initial_height);
                let backend = crate::backend::rdp::spawn_rdp_session(
                    crate::backend::rdp::RdpLaunchOptions {
                        tab_id: new_id.clone(),
                        session: session.clone(),
                        initial_width,
                        initial_height,
                        scale_factor: 100,
                        cert_verifier: self.rdp_cert_verifier.clone(),
                        events: backend_events.clone(),
                    },
                );
                self.rdp_surfaces.insert(
                    new_id.clone(),
                    crate::app::RdpSurfaceState {
                        last_requested_size: Some((u32::from(adj_w), u32::from(adj_h))),
                        ..Default::default()
                    },
                );
                TerminalTab::new_rdp(new_id.clone(), &session, backend, backend_events)
            }
        };
        tab.resize(DEFAULT_COLS, DEFAULT_ROWS);
        // Do NOT add to tab_groups — pane stays within the existing group
        self.tabs.push(tab);
        // Do NOT scroll tab bar or add tab bar entry

        let current_pane = PaneLayout::Single(current_id);
        let new_pane = PaneLayout::Single(new_id.clone());

        let split_layout = match direction {
            "left" | "right" => {
                let children = match direction {
                    "left" => vec![new_pane, current_pane],
                    _ => vec![current_pane, new_pane],
                };
                PaneLayout::Vertical(children, 0.5)
            }
            "up" | "down" => {
                let children = match direction {
                    "up" => vec![new_pane, current_pane],
                    _ => vec![current_pane, new_pane],
                };
                PaneLayout::Horizontal(children, 0.5)
            }
            _ => return,
        };

        self.pane_root
            .replace_at(&self.focused_pane_path, split_layout);
        self.sync_pane_root_to_group();
        // Update focused_pane_path: the new pane is at the indicated child index
        let parent_path = self.focused_pane_path.clone();
        let mut new_full_path = parent_path;
        if direction == "right" || direction == "down" {
            new_full_path.push(1);
        } else {
            new_full_path.push(0);
        }
        self.focused_pane_path = new_full_path;
        self.active_tab = Some(new_id);
        self.sync_sftp_to_active_tab();
        self.sync_system_tab_to_active_group();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.status = if local_shell_fallback {
            t!(
                "local_terminal_shell_fallback",
                terminal = local_terminal_shell_label(shell)
            )
            .to_string()
            .into()
        } else {
            "pane split".into()
        };
        tracing::info!(
            "[split] DONE: pane_root={:?} focused_path={:?} active_tab={:?} tabs={}",
            self.pane_root,
            self.focused_pane_path,
            self.active_tab,
            self.tabs.len(),
        );
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn focus_adjacent_pane(
        &mut self,
        direction: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_active_tab = self.active_tab.clone();
        let mut active_tab_changed = false;
        let path = self.focused_pane_path.clone();
        if let Some(new_path) = Self::find_adjacent_pane(&self.pane_root, &path, direction) {
            self.focused_pane_path = new_path;
            if let Some(id) = self.pane_root.focused_tab_id(&self.focused_pane_path) {
                let id_owned = id.to_string();
                let changed = self.active_tab.as_deref() != Some(id_owned.as_str());
                active_tab_changed = changed;
                self.active_tab = Some(id_owned);
                // Clear stale search state when switching to a different pane.
                if changed && self.search_active {
                    self.search_query.clear();
                    self.search_matches.clear();
                    self.search_current = 0;
                    self.search_target_tab = None;
                }
                if changed {
                    self.sync_sftp_to_active_tab();
                    self.sync_system_tab_to_active_group();
                }
            }
            cx.notify();
        } else if (direction == "left" || direction == "right") && self.tab_groups.len() > 1 {
            if let Some(current_group_id) = self.active_group.clone() {
                if let Some(current_idx) = self
                    .tab_groups
                    .iter()
                    .position(|g| g.id == current_group_id)
                {
                    let total_groups = self.tab_groups.len();
                    let target_idx = if direction == "left" {
                        if current_idx > 0 {
                            current_idx - 1
                        } else {
                            total_groups - 1
                        }
                    } else {
                        (current_idx + 1) % total_groups
                    };
                    let target_group_id = self.tab_groups[target_idx].id.clone();
                    self.activate_group(target_group_id, window, cx);
                    return;
                }
            }
        }
        if active_tab_changed {
            self.update_terminal_focus(previous_active_tab.as_deref());
        }
    }

    fn first_leaf_path(layout: &PaneLayout) -> Vec<usize> {
        match layout {
            PaneLayout::Single(_) => vec![],
            PaneLayout::Horizontal(children, _) | PaneLayout::Vertical(children, _) => {
                let mut path = vec![0];
                path.extend(Self::first_leaf_path(&children[0]));
                path
            }
        }
    }

    fn leaf_at_index(layout: &PaneLayout, index: usize) -> Vec<usize> {
        match layout {
            PaneLayout::Single(_) => vec![],
            PaneLayout::Horizontal(children, _) | PaneLayout::Vertical(children, _) => {
                if children.is_empty() {
                    return vec![];
                }
                let i = index.min(children.len() - 1);
                let mut path = vec![i];
                path.extend(Self::first_leaf_path(&children[i]));
                path
            }
        }
    }

    fn find_adjacent_pane(
        layout: &PaneLayout,
        path: &[usize],
        direction: &str,
    ) -> Option<Vec<usize>> {
        if path.is_empty() {
            return None;
        }
        match layout {
            PaneLayout::Single(_) => None,
            PaneLayout::Horizontal(children, _) | PaneLayout::Vertical(children, _) => {
                let is_horizontal = matches!(layout, PaneLayout::Horizontal(_, _));
                let idx = path[0];

                // Does this split level match the movement direction?
                let vert = direction == "up" || direction == "down";
                let horiz = direction == "left" || direction == "right";
                // PaneLayout::Horizontal renders as v_flex (vertical stack),
                // PaneLayout::Vertical renders as h_flex (horizontal row).
                // So for a Vertical (h_flex), h/l moves between children;
                // for a Horizontal (v_flex), j/k moves between children.
                let moves_in_this_split = (vert && is_horizontal) || (horiz && !is_horizontal);

                if path.len() == 1 {
                    // Direct child level
                    if moves_in_this_split {
                        let delta: i32 = if direction == "up" || direction == "left" {
                            -1
                        } else {
                            1
                        };
                        let new_idx = idx as i32 + delta;
                        if new_idx >= 0 && (new_idx as usize) < children.len() {
                            let mut path = vec![new_idx as usize];
                            path.extend(Self::first_leaf_path(&children[new_idx as usize]));
                            Some(path)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    // Recurse into child first
                    if let Some(mut child_path) =
                        Self::find_adjacent_pane(&children[idx], &path[1..], direction)
                    {
                        child_path.insert(0, idx);
                        Some(child_path)
                    } else if moves_in_this_split {
                        // Try sibling at this level
                        let delta: i32 = if direction == "up" || direction == "left" {
                            -1
                        } else {
                            1
                        };
                        let new_idx = idx as i32 + delta;
                        if new_idx >= 0 && (new_idx as usize) < children.len() {
                            let inner_idx = *path.get(1).unwrap_or(&0);
                            let mut path = vec![new_idx as usize];
                            path.extend(Self::leaf_at_index(
                                &children[new_idx as usize],
                                inner_idx,
                            ));
                            Some(path)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
        }
    }

    pub(crate) fn activate_group(
        &mut self,
        group_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_active_tab = self.active_tab.clone();
        // Save current group state
        if let Some(current_group_id) = self.active_group.clone() {
            if let Some(group) = self
                .tab_groups
                .iter_mut()
                .find(|g| g.id == current_group_id)
            {
                group.pane_root = self.pane_root.clone();
            }
        }
        // Load new group state
        if let Some((index, group)) = self
            .tab_groups
            .iter()
            .enumerate()
            .find(|(_, g)| g.id == group_id)
        {
            self.tabs_scroll_handle.scroll_to_item(index);
            self.pane_root = group.pane_root.clone();
            self.active_group = Some(group_id);
            if let Some(first_id) = group.pane_root.first_tab_id() {
                self.active_tab = Some(first_id.to_string());
                self.focus_pane_with_id(first_id.to_string());
            }
            self.focus_handle.focus(window, cx);
        }
        self.sync_sftp_to_active_tab();
        self.sync_system_tab_to_active_group();
        self.update_terminal_focus(previous_active_tab.as_deref());
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn reorder_tab_groups(
        &mut self,
        dragged_group_id: &str,
        target_group_id: &str,
        cx: &mut Context<Self>,
    ) {
        if dragged_group_id == target_group_id {
            return;
        }

        let Some(from_index) = self
            .tab_groups
            .iter()
            .position(|group| group.id == dragged_group_id)
        else {
            return;
        };
        let Some(mut target_index) = self
            .tab_groups
            .iter()
            .position(|group| group.id == target_group_id)
        else {
            return;
        };

        let dragged_group = self.tab_groups.remove(from_index);
        if from_index < target_index {
            target_index -= 1;
        }
        self.tab_groups.insert(target_index, dragged_group);
        self.save_tabs_state_background();
        cx.notify();
    }

    pub(crate) fn sync_pane_root_to_group(&mut self) {
        if let Some(group_id) = self.active_group.clone() {
            if let Some(group) = self.tab_groups.iter_mut().find(|g| g.id == group_id) {
                group.pane_root = self.pane_root.clone();
            }
        }
    }

    fn update_active_sftp_binding(&mut self, force: bool) {
        let Some(group_id) = self.active_group.clone() else {
            return;
        };
        let mut target = self.active_tab.as_ref().and_then(|active_id| {
            self.tabs
                .iter()
                .find(|tab| {
                    tab.id == *active_id && tab.kind == TabKind::Ssh && (tab.connected || force)
                })
                .and_then(|tab| tab.session.clone().map(|session| (tab.id.clone(), session)))
        });

        if target.is_none() {
            if let Some(group) = self.tab_groups.iter().find(|g| g.id == group_id) {
                let pane_tab_ids = group.pane_root.tab_ids();
                target = self
                    .tabs
                    .iter()
                    .find(|tab| {
                        pane_tab_ids.contains(&tab.id.as_str())
                            && tab.kind == TabKind::Ssh
                            && (tab.connected || force)
                    })
                    .and_then(|tab| tab.session.clone().map(|session| (tab.id.clone(), session)));
            }
        }

        let current_tab_id = self
            .tab_groups
            .iter()
            .find(|group| group.id == group_id)
            .and_then(|group| group.sftp_tab_id.clone());

        let group_has_ssh = self
            .tab_groups
            .iter()
            .find(|g| g.id == group_id)
            .map(|g| {
                let pane_tab_ids = g.pane_root.tab_ids();
                self.tabs
                    .iter()
                    .any(|t| pane_tab_ids.contains(&t.id.as_str()) && t.kind == TabKind::Ssh)
            })
            .unwrap_or(false);

        if target.is_none()
            && !force
            && group_has_ssh
            && (self.sftp_handles.contains_key(&group_id) || current_tab_id.is_some())
        {
            return;
        }

        let target_tab_id = target.as_ref().map(|(tab_id, _)| tab_id.as_str());
        let current_session_id = current_tab_id.as_ref().and_then(|tab_id| {
            self.tabs
                .iter()
                .find(|tab| tab.id == *tab_id)
                .and_then(|tab| tab.session.as_ref())
                .map(|session| session.id.clone())
        });
        let target_session_id = target.as_ref().map(|(_, session)| session.id.as_str());

        if !force {
            if current_tab_id.as_deref() == target_tab_id && target_tab_id.is_some() {
                return;
            }
            if current_session_id.as_deref() == target_session_id
                && target_session_id.is_some_and(|session_id| !session_id.is_empty())
                && self.sftp_handles.contains_key(&group_id)
            {
                return;
            }
        }

        if let Some(handle) = self.sftp_handles.remove(&group_id) {
            handle.close();
        }
        if let Some(group) = self
            .tab_groups
            .iter_mut()
            .find(|group| group.id == group_id)
        {
            group.sftp_tab_id = target.as_ref().map(|(tab_id, _)| tab_id.clone());
            group.sftp = target.as_ref().map(|_| connecting_sftp_state());
        }

        if let Some((tab_id, session)) = target {
            let handle = crate::sftp::spawn_sftp(
                self.runtime.handle(),
                tab_id,
                session,
                self.host_key_verifier.clone(),
                self.events_tx.clone(),
            );
            self.sftp_handles.insert(group_id, handle);
            self.pending_sftp_path_sync = Some("/".into());
            self.sftp_context_menu = None;
        }
    }

    pub(crate) fn sync_sftp_to_active_tab(&mut self) {
        self.check_terminal_directory = true;
        for group in &mut self.tab_groups {
            if let Some(sftp) = &mut group.sftp {
                if sftp.pending_sync.as_ref().is_some_and(|sync| {
                    Some(&group.id) != self.active_group.as_ref()
                        || Some(&sync.tab_id) != self.active_tab.as_ref()
                }) {
                    sftp.pending_sync = None;
                    sftp.last_terminal_directory = None;
                }
            }
        }
        self.update_active_sftp_binding(false);
    }

    pub(crate) fn restart_active_sftp(&mut self) {
        self.update_active_sftp_binding(true);
    }

    pub(crate) fn sync_system_tab_to_active_group(&mut self) {
        let active_group = self.active_group.as_ref().and_then(|group_id| {
            self.tab_groups.iter().find(|group| &group.id == group_id)
        });

        if let Some(current_sys_id) = &self.system_tab_id {
            if let Some(group) = active_group {
                let pane_tab_ids = group.pane_root.tab_ids();
                if pane_tab_ids.contains(&current_sys_id.as_str())
                    && self
                        .tabs
                        .iter()
                        .any(|t| &t.id == current_sys_id && t.kind == TabKind::Ssh && t.connected)
                {
                    return;
                }
            }
        }

        let new_id = self
            .active_tab
            .as_ref()
            .and_then(|id| {
                self.tabs
                    .iter()
                    .find(|tab| tab.id == *id && tab.kind == TabKind::Ssh)
                    .map(|tab| tab.id.clone())
            })
            .or_else(|| {
                active_group.and_then(|group| {
                    let pane_tab_ids = group.pane_root.tab_ids();
                    self.tabs
                        .iter()
                        .find(|tab| {
                            pane_tab_ids.contains(&tab.id.as_str())
                                && tab.kind == TabKind::Ssh
                                && tab.connected
                        })
                        .map(|tab| tab.id.clone())
                })
            });

        let active_ssh_tab = new_id
            .as_ref()
            .and_then(|id| self.tabs.iter().find(|tab| &tab.id == id && tab.kind == TabKind::Ssh));
        let active_ssh_status = active_ssh_tab.and_then(|tab| {
            (!tab.connected).then(|| {
                tab.disconnected_reason
                    .clone()
                    .unwrap_or_else(|| tab.status.clone())
            })
        });

        if self.system_tab_id != new_id {
            self.system_tab_id = new_id;
            self.remote_sample_in_flight = false;
            self.remote_processes_in_flight = false;
            self.remote_ports_in_flight = false;

            if let Some(status) = active_ssh_status {
                self.system_status = Some(status.clone().into());
                self.remote_process_status = Some(status.into());
                self.system = crate::system::SystemSnapshot::default();
                self.cpu_history.clear();
                self.net_rx_history.clear();
                self.net_tx_history.clear();
                self.remote_processes.clear();
                self.remote_ports.clear();
                self.last_applied_system_tab_id = self.system_tab_id.clone();
            } else {
                self.system_status = None;
            }

            self.request_active_system_snapshot();
            if self.active_dialog == Some(crate::app::DialogKind::Processes) {
                self.request_active_process_snapshot();
            }
            if self.active_dialog == Some(crate::app::DialogKind::Ports) {
                self.request_active_port_snapshot();
            }
        }
    }

    pub(crate) fn start_drag_split(&mut self, parent_path: Vec<usize>, event: &MouseDownEvent) {
        self.dragging_splitter = Some(parent_path);
        self.drag_split_origin = Some(event.position);
    }

    pub(crate) fn on_split_drag_move(&mut self, event: &MouseMoveEvent, window: &mut Window) {
        let Some(parent_path) = self.dragging_splitter.as_deref() else {
            return;
        };
        let Some(origin) = self.drag_split_origin else {
            return;
        };
        let total = window.viewport_size();
        let is_horizontal = Self::is_layout_horizontal_at(&self.pane_root, parent_path);
        let delta: f32 = if is_horizontal {
            (event.position.y - origin.y).into()
        } else {
            (event.position.x - origin.x).into()
        };
        let total_size: f32 = if is_horizontal {
            total.height.into()
        } else {
            total.width.into()
        };
        if delta.abs() < 5.0 {
            return; // dead zone
        }
        let ratio_delta = delta / total_size;
        Self::adjust_split_ratio(&mut self.pane_root, parent_path, ratio_delta);
        self.drag_split_origin = Some(event.position);
        self.sync_pane_root_to_group();
    }

    pub(crate) fn end_drag_split(&mut self) {
        self.dragging_splitter = None;
        self.drag_split_origin = None;
        self.save_tabs_state_background();
    }

    fn is_layout_horizontal_at(layout: &PaneLayout, path: &[usize]) -> bool {
        match (layout, path) {
            (PaneLayout::Horizontal(_, _), []) => true,
            (PaneLayout::Vertical(_, _), []) => false,
            (
                PaneLayout::Horizontal(children, _) | PaneLayout::Vertical(children, _),
                [first, rest @ ..],
            ) => children
                .get(*first)
                .is_some_and(|c| Self::is_layout_horizontal_at(c, rest)),
            _ => false,
        }
    }

    fn adjust_split_ratio(layout: &mut PaneLayout, path: &[usize], delta: f32) {
        if let PaneLayout::Horizontal(children, ratio) | PaneLayout::Vertical(children, ratio) =
            layout
        {
            if path.is_empty() {
                *ratio = (*ratio + delta).clamp(0.1, 0.9);
            } else {
                let (&first, rest) = path.split_first().unwrap();
                if let Some(child) = children.get_mut(first) {
                    Self::adjust_split_ratio(child, rest, delta);
                }
            }
        }
    }

    pub(crate) fn focus_pane_with_id(&mut self, tab_id: String) {
        let previous_active_tab = self.active_tab.clone();
        // Find the path to the given tab_id in the pane tree
        fn find_path(layout: &PaneLayout, target: &str, path: &mut Vec<usize>) -> bool {
            match layout {
                PaneLayout::Single(id) => id == target,
                PaneLayout::Horizontal(children, _) | PaneLayout::Vertical(children, _) => {
                    for (i, child) in children.iter().enumerate() {
                        path.push(i);
                        if find_path(child, target, path) {
                            return true;
                        }
                        path.pop();
                    }
                    false
                }
            }
        }
        let mut path = Vec::new();
        if find_path(&self.pane_root, &tab_id, &mut path) {
            let changed = self.active_tab.as_deref() != Some(tab_id.as_str());
            self.focused_pane_path = path;
            self.active_tab = Some(tab_id.clone());
            if let Some(title) = self
                .tabs
                .iter()
                .find(|tab| tab.id == tab_id && tab.kind == TabKind::Local)
                .map(|tab| tab.title.clone())
            {
                if let Some(group) = self
                    .tab_groups
                    .iter_mut()
                    .find(|group| group.pane_root.contains(&tab_id))
                {
                    group.title = title;
                }
            }
            // Clear stale search state when switching to a different pane.
            // The user can press Enter to re-search in the new pane.
            if changed && self.search_active {
                self.search_query.clear();
                self.search_matches.clear();
                self.search_current = 0;
                self.search_target_tab = None;
            }
            if changed {
                if !matches!(self.active_kind(), Some(TabKind::Ssh)) {
                    self.show_command_history = false;
                    self.selected_command_history.clear();
                }
                self.sync_sftp_to_active_tab();
                self.sync_system_tab_to_active_group();
            }
        }
        self.update_terminal_focus(previous_active_tab.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::parse_local_directory_title;

    #[test]
    fn font_step_labels_preserve_half_pixels() {
        let base = 12.0;
        assert_eq!(super::format_font_size(base), "12px");
        assert_eq!(
            super::format_font_size(base + super::FONT_SIZE_STEP),
            "12.5px"
        );
        assert_eq!(
            super::format_font_size(base - super::FONT_SIZE_STEP),
            "11.5px"
        );
    }

    #[test]
    fn local_directory_title_accepts_plain_and_base64_paths() {
        let path = "/tmp/ashell";
        let encoded = base64::engine::general_purpose::STANDARD.encode(path);

        assert_eq!(
            parse_local_directory_title(&format!("ASHELL_CWD:{path}"))
                .as_deref()
                .and_then(|path| path.to_str()),
            Some(path)
        );
        assert_eq!(
            parse_local_directory_title(&format!("ASHELL_CWD_B64:{encoded}"))
                .as_deref()
                .and_then(|path| path.to_str()),
            Some(path)
        );
    }

    #[test]
    fn local_directory_title_rejects_relative_paths() {
        assert!(parse_local_directory_title("ASHELL_CWD:relative/path").is_none());
        assert!(parse_local_directory_title("ASHELL_CWD_B64:not-base64").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn local_directory_title_accepts_windows_paths() {
        assert_eq!(
            parse_local_directory_title(r"ASHELL_CWD:C:\Users\alice")
                .and_then(|path| path.to_str().map(str::to_owned)),
            Some(r"C:\Users\alice".to_string())
        );
    }
}
