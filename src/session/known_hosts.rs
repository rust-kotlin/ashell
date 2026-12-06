use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use directories::BaseDirs;
use sha2::{Digest as _, Sha256};
use ssh_key::{
    Algorithm, HashAlg, PublicKey,
    known_hosts::{Entry, HostPatterns, Marker},
    public::KeyData,
};
use tokio::sync::oneshot;

const KNOWN_HOSTS_FILENAME: &str = "known_hosts";
const KNOWN_RDP_CERTS_FILENAME: &str = "known_rdp_certs";
static NEXT_VERIFICATION_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyProtocol {
    Ssh,
    Rdp,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct HostKeyTarget {
    pub(crate) host: String,
    pub(crate) port: u16,
}

impl HostKeyTarget {
    pub(crate) fn normalize(host: &str, port: u16) -> Self {
        let trimmed = host.trim();
        let unbracketed = trimmed
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(trimmed);
        Self {
            host: unbracketed.to_ascii_lowercase(),
            port,
        }
    }

    pub(crate) fn known_hosts_entry_name(&self) -> String {
        if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        }
    }

    pub(crate) fn display_addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHostKey {
    pub algorithm: String,
    pub fingerprint: String,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyPromptKind {
    Unknown,
    Changed { existing: Vec<RecordedHostKey> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyDecision {
    TrustAndSave,
    TrustOnce,
    Reject,
}

#[derive(Debug, Clone)]
pub struct HostKeyReply(Arc<Mutex<Option<oneshot::Sender<HostKeyDecision>>>>);

impl HostKeyReply {
    fn new(sender: oneshot::Sender<HostKeyDecision>) -> Self {
        Self(Arc::new(Mutex::new(Some(sender))))
    }

    pub fn respond(&self, decision: HostKeyDecision) {
        if let Some(sender) = self.0.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = sender.send(decision);
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostKeyVerificationRequest {
    pub id: u64,
    pub protocol: HostKeyProtocol,
    pub tab_id: String,
    pub session_name: String,
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint: String,
    pub detail: Option<String>,
    pub kind: HostKeyPromptKind,
    pub reply: HostKeyReply,
}

impl HostKeyVerificationRequest {
    pub fn display_addr(&self) -> String {
        HostKeyTarget::normalize(&self.host, self.port).display_addr()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HostKeyCheckOutcome {
    Trusted,
    ApprovedByUser,
    Rejected,
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StoreCheck {
    Matched,
    Revoked,
    Unknown,
    Changed { existing: Vec<RecordedHostKey> },
}

#[derive(Debug, Clone)]
struct ParsedKnownHostLine {
    line_number: usize,
    entry: Entry,
}

pub(crate) struct KnownHostsStore {
    path: Option<PathBuf>,
    session_trusted: HashMap<HostKeyTarget, Vec<KeyData>>,
    write_counter: u64,
}

impl KnownHostsStore {
    pub(crate) fn new_default() -> Self {
        let path = match Self::default_path() {
            Ok(path) => Some(path),
            Err(err) => {
                tracing::warn!("[ssh] failed to resolve independent known_hosts path: {err:#}");
                None
            }
        };
        Self {
            path,
            session_trusted: HashMap::new(),
            write_counter: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_path(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            session_trusted: HashMap::new(),
            write_counter: 0,
        }
    }

    fn default_path() -> Result<PathBuf> {
        let dirs = BaseDirs::new().context("could not determine user home directory")?;
        Ok(dirs
            .home_dir()
            .join(".config")
            .join("ashell")
            .join(KNOWN_HOSTS_FILENAME))
    }

    fn load_entries(&self) -> Vec<ParsedKnownHostLine> {
        let Some(path) = self.path.as_deref() else {
            return Vec::new();
        };
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(err) => {
                tracing::warn!("[ssh] failed to read known_hosts {}: {err}", path.display());
                return Vec::new();
            }
        };
        parse_known_hosts_lines(&content)
    }

    pub(crate) fn known_algorithms(&self, host: &str, port: u16) -> Vec<Algorithm> {
        let target = HostKeyTarget::normalize(host, port);
        let mut algorithms = Vec::new();

        if let Some(keys) = self.session_trusted.get(&target) {
            for key_data in keys {
                let algo = key_data.algorithm();
                if !algorithms.contains(&algo) {
                    algorithms.push(algo);
                }
            }
        }

        for parsed in self.load_entries() {
            if parsed.entry.marker().is_some() {
                continue;
            }
            if host_patterns_match(parsed.entry.host_patterns(), &target) {
                let algo = parsed.entry.public_key().algorithm();
                if !algorithms.contains(&algo) {
                    algorithms.push(algo);
                }
            }
        }

        algorithms
    }

    fn check(&self, host: &str, port: u16, key: &PublicKey) -> StoreCheck {
        let target = HostKeyTarget::normalize(host, port);
        let entries = self.load_entries();

        for parsed in &entries {
            if parsed.entry.marker() == Some(&Marker::Revoked)
                && host_patterns_match(parsed.entry.host_patterns(), &target)
                && parsed.entry.public_key().key_data() == key.key_data()
            {
                return StoreCheck::Revoked;
            }
        }

        if self
            .session_trusted
            .get(&target)
            .is_some_and(|keys| keys.iter().any(|stored| stored == key.key_data()))
        {
            return StoreCheck::Matched;
        }

        let mut existing = Vec::new();
        for parsed in &entries {
            if parsed.entry.marker().is_some() {
                continue;
            }
            if !host_patterns_match(parsed.entry.host_patterns(), &target) {
                continue;
            }
            if parsed.entry.public_key().key_data() == key.key_data() {
                return StoreCheck::Matched;
            }
            let recorded = RecordedHostKey {
                algorithm: parsed.entry.public_key().algorithm().to_string(),
                fingerprint: parsed
                    .entry
                    .public_key()
                    .fingerprint(HashAlg::Sha256)
                    .to_string(),
                line: parsed.line_number,
            };
            if !existing.iter().any(|item: &RecordedHostKey| {
                item.algorithm == recorded.algorithm && item.fingerprint == recorded.fingerprint
            }) {
                existing.push(recorded);
            }
        }

        if existing.is_empty() {
            StoreCheck::Unknown
        } else {
            StoreCheck::Changed { existing }
        }
    }

    fn trust_for_session(&mut self, host: &str, port: u16, key: &PublicKey) {
        let target = HostKeyTarget::normalize(host, port);
        let entry = self.session_trusted.entry(target).or_default();
        if !entry.iter().any(|existing| existing == key.key_data()) {
            entry.push(key.key_data().clone());
        }
    }

    fn trust_persistently(
        &mut self,
        host: &str,
        port: u16,
        key: &PublicKey,
        replace_existing: bool,
    ) -> Result<()> {
        let target = HostKeyTarget::normalize(host, port);
        let Some(path) = self.path.clone() else {
            return Err(anyhow::anyhow!("known_hosts storage path is unavailable"));
        };

        let existing_content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", path.display()));
            }
        };

        let sanitized_key = PublicKey::new(key.key_data().clone(), "");
        let key_text = sanitized_key
            .to_openssh()
            .context("encode SSH host public key")?;
        let new_line = format!("{} {}", target.known_hosts_entry_name(), key_text);

        let mut output_lines = Vec::new();
        let mut already_present = false;

        for raw_line in existing_content.lines() {
            if let Some(entry) = parse_single_known_host_line(raw_line) {
                if entry.marker().is_none() && host_patterns_match(entry.host_patterns(), &target) {
                    if entry.public_key().key_data() == key.key_data() {
                        already_present = true;
                        output_lines.push(raw_line.to_string());
                        continue;
                    }
                    if replace_existing {
                        if let Some(rewritten) = strip_target_from_entry(&entry, &target) {
                            output_lines.push(rewritten);
                        }
                        continue;
                    }
                }
            }
            output_lines.push(raw_line.to_string());
        }

        if !already_present {
            output_lines.push(new_line);
        }

        let mut serialized = output_lines.join("\n");
        if !serialized.is_empty() {
            serialized.push('\n');
        }

        self.write_counter = self.write_counter.wrapping_add(1);
        atomic_write_private_file(&path, serialized.as_bytes(), self.write_counter)?;

        if replace_existing {
            self.session_trusted.remove(&target);
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptOutcome {
    Accepted,
    Rejected,
}

struct VerifierState {
    store: KnownHostsStore,
    in_flight: HashMap<HostKeyTarget, Vec<oneshot::Sender<PromptOutcome>>>,
}

struct InFlightGuard {
    state: Arc<Mutex<VerifierState>>,
    target: HostKeyTarget,
    outcome: PromptOutcome,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let waiters = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight.remove(&self.target).unwrap_or_default()
        };
        for waiter in waiters {
            let _ = waiter.send(self.outcome);
        }
    }
}

enum CheckOrWait {
    Wait(oneshot::Receiver<PromptOutcome>),
    Prompt(HostKeyPromptKind),
}

#[derive(Clone)]
pub struct HostKeyVerifier {
    state: Arc<Mutex<VerifierState>>,
}

impl HostKeyVerifier {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(VerifierState {
                store: KnownHostsStore::new_default(),
                in_flight: HashMap::new(),
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_path(path: PathBuf) -> Self {
        Self {
            state: Arc::new(Mutex::new(VerifierState {
                store: KnownHostsStore::with_path(path),
                in_flight: HashMap::new(),
            })),
        }
    }

    pub(crate) fn known_algorithms(&self, host: &str, port: u16) -> Vec<Algorithm> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.store.known_algorithms(host, port)
    }

    #[cfg(test)]
    fn in_flight_waiter_count(&self, host: &str, port: u16) -> usize {
        let target = HostKeyTarget::normalize(host, port);
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight.get(&target).map_or(0, Vec::len)
    }

    pub(crate) async fn verify<F>(
        &self,
        tab_id: &str,
        session_name: &str,
        host: &str,
        port: u16,
        key: &PublicKey,
        mut send_prompt: F,
    ) -> HostKeyCheckOutcome
    where
        F: FnMut(HostKeyVerificationRequest) -> bool,
    {
        let target = HostKeyTarget::normalize(host, port);

        loop {
            let action = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.store.check(host, port, key) {
                    StoreCheck::Matched => return HostKeyCheckOutcome::Trusted,
                    StoreCheck::Revoked => return HostKeyCheckOutcome::Revoked,
                    StoreCheck::Unknown => {
                        if let Some(waiters) = state.in_flight.get_mut(&target) {
                            let (tx, rx) = oneshot::channel();
                            waiters.push(tx);
                            CheckOrWait::Wait(rx)
                        } else {
                            state.in_flight.insert(target.clone(), Vec::new());
                            CheckOrWait::Prompt(HostKeyPromptKind::Unknown)
                        }
                    }
                    StoreCheck::Changed { existing } => {
                        if let Some(waiters) = state.in_flight.get_mut(&target) {
                            let (tx, rx) = oneshot::channel();
                            waiters.push(tx);
                            CheckOrWait::Wait(rx)
                        } else {
                            state.in_flight.insert(target.clone(), Vec::new());
                            CheckOrWait::Prompt(HostKeyPromptKind::Changed { existing })
                        }
                    }
                }
            };

            match action {
                CheckOrWait::Wait(rx) => match rx.await {
                    Ok(PromptOutcome::Accepted) => continue,
                    Ok(PromptOutcome::Rejected) | Err(_) => return HostKeyCheckOutcome::Rejected,
                },
                CheckOrWait::Prompt(kind) => {
                    let mut guard = InFlightGuard {
                        state: Arc::clone(&self.state),
                        target: target.clone(),
                        outcome: PromptOutcome::Rejected,
                    };
                    let is_changed = matches!(kind, HostKeyPromptKind::Changed { .. });
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let request = HostKeyVerificationRequest {
                        id: NEXT_VERIFICATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
                        protocol: HostKeyProtocol::Ssh,
                        tab_id: tab_id.to_string(),
                        session_name: session_name.to_string(),
                        host: host.trim().to_string(),
                        port,
                        algorithm: key.algorithm().to_string(),
                        fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
                        detail: None,
                        kind,
                        reply: HostKeyReply::new(reply_tx),
                    };

                    if !send_prompt(request) {
                        return HostKeyCheckOutcome::Rejected;
                    }

                    match reply_rx.await {
                        Ok(HostKeyDecision::TrustAndSave) => {
                            let save_result = {
                                let mut state =
                                    self.state.lock().unwrap_or_else(|e| e.into_inner());
                                state.store.trust_for_session(host, port, key);
                                state.store.trust_persistently(host, port, key, is_changed)
                            };
                            if let Err(err) = save_result {
                                tracing::warn!(
                                    "[ssh] failed to persist host key for {}:{}: {err:#}",
                                    host,
                                    port
                                );
                            }
                            guard.outcome = PromptOutcome::Accepted;
                            drop(guard);
                            return HostKeyCheckOutcome::ApprovedByUser;
                        }
                        Ok(HostKeyDecision::TrustOnce) => {
                            {
                                let mut state =
                                    self.state.lock().unwrap_or_else(|e| e.into_inner());
                                state.store.trust_for_session(host, port, key);
                            }
                            guard.outcome = PromptOutcome::Accepted;
                            drop(guard);
                            return HostKeyCheckOutcome::ApprovedByUser;
                        }
                        Ok(HostKeyDecision::Reject) | Err(_) => {
                            return HostKeyCheckOutcome::Rejected;
                        }
                    }
                }
            }
        }
    }
}

fn parse_known_hosts_lines(content: &str) -> Vec<ParsedKnownHostLine> {
    let mut entries = Vec::new();
    for (index, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        match parse_single_known_host_line(raw_line) {
            Some(entry) => entries.push(ParsedKnownHostLine {
                line_number: index + 1,
                entry,
            }),
            None => {
                tracing::warn!("[ssh] ignoring malformed known_hosts line {}", index + 1);
            }
        }
    }
    entries
}

fn parse_single_known_host_line(raw_line: &str) -> Option<Entry> {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    // Normalize runs of tabs/spaces between marker, host patterns, and key so
    // `ssh_key::known_hosts::Entry` parses tab-separated entries cleanly too.
    let mut parts = trimmed.split_whitespace();
    let first = parts.next()?;
    let (marker_str, hosts_str) = if first.starts_with('@') {
        (Some(first), parts.next()?)
    } else {
        (None, first)
    };
    let key_type = parts.next()?;
    let key_base64 = parts.next()?;

    let mut normalized = String::new();
    if let Some(marker) = marker_str {
        normalized.push_str(marker);
        normalized.push(' ');
    }
    normalized.push_str(hosts_str);
    normalized.push(' ');
    normalized.push_str(key_type);
    normalized.push(' ');
    normalized.push_str(key_base64);

    normalized.parse::<Entry>().ok()
}

fn strip_target_from_entry(entry: &Entry, target: &HostKeyTarget) -> Option<String> {
    let HostPatterns::Patterns(patterns) = entry.host_patterns() else {
        return None;
    };
    let remaining: Vec<&str> = patterns
        .iter()
        .map(String::as_str)
        .filter(|pattern| {
            let trimmed = pattern.trim();
            if trimmed.starts_with('!') {
                true
            } else {
                !single_host_pattern_matches(trimmed, target)
            }
        })
        .collect();
    if !remaining.iter().any(|pattern| !pattern.starts_with('!')) {
        return None;
    }
    let key_text = PublicKey::new(entry.public_key().key_data().clone(), "")
        .to_openssh()
        .ok()?;
    Some(format!("{} {}", remaining.join(","), key_text))
}

fn host_patterns_match(patterns: &HostPatterns, target: &HostKeyTarget) -> bool {
    let HostPatterns::Patterns(list) = patterns else {
        return false;
    };

    let mut matched_positive = false;
    for raw_pattern in list {
        let pattern = raw_pattern.trim();
        if pattern.is_empty() {
            continue;
        }
        if let Some(negated) = pattern.strip_prefix('!') {
            if single_host_pattern_matches(negated, target) {
                return false;
            }
        } else if single_host_pattern_matches(pattern, target) {
            matched_positive = true;
        }
    }
    matched_positive
}

fn single_host_pattern_matches(pattern: &str, target: &HostKeyTarget) -> bool {
    let pattern = pattern.trim();
    if let Some(rest) = pattern.strip_prefix('[') {
        let Some((host_pattern, port_str)) = rest.rsplit_once("]:") else {
            return false;
        };
        let Ok(pattern_port) = port_str.parse::<u16>() else {
            return false;
        };
        return pattern_port == target.port
            && glob_match(&host_pattern.to_ascii_lowercase(), &target.host);
    }

    target.port == 22 && glob_match(&pattern.to_ascii_lowercase(), &target.host)
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < txt.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == txt[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }

    pi == pat.len()
}

fn atomic_write_private_file(path: &Path, bytes: &[u8], counter: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create directory {}", parent.display()))?;
    }

    let base_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(KNOWN_HOSTS_FILENAME);
    let tmp_name = format!(".{base_name}.tmp.{}.{counter}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let write_result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp_path)
            .with_context(|| format!("create temporary file {}", tmp_path.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp_path.display()))?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(rename_err) = fs::rename(&tmp_path, path) {
        #[cfg(target_os = "windows")]
        {
            if path.exists() {
                let _ = fs::remove_file(path);
                if fs::rename(&tmp_path, path).is_ok() {
                    return Ok(());
                }
            }
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(rename_err)
            .with_context(|| format!("replace {} with temporary file", path.display()));
    }

    Ok(())
}

pub fn sha256_cert_fingerprint(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
}

struct RdpCertStore {
    path: Option<PathBuf>,
    session_trusted: HashMap<HostKeyTarget, Vec<String>>,
    write_counter: u64,
}

impl RdpCertStore {
    fn new_default() -> Self {
        let path = match Self::default_path() {
            Ok(path) => Some(path),
            Err(err) => {
                tracing::warn!("[rdp] failed to resolve known_rdp_certs path: {err:#}");
                None
            }
        };
        Self {
            path,
            session_trusted: HashMap::new(),
            write_counter: 0,
        }
    }

    #[cfg(test)]
    fn with_path(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            session_trusted: HashMap::new(),
            write_counter: 0,
        }
    }

    fn default_path() -> Result<PathBuf> {
        let dirs = BaseDirs::new().context("could not determine user home directory")?;
        Ok(dirs
            .home_dir()
            .join(".config")
            .join("ashell")
            .join(KNOWN_RDP_CERTS_FILENAME))
    }

    fn entry_key(target: &HostKeyTarget) -> String {
        target.display_addr()
    }

    fn load_entries(&self) -> Vec<(usize, String, String)> {
        let Some(path) = self.path.as_deref() else {
            return Vec::new();
        };
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(err) => {
                tracing::warn!(
                    "[rdp] failed to read known_rdp_certs {}: {err}",
                    path.display()
                );
                return Vec::new();
            }
        };
        let mut entries = Vec::new();
        for (index, raw_line) in content.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            let Some(endpoint) = parts.next() else {
                continue;
            };
            let Some(fingerprint) = parts.next() else {
                continue;
            };
            entries.push((
                index + 1,
                endpoint.to_ascii_lowercase(),
                fingerprint.to_string(),
            ));
        }
        entries
    }

    fn check(&self, host: &str, port: u16, fingerprint: &str) -> StoreCheck {
        let target = HostKeyTarget::normalize(host, port);
        if self
            .session_trusted
            .get(&target)
            .is_some_and(|fps| fps.iter().any(|stored| stored == fingerprint))
        {
            return StoreCheck::Matched;
        }

        let expected_key = Self::entry_key(&target);
        let mut existing = Vec::new();
        for (line, endpoint, stored_fp) in self.load_entries() {
            if endpoint != expected_key {
                continue;
            }
            if stored_fp == fingerprint {
                return StoreCheck::Matched;
            }
            if !existing
                .iter()
                .any(|item: &RecordedHostKey| item.fingerprint == stored_fp)
            {
                existing.push(RecordedHostKey {
                    algorithm: "X.509 TLS".to_string(),
                    fingerprint: stored_fp,
                    line,
                });
            }
        }

        if existing.is_empty() {
            StoreCheck::Unknown
        } else {
            StoreCheck::Changed { existing }
        }
    }

    fn trust_for_session(&mut self, host: &str, port: u16, fingerprint: &str) {
        let target = HostKeyTarget::normalize(host, port);
        let entry = self.session_trusted.entry(target).or_default();
        if !entry.iter().any(|stored| stored == fingerprint) {
            entry.push(fingerprint.to_string());
        }
    }

    fn trust_persistently(
        &mut self,
        host: &str,
        port: u16,
        fingerprint: &str,
        replace_existing: bool,
    ) -> Result<()> {
        let target = HostKeyTarget::normalize(host, port);
        let Some(path) = self.path.clone() else {
            return Err(anyhow::anyhow!(
                "known_rdp_certs storage path is unavailable"
            ));
        };
        let existing_content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                return Err(err).with_context(|| format!("read {}", path.display()));
            }
        };

        let expected_key = Self::entry_key(&target);
        let new_line = format!("{expected_key} {fingerprint}");
        let mut output_lines = Vec::new();
        let mut already_present = false;

        for raw_line in existing_content.lines() {
            let trimmed = raw_line.trim();
            let mut parts = trimmed.split_whitespace();
            if let (Some(endpoint), Some(stored_fp)) = (parts.next(), parts.next())
                && !trimmed.starts_with('#')
                && endpoint.eq_ignore_ascii_case(&expected_key)
            {
                if stored_fp == fingerprint {
                    already_present = true;
                    output_lines.push(raw_line.to_string());
                    continue;
                }
                if replace_existing {
                    continue;
                }
            }
            output_lines.push(raw_line.to_string());
        }

        if !already_present {
            output_lines.push(new_line);
        }

        let mut serialized = output_lines.join("\n");
        if !serialized.is_empty() {
            serialized.push('\n');
        }

        self.write_counter = self.write_counter.wrapping_add(1);
        atomic_write_private_file(&path, serialized.as_bytes(), self.write_counter)?;

        if replace_existing {
            self.session_trusted.remove(&target);
        }

        Ok(())
    }
}

struct RdpCertVerifierState {
    store: RdpCertStore,
    in_flight: HashMap<HostKeyTarget, Vec<oneshot::Sender<PromptOutcome>>>,
}

struct RdpInFlightGuard {
    state: Arc<Mutex<RdpCertVerifierState>>,
    target: HostKeyTarget,
    outcome: PromptOutcome,
}

impl Drop for RdpInFlightGuard {
    fn drop(&mut self) {
        let waiters = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight.remove(&self.target).unwrap_or_default()
        };
        for waiter in waiters {
            let _ = waiter.send(self.outcome);
        }
    }
}

#[derive(Clone)]
pub struct RdpCertVerifier {
    state: Arc<Mutex<RdpCertVerifierState>>,
}

pub(crate) struct RdpCertCheckContext<'a> {
    pub(crate) tab_id: &'a str,
    pub(crate) session_name: &'a str,
    pub(crate) host: &'a str,
    pub(crate) port: u16,
    pub(crate) cert_der: &'a [u8],
    pub(crate) validation_error: &'a str,
}

impl RdpCertVerifier {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(RdpCertVerifierState {
                store: RdpCertStore::new_default(),
                in_flight: HashMap::new(),
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_path(path: PathBuf) -> Self {
        Self {
            state: Arc::new(Mutex::new(RdpCertVerifierState {
                store: RdpCertStore::with_path(path),
                in_flight: HashMap::new(),
            })),
        }
    }

    pub(crate) async fn verify<F>(
        &self,
        ctx: RdpCertCheckContext<'_>,
        mut send_prompt: F,
    ) -> HostKeyCheckOutcome
    where
        F: FnMut(HostKeyVerificationRequest) -> bool,
    {
        let RdpCertCheckContext {
            tab_id,
            session_name,
            host,
            port,
            cert_der,
            validation_error,
        } = ctx;
        let fingerprint = sha256_cert_fingerprint(cert_der);
        let target = HostKeyTarget::normalize(host, port);

        loop {
            let action = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.store.check(host, port, &fingerprint) {
                    StoreCheck::Matched => return HostKeyCheckOutcome::Trusted,
                    StoreCheck::Revoked => return HostKeyCheckOutcome::Revoked,
                    StoreCheck::Unknown => {
                        if let Some(waiters) = state.in_flight.get_mut(&target) {
                            let (tx, rx) = oneshot::channel();
                            waiters.push(tx);
                            CheckOrWait::Wait(rx)
                        } else {
                            state.in_flight.insert(target.clone(), Vec::new());
                            CheckOrWait::Prompt(HostKeyPromptKind::Unknown)
                        }
                    }
                    StoreCheck::Changed { existing } => {
                        if let Some(waiters) = state.in_flight.get_mut(&target) {
                            let (tx, rx) = oneshot::channel();
                            waiters.push(tx);
                            CheckOrWait::Wait(rx)
                        } else {
                            state.in_flight.insert(target.clone(), Vec::new());
                            CheckOrWait::Prompt(HostKeyPromptKind::Changed { existing })
                        }
                    }
                }
            };

            match action {
                CheckOrWait::Wait(rx) => match rx.await {
                    Ok(PromptOutcome::Accepted) => continue,
                    Ok(PromptOutcome::Rejected) | Err(_) => return HostKeyCheckOutcome::Rejected,
                },
                CheckOrWait::Prompt(kind) => {
                    let mut guard = RdpInFlightGuard {
                        state: Arc::clone(&self.state),
                        target: target.clone(),
                        outcome: PromptOutcome::Rejected,
                    };
                    let is_changed = matches!(kind, HostKeyPromptKind::Changed { .. });
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let detail = validation_error.trim();
                    let request = HostKeyVerificationRequest {
                        id: NEXT_VERIFICATION_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
                        protocol: HostKeyProtocol::Rdp,
                        tab_id: tab_id.to_string(),
                        session_name: session_name.to_string(),
                        host: host.trim().to_string(),
                        port,
                        algorithm: "X.509 TLS".to_string(),
                        fingerprint: fingerprint.clone(),
                        detail: (!detail.is_empty()).then(|| detail.to_string()),
                        kind,
                        reply: HostKeyReply::new(reply_tx),
                    };

                    if !send_prompt(request) {
                        return HostKeyCheckOutcome::Rejected;
                    }

                    match reply_rx.await {
                        Ok(HostKeyDecision::TrustAndSave) => {
                            let save_result = {
                                let mut state =
                                    self.state.lock().unwrap_or_else(|e| e.into_inner());
                                state.store.trust_for_session(host, port, &fingerprint);
                                state
                                    .store
                                    .trust_persistently(host, port, &fingerprint, is_changed)
                            };
                            if let Err(err) = save_result {
                                tracing::warn!(
                                    "[rdp] failed to persist TLS cert for {}:{}: {err:#}",
                                    host,
                                    port
                                );
                            }
                            guard.outcome = PromptOutcome::Accepted;
                            drop(guard);
                            return HostKeyCheckOutcome::ApprovedByUser;
                        }
                        Ok(HostKeyDecision::TrustOnce) => {
                            {
                                let mut state =
                                    self.state.lock().unwrap_or_else(|e| e.into_inner());
                                state.store.trust_for_session(host, port, &fingerprint);
                            }
                            guard.outcome = PromptOutcome::Accepted;
                            drop(guard);
                            return HostKeyCheckOutcome::ApprovedByUser;
                        }
                        Ok(HostKeyDecision::Reject) | Err(_) => {
                            return HostKeyCheckOutcome::Rejected;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use ssh_key::{Algorithm, PublicKey, public::Ed25519PublicKey};

    use super::{
        HostKeyCheckOutcome, HostKeyDecision, HostKeyPromptKind, HostKeyVerifier, KnownHostsStore,
        StoreCheck,
    };

    fn test_ed25519_key(seed: u8) -> PublicKey {
        PublicKey::from(Ed25519PublicKey([seed; 32]))
    }

    #[test]
    fn stores_matches_and_replaces_host_keys_by_host_and_port() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let mut store = KnownHostsStore::with_path(path.clone());

        let key1 = test_ed25519_key(1);
        let key2 = test_ed25519_key(2);

        assert_eq!(store.check("Example.COM", 22, &key1), StoreCheck::Unknown);
        store
            .trust_persistently("Example.COM", 22, &key1, false)
            .unwrap();
        assert_eq!(store.check("example.com", 22, &key1), StoreCheck::Matched);
        // Non-standard port is distinct from port 22.
        assert_eq!(store.check("example.com", 2222, &key1), StoreCheck::Unknown);

        // Different key on same host:port triggers Changed with previous fingerprint.
        match store.check("example.com", 22, &key2) {
            StoreCheck::Changed { existing } => {
                assert_eq!(existing.len(), 1);
                assert_eq!(existing[0].algorithm, "ssh-ed25519");
                assert_eq!(
                    existing[0].fingerprint,
                    key1.fingerprint(ssh_key::HashAlg::Sha256).to_string()
                );
            }
            other => panic!("expected Changed, got {other:?}"),
        }

        // Replacing updates the stored key cleanly.
        store
            .trust_persistently("example.com", 22, &key2, true)
            .unwrap();
        assert_eq!(store.check("example.com", 22, &key2), StoreCheck::Matched);
        assert!(matches!(
            store.check("example.com", 22, &key1),
            StoreCheck::Changed { .. }
        ));

        // Non-default port uses [host]:port notation.
        store
            .trust_persistently("example.com", 2222, &key1, false)
            .unwrap();
        assert_eq!(store.check("example.com", 2222, &key1), StoreCheck::Matched);
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("[example.com]:2222 "));
        assert_eq!(
            store.known_algorithms("example.com", 2222),
            vec![Algorithm::Ed25519]
        );
    }

    #[test]
    fn preserves_unrelated_hosts_when_replacing_multi_host_entry_and_respects_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let key1 = test_ed25519_key(10);
        let key2 = test_ed25519_key(20);
        let revoked_key = test_ed25519_key(99);

        let initial = format!(
            "# comment\nalpha.example,beta.example {}\n@revoked gamma.example {}\nnot a valid line\n",
            key1.to_openssh().unwrap(),
            revoked_key.to_openssh().unwrap(),
        );
        std::fs::write(&path, initial).unwrap();

        let mut store = KnownHostsStore::with_path(path);
        assert_eq!(
            store.check("gamma.example", 22, &revoked_key),
            StoreCheck::Revoked
        );
        assert_eq!(store.check("alpha.example", 22, &key1), StoreCheck::Matched);
        assert_eq!(store.check("beta.example", 22, &key1), StoreCheck::Matched);

        store
            .trust_persistently("alpha.example", 22, &key2, true)
            .unwrap();
        assert_eq!(store.check("alpha.example", 22, &key2), StoreCheck::Matched);
        assert_eq!(store.check("beta.example", 22, &key1), StoreCheck::Matched);
    }

    #[test]
    fn session_trust_does_not_write_to_disk_and_matches_exact_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let mut store = KnownHostsStore::with_path(path.clone());
        let key1 = test_ed25519_key(3);
        let key2 = test_ed25519_key(4);

        store.trust_for_session("10.0.0.5", 22, &key1);
        assert!(!path.exists());
        assert_eq!(store.check("10.0.0.5", 22, &key1), StoreCheck::Matched);
        assert_eq!(store.check("10.0.0.5", 22, &key2), StoreCheck::Unknown);
    }

    #[test]
    fn concurrent_verifications_for_same_host_coalesce_into_one_prompt() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let verifier = HostKeyVerifier::with_path(dir.path().join("known_hosts"));
            let key = test_ed25519_key(7);
            let prompts = Arc::new(AtomicUsize::new(0));
            let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel();

            let v1 = verifier.clone();
            let k1 = key.clone();
            let p1 = Arc::clone(&prompts);
            let tx1 = prompt_tx.clone();
            let task1 = tokio::spawn(async move {
                v1.verify("tab-1", "prod", "10.1.1.1", 22, &k1, |req| {
                    p1.fetch_add(1, Ordering::SeqCst);
                    tx1.send(req).is_ok()
                })
                .await
            });

            let req = prompt_rx.recv().await.unwrap();
            assert_eq!(req.kind, HostKeyPromptKind::Unknown);

            // Second concurrent connection (e.g. SFTP) waits on the first prompt.
            let v2 = verifier.clone();
            let k2 = key.clone();
            let p2 = Arc::clone(&prompts);
            let tx2 = prompt_tx.clone();
            let task2 = tokio::spawn(async move {
                v2.verify("tab-1", "prod", "10.1.1.1", 22, &k2, |req| {
                    p2.fetch_add(1, Ordering::SeqCst);
                    tx2.send(req).is_ok()
                })
                .await
            });

            while verifier.in_flight_waiter_count("10.1.1.1", 22) < 1 {
                tokio::task::yield_now().await;
            }
            req.reply.respond(HostKeyDecision::TrustOnce);

            let (r1, r2) = tokio::join!(task1, task2);
            assert_eq!(r1.unwrap(), HostKeyCheckOutcome::ApprovedByUser);
            assert_eq!(r2.unwrap(), HostKeyCheckOutcome::Trusted);
            assert_eq!(prompts.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn rejecting_first_prompt_also_rejects_waiting_connection_without_reprompting() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let verifier = HostKeyVerifier::with_path(dir.path().join("known_hosts"));
            let key = test_ed25519_key(8);
            let prompts = Arc::new(AtomicUsize::new(0));
            let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel();

            let v1 = verifier.clone();
            let k1 = key.clone();
            let p1 = Arc::clone(&prompts);
            let tx1 = prompt_tx.clone();
            let task1 = tokio::spawn(async move {
                v1.verify("tab-1", "prod", "10.1.1.2", 22, &k1, |req| {
                    p1.fetch_add(1, Ordering::SeqCst);
                    tx1.send(req).is_ok()
                })
                .await
            });

            let req = prompt_rx.recv().await.unwrap();

            let v2 = verifier.clone();
            let k2 = key.clone();
            let p2 = Arc::clone(&prompts);
            let tx2 = prompt_tx.clone();
            let task2 = tokio::spawn(async move {
                v2.verify("tab-1", "prod", "10.1.1.2", 22, &k2, |req| {
                    p2.fetch_add(1, Ordering::SeqCst);
                    tx2.send(req).is_ok()
                })
                .await
            });

            while verifier.in_flight_waiter_count("10.1.1.2", 22) < 1 {
                tokio::task::yield_now().await;
            }
            req.reply.respond(HostKeyDecision::Reject);

            let (r1, r2) = tokio::join!(task1, task2);
            assert_eq!(r1.unwrap(), HostKeyCheckOutcome::Rejected);
            assert_eq!(r2.unwrap(), HostKeyCheckOutcome::Rejected);
            assert_eq!(prompts.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn second_connection_with_mismatched_key_still_prompts_after_first_is_trusted() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let verifier = HostKeyVerifier::with_path(dir.path().join("known_hosts"));
            let key1 = test_ed25519_key(11);
            let key2 = test_ed25519_key(12);
            let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel();

            let v1 = verifier.clone();
            let tx1 = prompt_tx.clone();
            let task1 = tokio::spawn(async move {
                v1.verify("tab-1", "prod", "10.1.1.3", 22, &key1, |req| {
                    tx1.send(req).is_ok()
                })
                .await
            });

            let req1 = prompt_rx.recv().await.unwrap();
            assert_eq!(req1.kind, HostKeyPromptKind::Unknown);

            // Second connection arrives with a DIFFERENT key (potential MITM).
            let v2 = verifier.clone();
            let tx2 = prompt_tx.clone();
            let task2 = tokio::spawn(async move {
                v2.verify("tab-1", "prod", "10.1.1.3", 22, &key2, |req| {
                    tx2.send(req).is_ok()
                })
                .await
            });

            while verifier.in_flight_waiter_count("10.1.1.3", 22) < 1 {
                tokio::task::yield_now().await;
            }
            req1.reply.respond(HostKeyDecision::TrustAndSave);
            assert_eq!(task1.await.unwrap(), HostKeyCheckOutcome::ApprovedByUser);

            // Second connection must NOT blindly trust key2; it must raise Changed!
            let req2 = prompt_rx.recv().await.unwrap();
            assert!(matches!(req2.kind, HostKeyPromptKind::Changed { .. }));
            req2.reply.respond(HostKeyDecision::Reject);
            assert_eq!(task2.await.unwrap(), HostKeyCheckOutcome::Rejected);
        });
    }

    #[test]
    fn rdp_cert_verifier_persists_trusts_and_detects_changed_certs() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("known_rdp_certs");
            let verifier = super::RdpCertVerifier::with_path(path.clone());
            let cert_v1 = b"mock-x509-der-certificate-v1";
            let cert_v2 = b"mock-x509-der-certificate-v2";

            // 1. Unknown cert -> prompts with Rdp protocol & detail -> TrustAndSave
            let outcome = verifier
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-1",
                        session_name: "win-desktop",
                        host: "desktop.example.test",
                        port: 3389,
                        cert_der: cert_v1,
                        validation_error: "self-signed certificate",
                    },
                    |req| {
                        assert_eq!(req.protocol, super::HostKeyProtocol::Rdp);
                        assert_eq!(req.kind, HostKeyPromptKind::Unknown);
                        assert_eq!(req.detail.as_deref(), Some("self-signed certificate"));
                        assert_eq!(req.fingerprint, super::sha256_cert_fingerprint(cert_v1));
                        req.reply.respond(HostKeyDecision::TrustAndSave);
                        true
                    },
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::ApprovedByUser);

            // File must exist with private permissions on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }

            // 2. Fresh verifier instance auto-trusts saved fingerprint without prompting.
            let reloaded = super::RdpCertVerifier::with_path(path.clone());
            let outcome = reloaded
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-2",
                        session_name: "win-desktop",
                        host: "desktop.example.test",
                        port: 3389,
                        cert_der: cert_v1,
                        validation_error: "",
                    },
                    |_| panic!("saved RDP certificate must not prompt again"),
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::Trusted);

            // 3. Different cert triggers Changed prompt -> Replace & Trust updates disk cleanly.
            let outcome = reloaded
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-3",
                        session_name: "win-desktop",
                        host: "desktop.example.test",
                        port: 3389,
                        cert_der: cert_v2,
                        validation_error: "",
                    },
                    |req| {
                        assert_eq!(req.protocol, super::HostKeyProtocol::Rdp);
                        assert_eq!(req.detail, None);
                        match &req.kind {
                            HostKeyPromptKind::Changed { existing } => {
                                assert_eq!(existing.len(), 1);
                                assert_eq!(
                                    existing[0].fingerprint,
                                    super::sha256_cert_fingerprint(cert_v1)
                                );
                            }
                            other => panic!("expected Changed prompt, got {other:?}"),
                        }
                        req.reply.respond(HostKeyDecision::TrustAndSave);
                        true
                    },
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::ApprovedByUser);

            // Reloaded file has only v2 now.
            let saved_text = std::fs::read_to_string(&path).unwrap();
            assert!(!saved_text.contains(&super::sha256_cert_fingerprint(cert_v1)));
            assert!(saved_text.contains(&super::sha256_cert_fingerprint(cert_v2)));

            // 4. Bare IPv6 and bracketed IPv6 map to the exact same stored trust entry.
            let outcome = reloaded
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-4",
                        session_name: "ipv6-win",
                        host: "2001:db8::1",
                        port: 3389,
                        cert_der: cert_v1,
                        validation_error: "",
                    },
                    |req| {
                        assert_eq!(req.display_addr(), "[2001:db8::1]:3389");
                        req.reply.respond(HostKeyDecision::TrustAndSave);
                        true
                    },
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::ApprovedByUser);

            let outcome = reloaded
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-5",
                        session_name: "ipv6-win",
                        host: "[2001:db8::1]",
                        port: 3389,
                        cert_der: cert_v1,
                        validation_error: "",
                    },
                    |_| panic!("bracketed IPv6 must match bare IPv6 trust entry"),
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::Trusted);
        });
    }

    #[test]
    fn rdp_cert_verifier_trust_once_does_not_persist_and_reject_denies() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("known_rdp_certs");
            let verifier = super::RdpCertVerifier::with_path(path.clone());
            let cert_once = b"mock-x509-der-once";
            let cert_reject = b"mock-x509-der-reject";

            let outcome = verifier
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-1",
                        session_name: "temp",
                        host: "198.51.100.20",
                        port: 3389,
                        cert_der: cert_once,
                        validation_error: "untrusted root",
                    },
                    |req| {
                        req.reply.respond(HostKeyDecision::TrustOnce);
                        true
                    },
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::ApprovedByUser);
            assert!(!path.exists());

            // Same process remembers session trust.
            let outcome = verifier
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-1",
                        session_name: "temp",
                        host: "198.51.100.20",
                        port: 3389,
                        cert_der: cert_once,
                        validation_error: "untrusted root",
                    },
                    |_| panic!("session-trusted RDP cert should not prompt twice"),
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::Trusted);

            // Rejected cert returns Rejected.
            let outcome = verifier
                .verify(
                    super::RdpCertCheckContext {
                        tab_id: "rdp-2",
                        session_name: "denied",
                        host: "198.51.100.21",
                        port: 3389,
                        cert_der: cert_reject,
                        validation_error: "hostname mismatch",
                    },
                    |req| {
                        req.reply.respond(HostKeyDecision::Reject);
                        true
                    },
                )
                .await;
            assert_eq!(outcome, HostKeyCheckOutcome::Rejected);
        });
    }
}
