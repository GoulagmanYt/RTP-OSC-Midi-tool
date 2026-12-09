use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf, Prefix},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_ROUTING_PROFILES: usize = 256;
const MAX_ROUTING_ASSIGNMENTS: usize = 512;
const MAX_RTP_REMOTES: usize = 64;
const MAX_VST_SCAN_PATHS: usize = 64;
const MAX_VST_EQ_PROFILES: usize = 512;

pub(crate) fn is_unc_or_device_path(path: &Path) -> bool {
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        return match prefix.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => false,
            Prefix::UNC(_, _)
            | Prefix::VerbatimUNC(_, _)
            | Prefix::DeviceNS(_)
            | Prefix::Verbatim(_) => true,
        };
    }
    let raw = path.as_os_str().to_string_lossy();
    raw.starts_with("\\\\") || raw.starts_with("//")
}

pub(crate) fn is_single_reparse_point_or_symlink(path: &Path) -> std::io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Ok(true);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Ok(windows_path_reparse_tag(path)?.is_none_or(is_disallowed_reparse_tag));
        }
    }
    Ok(false)
}

/// Microsoft `IO_REPARSE_TAG_CLOUD` family (0x9000001A, 0x9000101A .. 0x9000F01A):
/// OneDrive / Cloud Files placeholders, which are benign.
fn is_cloud_reparse_tag(tag: u32) -> bool {
    (tag & 0xFFFF_0FFF) == 0x9000_001A
}

/// Symlinks, mount points/junctions, and every unknown tag are disallowed;
/// only cloud placeholder tags are permitted.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn is_disallowed_reparse_tag(tag: u32) -> bool {
    !is_cloud_reparse_tag(tag)
}

#[cfg(target_os = "windows")]
fn windows_path_reparse_tag(path: &Path) -> std::io::Result<Option<u32>> {
    use std::os::windows::ffi::OsStrExt;
    use windows::{
        core::PCWSTR,
        Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW},
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe { FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data) }
        .map_err(|err| std::io::Error::other(format!("Failed to inspect reparse tag: {err}")))?;
    let _ = unsafe { FindClose(handle) };
    Ok(Some(data.dwReserved0))
}

pub fn has_reparse_point_or_symlink(path: &Path) -> std::io::Result<bool> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        if is_single_reparse_point_or_symlink(&current)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn verify_handle_not_reparse(file: &fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::{
            Foundation::HANDLE,
            Storage::FileSystem::{
                FileAttributeTagInfo, GetFileInformationByHandleEx, FILE_ATTRIBUTE_TAG_INFO,
            },
        };
        let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileAttributeTagInfo,
                (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            )
        };
        if let Err(err) = ok {
            return Err(std::io::Error::other(format!(
                "Failed to inspect file handle attributes: {err}"
            )));
        }
        if info.FileAttributes & 0x400 != 0 && is_disallowed_reparse_tag(info.ReparseTag) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Refusing reparse point or symlink handle",
            ));
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = file;
    Ok(())
}

fn is_windows_reserved_device_component(component: &std::ffi::OsStr) -> bool {
    let Some(name) = component.to_str() else {
        return false;
    };
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches([' ', '.']);
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub(crate) fn validate_local_file_path(
    raw: &str,
    allowed_extensions: &[&str],
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("File path must not be empty".to_string());
    }
    if trimmed.contains('\0') {
        return Err("File path contains invalid NUL byte".to_string());
    }
    let path = PathBuf::from(trimmed);
    if is_unc_or_device_path(&path) {
        return Err(
            "Network UNC, device, and reserved OS device paths are not permitted".to_string(),
        );
    }
    if !path.is_absolute() {
        return Err("File path must be an absolute local path".to_string());
    }
    for component in path.components() {
        if let Component::Normal(segment) = component {
            if segment.to_string_lossy().contains(':') {
                return Err(
                    "NTFS alternate data streams and colons in path segments are not permitted"
                        .to_string(),
                );
            }
            if is_windows_reserved_device_component(segment) {
                return Err(
                    "Network UNC, device, and reserved OS device paths are not permitted"
                        .to_string(),
                );
            }
        }
    }
    if !allowed_extensions.is_empty() {
        let valid_ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                allowed_extensions
                    .iter()
                    .any(|allowed| ext.eq_ignore_ascii_case(allowed))
            });
        if !valid_ext {
            return Err(format!(
                "Unsupported file extension; expected one of: {}",
                allowed_extensions.join(", ")
            ));
        }
    }
    Ok(path)
}

pub(crate) fn validate_vst_file_path(raw: &str) -> Result<PathBuf, String> {
    validate_local_file_path(raw, &["dll", "vst", "vst3"])
}

pub(crate) fn open_file_no_reparse(path: &Path) -> std::io::Result<fs::File> {
    if has_reparse_point_or_symlink(path)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Refusing to open file through symbolic link or reparse point",
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(path)?;
    verify_handle_not_reparse(&file)?;
    Ok(file)
}

pub(crate) fn read_bounded_bytes(path: &Path, max_bytes: usize) -> std::io::Result<Vec<u8>> {
    let file = open_file_no_reparse(path)?;
    let mut data = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds maximum allowed size of {max_bytes} bytes"),
        ));
    }
    Ok(data)
}

pub(crate) fn read_bounded_string(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let bytes = read_bounded_bytes(path, max_bytes)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn parse_block_scalar_header(rest: &[u8]) -> Option<Option<usize>> {
    let mut i = 0usize;
    let mut seen_chomp = false;
    let mut explicit_indent: Option<usize> = None;
    while i < rest.len() {
        match rest[i] {
            b'-' | b'+' if !seen_chomp => {
                seen_chomp = true;
                i += 1;
            }
            b'1'..=b'9' if explicit_indent.is_none() => {
                explicit_indent = Some(usize::from(rest[i] - b'0'));
                i += 1;
            }
            _ => break,
        }
    }
    let trailing = &rest[i..];
    if trailing.is_empty() {
        return Some(explicit_indent);
    }
    let ws = trailing
        .iter()
        .take_while(|&&b| b == b' ' || b == b'\t')
        .count();
    if ws == trailing.len() || (ws > 0 && trailing[ws] == b'#') {
        Some(explicit_indent)
    } else {
        None
    }
}

fn block_header_indent(line: &[u8]) -> usize {
    let mut pos = line.iter().take_while(|&&b| b == b' ').count();
    while pos < line.len() && line[pos] == b'-' {
        let after_dash = pos + 1;
        if after_dash < line.len() && line[after_dash] == b' ' {
            let next = after_dash
                + line[after_dash..]
                    .iter()
                    .take_while(|&&b| b == b' ')
                    .count();
            if next < line.len() && !matches!(line[next], b'|' | b'>') {
                pos = next;
                continue;
            }
        }
        break;
    }
    pos
}

fn yaml_line_break_len(bytes: &[u8], i: usize) -> usize {
    match bytes[i] {
        b'\n' => 1,
        b'\r' => {
            if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else {
                1
            }
        }
        0xC2 if bytes.get(i + 1) == Some(&0x85) => 2,
        0xE2 if bytes.get(i + 1) == Some(&0x80)
            && matches!(bytes.get(i + 2), Some(0xA8 | 0xA9)) =>
        {
            3
        }
        _ => 0,
    }
}

struct YamlLines<'a> {
    rest: Option<&'a [u8]>,
}

impl<'a> YamlLines<'a> {
    fn new(raw: &'a str) -> Self {
        Self {
            rest: Some(raw.as_bytes()),
        }
    }
}

impl<'a> Iterator for YamlLines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.rest?;
        let mut i = 0;
        while i < bytes.len() {
            let break_len = yaml_line_break_len(bytes, i);
            if break_len > 0 {
                let line = &bytes[..i];
                self.rest = Some(&bytes[i + break_len..]);
                return Some(line);
            }
            i += 1;
        }
        self.rest = None;
        Some(bytes)
    }
}

fn contains_yaml_anchor_or_alias(raw: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut block_min_indent: Option<usize> = None;
    let mut flow_depth: usize = 0;

    for line in YamlLines::new(raw) {
        if let Some(min_indent) = block_min_indent {
            let indent = line.iter().take_while(|&&b| b == b' ').count();
            let rest = &line[indent..];
            if rest.is_empty() || rest.iter().all(|&b| b == b' ' || b == b'\t') {
                continue;
            }
            if indent >= min_indent {
                continue;
            }
            block_min_indent = None;
        }

        let mut at_token_boundary = !in_single && !in_double;
        let mut can_start_comment = !in_single && !in_double;
        let mut in_plain_scalar = false;
        let mut just_closed_node = false;
        let mut seen_block_mapping_value = false;
        let mut escaped = false;
        let mut i = 0usize;
        while i < line.len() {
            let b = line[i];
            if in_single {
                if b == b'\'' {
                    if line.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    in_single = false;
                    at_token_boundary = false;
                    can_start_comment = false;
                    in_plain_scalar = false;
                    just_closed_node = true;
                }
                i += 1;
                continue;
            }
            if in_double {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_double = false;
                    at_token_boundary = false;
                    can_start_comment = false;
                    in_plain_scalar = false;
                    just_closed_node = true;
                }
                i += 1;
                continue;
            }
            if i == 0
                && line.len() >= 3
                && (&line[..3] == b"---" || &line[..3] == b"...")
                && matches!(line.get(3), None | Some(b' ' | b'\t'))
            {
                at_token_boundary = true;
                can_start_comment = false;
                in_plain_scalar = false;
                just_closed_node = false;
                i = 3;
                continue;
            }
            match b {
                b'\'' if at_token_boundary && !in_plain_scalar => {
                    in_single = true;
                    at_token_boundary = false;
                    can_start_comment = false;
                    just_closed_node = false;
                }
                b'"' if at_token_boundary && !in_plain_scalar => {
                    in_double = true;
                    at_token_boundary = false;
                    can_start_comment = false;
                    just_closed_node = false;
                }
                b'#' if can_start_comment => {
                    break;
                }
                b'|' | b'>'
                    if flow_depth == 0
                        && at_token_boundary
                        && can_start_comment
                        && !in_plain_scalar =>
                {
                    if let Some(explicit_indent) = parse_block_scalar_header(&line[i + 1..]) {
                        let header_indent = block_header_indent(line);
                        block_min_indent =
                            Some(header_indent.saturating_add(explicit_indent.unwrap_or(1)));
                        break;
                    }
                    at_token_boundary = false;
                    can_start_comment = false;
                    in_plain_scalar = true;
                    just_closed_node = false;
                }
                b'&' | b'*' if at_token_boundary => {
                    if let Some(&next) = line.get(i + 1) {
                        if !next.is_ascii_whitespace()
                            && !matches!(next, b',' | b'[' | b']' | b'{' | b'}')
                        {
                            return true;
                        }
                    }
                    at_token_boundary = false;
                    can_start_comment = false;
                    in_plain_scalar = true;
                    just_closed_node = false;
                }
                b'!' if at_token_boundary && !in_plain_scalar => {
                    i += 1;
                    while i < line.len()
                        && !matches!(line[i], b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}')
                    {
                        i += 1;
                    }
                    at_token_boundary = false;
                    can_start_comment = false;
                    just_closed_node = false;
                    continue;
                }
                b' ' | b'\t' => {
                    at_token_boundary = true;
                    can_start_comment = true;
                    just_closed_node = false;
                }
                b':' => {
                    let next_is_ws_or_eol = matches!(line.get(i + 1), None | Some(b' ' | b'\t'));
                    if next_is_ws_or_eol || just_closed_node {
                        at_token_boundary = true;
                        in_plain_scalar = false;
                        if flow_depth == 0 {
                            seen_block_mapping_value = true;
                        }
                    } else {
                        at_token_boundary = false;
                        in_plain_scalar = true;
                    }
                    can_start_comment = false;
                    just_closed_node = false;
                }
                b'-' | b'?' => {
                    let next_is_ws_or_eol = matches!(line.get(i + 1), None | Some(b' ' | b'\t'));
                    let allow_indicator = if b == b'-' {
                        !in_plain_scalar && flow_depth == 0 && !seen_block_mapping_value
                    } else {
                        !in_plain_scalar && (flow_depth > 0 || !seen_block_mapping_value)
                    };
                    if next_is_ws_or_eol && allow_indicator {
                        at_token_boundary = true;
                    } else {
                        at_token_boundary = false;
                        in_plain_scalar = true;
                    }
                    can_start_comment = false;
                    just_closed_node = false;
                }
                b'[' | b'{' if flow_depth > 0 || (at_token_boundary && !in_plain_scalar) => {
                    flow_depth = flow_depth.saturating_add(1);
                    at_token_boundary = true;
                    can_start_comment = false;
                    in_plain_scalar = false;
                    just_closed_node = false;
                }
                b']' | b'}' if flow_depth > 0 => {
                    flow_depth = flow_depth.saturating_sub(1);
                    at_token_boundary = true;
                    can_start_comment = false;
                    in_plain_scalar = false;
                    just_closed_node = true;
                }
                b',' if flow_depth > 0 => {
                    at_token_boundary = true;
                    can_start_comment = false;
                    in_plain_scalar = false;
                    just_closed_node = false;
                }
                _ => {
                    at_token_boundary = false;
                    can_start_comment = false;
                    in_plain_scalar = true;
                    just_closed_node = false;
                }
            }
            i += 1;
        }
    }
    false
}

use crate::types::RuntimeStatus;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Light,
    Dark,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RtpRemoteEntry {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub auto_connect: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RoutingMapping {
    pub from: u8,
    pub to: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RoutingProfile {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub channel_filter: Option<u8>,
    pub note_min: Option<u8>,
    pub note_max: Option<u8>,
    pub cc_map: Vec<RoutingMapping>,
    pub program_map: Vec<RoutingMapping>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RoutingAssignment {
    pub source: String,
    pub profile_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MidiConfig {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub channel_filter: Option<u8>,
    pub thru_enabled: bool,
    pub hotplug: bool,
    pub routing_profiles: Vec<RoutingProfile>,
    pub routing_assignments: Vec<RoutingAssignment>,
}

impl Default for MidiConfig {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            channel_filter: None,
            thru_enabled: true,
            hotplug: true,
            routing_profiles: Vec::new(),
            routing_assignments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct OscConfig {
    pub input_enabled: bool,
    pub listen_ip: String,
    pub listen_port: u16,
    pub enabled: bool,
    pub target_ip: String,
    pub target_port: u16,
    pub log_messages: bool,
}

impl Default for OscConfig {
    fn default() -> Self {
        Self {
            input_enabled: false,
            listen_ip: "127.0.0.1".into(),
            listen_port: 9001,
            enabled: true,
            target_ip: "127.0.0.1".to_string(),
            target_port: 9000,
            log_messages: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RtpConfig {
    #[serde(default)]
    pub thru_enabled: bool,
    pub enabled: bool,
    pub session_name: String,
    pub port: u16,
    pub remote_enabled: bool,
    pub remotes: Vec<RtpRemoteEntry>,
    pub log_messages: bool,
}

impl Default for RtpConfig {
    fn default() -> Self {
        Self {
            thru_enabled: false,
            enabled: true,
            session_name: "OSCMidi".to_string(),
            port: 5004,
            remote_enabled: false,
            remotes: Vec::new(),
            log_messages: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EqShelfSettings {
    pub frequency_hz: f32,
    pub gain_db: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EqPeakSettings {
    pub frequency_hz: f32,
    pub gain_db: f32,
    pub q: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VstEqSettings {
    pub enabled: bool,
    pub low_shelf: EqShelfSettings,
    pub mid_peak: EqPeakSettings,
    pub high_shelf: EqShelfSettings,
}

impl Default for VstEqSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            low_shelf: EqShelfSettings {
                frequency_hz: 120.0,
                gain_db: 0.0,
            },
            mid_peak: EqPeakSettings {
                frequency_hz: 1_000.0,
                gain_db: 0.0,
                q: 1.0,
            },
            high_shelf: EqShelfSettings {
                frequency_hz: 8_000.0,
                gain_db: 0.0,
            },
        }
    }
}

impl VstEqSettings {
    pub fn normalized(&self, sample_rate: u32) -> Self {
        let nyquist_safe = (sample_rate.max(1) as f32 * 0.45).max(40.0);
        Self {
            enabled: self.enabled,
            low_shelf: EqShelfSettings {
                frequency_hz: finite_clamp(
                    self.low_shelf.frequency_hz,
                    120.0,
                    40.0,
                    500.0f32.min(nyquist_safe),
                ),
                gain_db: finite_clamp(self.low_shelf.gain_db, 0.0, -18.0, 18.0),
            },
            mid_peak: EqPeakSettings {
                frequency_hz: finite_clamp(
                    self.mid_peak.frequency_hz,
                    1_000.0f32.min(nyquist_safe),
                    100.0,
                    10_000.0f32.min(nyquist_safe),
                ),
                gain_db: finite_clamp(self.mid_peak.gain_db, 0.0, -18.0, 18.0),
                q: finite_clamp(self.mid_peak.q, 1.0, 0.2, 10.0),
            },
            high_shelf: EqShelfSettings {
                frequency_hz: finite_clamp(
                    self.high_shelf.frequency_hz,
                    8_000.0f32.min(nyquist_safe),
                    2_000.0f32.min(nyquist_safe),
                    16_000.0f32.min(nyquist_safe),
                ),
                gain_db: finite_clamp(self.high_shelf.gain_db, 0.0, -18.0, 18.0),
            },
        }
    }
}

fn finite_clamp(value: f32, default: f32, minimum: f32, maximum: f32) -> f32 {
    if value.is_finite() {
        value.clamp(minimum, maximum.max(minimum))
    } else {
        default.clamp(minimum, maximum.max(minimum))
    }
}

pub const BUNDLED_VST_EQ_KEY: &str = "__bundled_default__";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AudioConfig {
    #[serde(default = "default_game_mode")]
    pub game_mode: bool,
    pub enabled: bool,
    pub backend: Option<String>,
    pub device: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    pub sample_rate: u32,
    pub buffer_size: u32,
    #[serde(
        default = "crate::audio::default_render_ahead_blocks",
        deserialize_with = "crate::audio::deserialize_render_ahead_blocks"
    )]
    pub render_ahead_blocks: u32,
    #[serde(default)]
    pub dsp_thread_priority: crate::audio::DspThreadPriority,
    pub gain_db: f32,
    pub limiter_enabled: bool,
    #[serde(default)]
    pub vst_plugin_id: Option<String>,
    pub vst_path: Option<String>,
    #[serde(default)]
    pub vst_scan_paths: Vec<String>,
    #[serde(default)]
    pub vst_eq_by_plugin: BTreeMap<String, VstEqSettings>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            backend: Some("auto".to_string()),
            device: None,
            device_id: None,
            sample_rate: 48_000,
            buffer_size: 512,
            render_ahead_blocks: crate::audio::default_render_ahead_blocks(),
            dsp_thread_priority: crate::audio::DspThreadPriority::default(),
            game_mode: true,
            gain_db: 0.0,
            limiter_enabled: false,
            vst_plugin_id: None,
            vst_path: None,
            vst_scan_paths: Vec::new(),
            vst_eq_by_plugin: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UiConfig {
    pub theme: Theme,
    pub theme_palette: String,
    #[serde(default = "default_accent_color")]
    pub accent_color: String,
    #[serde(default = "default_background_tone")]
    pub light_background: String,
    #[serde(default = "default_background_tone")]
    pub dark_background: String,
    pub corner_radius: f32,
    pub auto_start: bool,
    pub developer_mode: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
            theme_palette: "light".to_string(),
            accent_color: default_accent_color(),
            light_background: default_background_tone(),
            dark_background: default_background_tone(),
            corner_radius: 12.0,
            auto_start: false,
            developer_mode: false,
        }
    }
}

fn default_accent_color() -> String {
    "blue".to_string()
}

fn default_background_tone() -> String {
    "default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LoggingConfig {
    pub enabled: bool,
    pub verbose: bool,
    pub log_all_to_file: bool,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            verbose: false,
            log_all_to_file: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub version: u32,
    pub midi: MidiConfig,
    pub osc: OscConfig,
    pub rtp: RtpConfig,
    pub audio: AudioConfig,
    pub ui: UiConfig,
    pub logging: LoggingConfig,
}

impl AppConfig {
    pub const CURRENT_VERSION: u32 = 4;

    /// Diagnostic logging is a developer capability, regardless of config source.
    /// Normal mode always keeps basic logging active when disabling diagnostics.
    pub(crate) fn normalize_developer_mode(&mut self) {
        if !self.ui.developer_mode {
            self.logging.enabled = true;
            self.logging.verbose = false;
            self.logging.log_all_to_file = false;
            self.osc.log_messages = false;
            self.rtp.log_messages = false;
        }
    }

    pub fn parse_yaml(raw: &str) -> Result<Self, String> {
        Self::parse_yaml_with_version(raw).map(|(cfg, _)| cfg)
    }

    fn parse_yaml_with_version(raw: &str) -> Result<(Self, u64), String> {
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "Configuration exceeds maximum allowed size of {MAX_CONFIG_BYTES} bytes"
            ));
        }
        if contains_yaml_anchor_or_alias(raw) {
            return Err("YAML anchors and aliases are not permitted in configuration".into());
        }
        let mut value =
            serde_yaml::from_str::<serde_yaml::Value>(raw).map_err(|e| e.to_string())?;
        let version = value
            .get("version")
            .and_then(serde_yaml::Value::as_u64)
            .unwrap_or_default();
        if matches!(version, 2 | 3) {
            if let Some(mapping) = value.as_mapping_mut() {
                mapping.insert(
                    serde_yaml::Value::String("version".into()),
                    serde_yaml::Value::Number(AppConfig::CURRENT_VERSION.into()),
                );
            }
        } else if version != u64::from(AppConfig::CURRENT_VERSION) {
            return Err(format!(
                "Unsupported configuration version {version}; expected {}",
                AppConfig::CURRENT_VERSION
            ));
        }
        let mut cfg = serde_yaml::from_value::<AppConfig>(value).map_err(|e| e.to_string())?;
        for settings in cfg.audio.vst_eq_by_plugin.values_mut() {
            *settings = settings.normalized(cfg.audio.sample_rate);
        }
        cfg.validate()?;
        cfg.normalize_developer_mode();
        Ok((cfg, version))
    }

    /// Reject values that cannot be published unchanged to the UI and reloaded.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.version != Self::CURRENT_VERSION {
            return Err(format!(
                "Unsupported configuration version {}; expected {}",
                self.version,
                Self::CURRENT_VERSION
            ));
        }
        if !self.audio.gain_db.is_finite() || !(-60.0..=12.0).contains(&self.audio.gain_db) {
            return Err("Audio gain must be finite and within -60..=12 dB".into());
        }
        if !self.ui.corner_radius.is_finite() || !(0.0..=64.0).contains(&self.ui.corner_radius) {
            return Err("UI corner radius must be finite and within 0..=64".into());
        }
        if !(8_000..=384_000).contains(&self.audio.sample_rate) {
            return Err("Audio sample rate must be within 8000..=384000 Hz".into());
        }
        if !(16..=8_192).contains(&self.audio.buffer_size) {
            return Err("Audio buffer size must be within 16..=8192 frames".into());
        }
        if let Some(channel) = self.midi.channel_filter {
            if !(1..=16).contains(&channel) {
                return Err("MIDI channel filter must be within 1..=16".into());
            }
        }
        if self.midi.routing_profiles.len() > MAX_ROUTING_PROFILES {
            return Err("Too many MIDI routing profiles".into());
        }
        if self.midi.routing_assignments.len() > MAX_ROUTING_ASSIGNMENTS {
            return Err("Too many MIDI routing assignments".into());
        }
        for profile in &self.midi.routing_profiles {
            if let Some(channel) = profile.channel_filter {
                if !(1..=16).contains(&channel) {
                    return Err(format!(
                        "Routing profile {} channel filter must be within 1..=16",
                        profile.id
                    ));
                }
            }
            if profile.note_min.is_some_and(|n| n > 127)
                || profile.note_max.is_some_and(|n| n > 127)
            {
                return Err(format!(
                    "Routing profile {} note bounds must be within 0..=127",
                    profile.id
                ));
            }
            if let (Some(min), Some(max)) = (profile.note_min, profile.note_max) {
                if min > max {
                    return Err(format!(
                        "Routing profile {} noteMin must be <= noteMax",
                        profile.id
                    ));
                }
            }
            if profile.cc_map.len() > 128 {
                return Err(format!(
                    "Routing profile {} ccMap exceeds maximum of 128 entries",
                    profile.id
                ));
            }
            if profile.cc_map.iter().any(|m| m.from > 127 || m.to > 127) {
                return Err(format!(
                    "Routing profile {} ccMap entries must be within 0..=127",
                    profile.id
                ));
            }
            if profile.program_map.len() > 128 {
                return Err(format!(
                    "Routing profile {} programMap exceeds maximum of 128 entries",
                    profile.id
                ));
            }
            if profile
                .program_map
                .iter()
                .any(|m| m.from > 127 || m.to > 127)
            {
                return Err(format!(
                    "Routing profile {} programMap entries must be within 0..=127",
                    profile.id
                ));
            }
        }
        if self.rtp.port == u16::MAX {
            return Err("RTP-MIDI control port must be <= 65534".into());
        }
        if self.rtp.remotes.len() > MAX_RTP_REMOTES {
            return Err("Too many RTP-MIDI remote targets".into());
        }
        for remote in &self.rtp.remotes {
            if remote.port == 0 || remote.port == u16::MAX {
                return Err(format!(
                    "RTP-MIDI remote {} port must be within 1..=65534",
                    remote.name
                ));
            }
        }
        if let Some(vst_path) = self.audio.vst_path.as_deref() {
            validate_vst_file_path(vst_path)?;
        }
        if self.audio.vst_scan_paths.len() > MAX_VST_SCAN_PATHS {
            return Err("Too many VST scan paths".into());
        }
        for scan_path in &self.audio.vst_scan_paths {
            validate_local_file_path(scan_path, &[])?;
        }
        if self.audio.vst_eq_by_plugin.len() > MAX_VST_EQ_PROFILES {
            return Err("Too many stored VST EQ profiles".into());
        }
        for (plugin, settings) in &self.audio.vst_eq_by_plugin {
            if *settings != settings.normalized(self.audio.sample_rate) {
                return Err(format!("Invalid EQ settings for {plugin}"));
            }
        }
        Ok(())
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            midi: MidiConfig::default(),
            osc: OscConfig::default(),
            rtp: RtpConfig::default(),
            audio: AudioConfig::default(),
            ui: UiConfig::default(),
            logging: LoggingConfig::default(),
        }
    }
}

pub type Config = AppConfig;

#[cfg(test)]
mod developer_mode_tests {
    use super::*;

    fn with_diagnostic_logging(developer_mode: bool, enabled: bool) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.ui.developer_mode = developer_mode;
        cfg.logging.enabled = enabled;
        cfg.logging.verbose = true;
        cfg.logging.log_all_to_file = true;
        cfg.osc.log_messages = true;
        cfg.rtp.log_messages = true;
        cfg
    }

    fn assert_normal_logging(cfg: &AppConfig) {
        assert!(!cfg.ui.developer_mode);
        assert!(cfg.logging.enabled);
        assert!(!cfg.logging.verbose);
        assert!(!cfg.logging.log_all_to_file);
        assert!(!cfg.osc.log_messages);
        assert!(!cfg.rtp.log_messages);
    }

    #[test]
    fn normal_mode_defaults_do_not_request_diagnostic_logging() {
        assert_normal_logging(&AppConfig::default());
    }

    #[test]
    fn loaded_and_imported_yaml_obey_the_developer_policy() {
        for enabled in [true, false] {
            let requested = with_diagnostic_logging(false, enabled);
            let raw = serde_yaml::to_string(&requested).unwrap();
            let parsed = AppConfig::parse_yaml(&raw).unwrap();
            assert_normal_logging(&parsed);
            assert_eq!(parsed.audio, requested.audio);
            assert_eq!(parsed.osc.target_port, requested.osc.target_port);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.yaml");
            fs::write(&path, &raw).unwrap();
            assert_normal_logging(&ConfigStore::with_path(path).load_checked().unwrap());
        }
    }

    #[test]
    fn saves_normalize_logging_and_preserve_developer_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let store = ConfigStore::with_path(path.clone());
        for developer_mode in [false, true] {
            let requested = with_diagnostic_logging(developer_mode, false);
            store.save(&requested).unwrap();
            let persisted: AppConfig =
                serde_yaml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            if developer_mode {
                assert_eq!(persisted, requested);
                assert_eq!(
                    AppConfig::parse_yaml(&serde_yaml::to_string(&requested).unwrap()).unwrap(),
                    requested
                );
            } else {
                assert_normal_logging(&persisted);
            }
        }
    }

    #[test]
    fn normal_mode_restores_basic_logging_without_diagnostic_flags() {
        let mut cfg = AppConfig::default();
        cfg.logging.enabled = false;
        cfg.normalize_developer_mode();
        assert_normal_logging(&cfg);
        cfg.ui.developer_mode = true;
        cfg.logging.enabled = false;
        cfg.normalize_developer_mode();
        assert!(!cfg.logging.enabled);
    }
}

pub const RTP_VIRTUAL_INPUT: &str = "RTP-MIDI (Serveur)";
pub const VST_INTERNAL_OUTPUT: &str = "VST (Interne)";
pub const VST_INTERNAL_OUTPUT_LEGACY: &str = "VST (Keyzone interne)";

#[derive(Clone)]
struct CachedConfig {
    len: u64,
    modified: Option<SystemTime>,
    config: AppConfig,
}

type ConfigFileStamp = Option<(u64, Option<SystemTime>)>;
type LoggedLoadError = (String, ConfigFileStamp);

pub struct ConfigStore {
    path: PathBuf,
    io: parking_lot::Mutex<()>,
    cache: parking_lot::Mutex<Option<CachedConfig>>,
    last_logged_load_error: parking_lot::Mutex<Option<LoggedLoadError>>,
}

impl ConfigStore {
    pub fn new() -> Self {
        let cfg_dir = crate::app_paths::config_dir().unwrap_or_else(|| {
            let fallback = std::env::temp_dir().join("OSCMidi").join("config");
            log::warn!(
                "User configuration directory is unavailable; falling back to {:?}",
                fallback
            );
            fallback
        });
        if let Err(error) = fs::create_dir_all(&cfg_dir) {
            log::error!(
                "Unable to create configuration directory {:?}: {error}",
                cfg_dir
            );
        }
        Self::with_path(cfg_dir.join("config.yaml"))
    }

    pub fn with_path(path: PathBuf) -> Self {
        let store = Self {
            path,
            io: parking_lot::Mutex::new(()),
            cache: parking_lot::Mutex::new(None),
            last_logged_load_error: parking_lot::Mutex::new(None),
        };
        store.ensure_exists();
        store
    }

    fn metadata_stamp(&self) -> Option<(u64, Option<SystemTime>)> {
        let meta = fs::metadata(&self.path).ok()?;
        Some((meta.len(), meta.modified().ok()))
    }

    pub fn load(&self) -> AppConfig {
        match self.load_checked() {
            Ok(cfg) => {
                *self.last_logged_load_error.lock() = None;
                cfg
            }
            Err(error) => {
                // Deduplicate repeated failures (e.g. status polling) with the
                // same error text and file stamp.
                let key = (error.clone(), self.metadata_stamp());
                let mut last = self.last_logged_load_error.lock();
                if last.as_ref() != Some(&key) {
                    log::error!("{error}; using defaults for this session");
                    *last = Some(key);
                }
                AppConfig::default()
            }
        }
    }

    pub fn load_checked(&self) -> Result<AppConfig, String> {
        let _io = self.io.lock();
        if let Some((len, modified)) = self.metadata_stamp() {
            if let Some(cached) = self.cache.lock().as_ref() {
                if cached.len == len && cached.modified == modified {
                    return Ok(cached.config.clone());
                }
            }
        }
        let cfg =
            self.load_checked_with_locked(|path| read_bounded_string(path, MAX_CONFIG_BYTES))?;
        if let Some((len, modified)) = self.metadata_stamp() {
            *self.cache.lock() = Some(CachedConfig {
                len,
                modified,
                config: cfg.clone(),
            });
        }
        Ok(cfg)
    }

    #[cfg(test)]
    fn load_checked_with(
        &self,
        read: impl FnOnce(&PathBuf) -> std::io::Result<String>,
    ) -> Result<AppConfig, String> {
        let _io = self.io.lock();
        self.load_checked_with_locked(read)
    }

    fn load_checked_with_locked(
        &self,
        read: impl FnOnce(&PathBuf) -> std::io::Result<String>,
    ) -> Result<AppConfig, String> {
        // Caller holds `self.io`, keeping cache check, migration read/write, and
        // cache update in a single transaction so a newer save cannot interleave.
        let raw = match read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let cfg = AppConfig::default();
                self.save_locked(&cfg)?;
                return Ok(cfg);
            }
            Err(error) => {
                return Err(format!(
                    "Unable to read configuration {:?}: {error}",
                    self.path
                ));
            }
        };
        let (cfg, raw_version) = AppConfig::parse_yaml_with_version(&raw).map_err(|error| {
            format!(
                "Invalid configuration preserved at {:?}: {error}",
                self.path
            )
        })?;
        if matches!(raw_version, 2 | 3) {
            self.save_locked(&cfg)
                .map_err(|error| format!("Unable to persist migrated configuration: {error}"))?;
        }
        Ok(cfg)
    }

    fn backup_if_unreadable(&self) -> Result<(), String> {
        let raw = match read_bounded_bytes(&self.path, MAX_CONFIG_BYTES) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                if has_reparse_point_or_symlink(&self.path).unwrap_or(true) {
                    return Err(format!("Failed to back up oversized config file: {e}"));
                }
                let stamp = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let mut backup_path = self.path.with_extension(format!("yaml.oversized-{stamp}"));
                while backup_path.exists() {
                    backup_path = self
                        .path
                        .with_extension(format!("yaml.oversized-{stamp}-{}", uuid::Uuid::new_v4()));
                }
                fs::rename(&self.path, &backup_path).map_err(|rename_err| {
                    format!("Failed to back up oversized config file: {rename_err}")
                })?;
                log::warn!("Oversized configuration moved aside to {:?}", backup_path);
                return Ok(());
            }
            Err(e) => {
                let msg = format!("Failed to read existing config file for backup: {e}");
                log::warn!("{msg}");
                return Err(msg);
            }
        };
        if std::str::from_utf8(&raw)
            .ok()
            .is_some_and(|raw| AppConfig::parse_yaml(raw).is_ok())
        {
            return Ok(());
        }
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut backup_path = self.path.with_extension(format!("yaml.invalid-{stamp}"));
        let mut backup = loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&backup_path)
            {
                Ok(file) => break file,
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        && backup_path.is_file() =>
                {
                    backup_path = self
                        .path
                        .with_extension(format!("yaml.invalid-{stamp}-{}", uuid::Uuid::new_v4()));
                }
                Err(error) => {
                    return Err(format!("Failed to back up unreadable config file: {error}"))
                }
            }
        };
        let written = backup.write_all(&raw).and_then(|()| backup.sync_all());
        drop(backup);
        if let Err(error) = written {
            let _ = fs::remove_file(&backup_path);
            return Err(format!("Failed to back up unreadable config file: {error}"));
        }
        log::warn!(
            "Unreadable or invalid configuration backed up to {:?}",
            backup_path
        );
        Ok(())
    }

    pub fn save(&self, cfg: &AppConfig) -> Result<(), String> {
        let _io = self.io.lock();
        self.save_locked(cfg)
    }

    fn save_locked(&self, cfg: &AppConfig) -> Result<(), String> {
        cfg.validate()?;
        let mut cfg = cfg.clone();
        cfg.normalize_developer_mode();
        let raw = serde_yaml::to_string(&cfg).map_err(|e| e.to_string())?;
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(format!(
                "Serialized configuration exceeds maximum allowed size of {MAX_CONFIG_BYTES} bytes"
            ));
        }
        self.backup_if_unreadable()?;
        crate::atomic_file::write_atomically(&self.path, raw.as_bytes())
            .map_err(|e| e.to_string())?;
        *self.cache.lock() = self.metadata_stamp().map(|(len, modified)| CachedConfig {
            len,
            modified,
            config: cfg,
        });
        Ok(())
    }

    pub fn reset_to_default(&self) -> Result<AppConfig, String> {
        let cfg = AppConfig::default();
        self.save(&cfg)?;
        Ok(cfg)
    }

    fn ensure_exists(&self) {
        if !self.path.exists() {
            if let Err(error) = self.save(&AppConfig::default()) {
                log::error!(
                    "Unable to initialize configuration {:?}: {error}",
                    self.path
                );
            }
        }
    }
}

impl Default for ConfigStore {
    fn default() -> Self {
        Self::new()
    }
}

impl From<&AppConfig> for RuntimeStatus {
    fn from(cfg: &AppConfig) -> Self {
        Self {
            running: false,
            midi_input: cfg.midi.input_device.clone(),
            midi_output: cfg.midi.output_device.clone(),
            osc_target: format!("{}:{}", cfg.osc.target_ip, cfg.osc.target_port),
            rtp_active: cfg.rtp.enabled
                || cfg.rtp.remote_enabled
                || cfg.rtp.thru_enabled
                || cfg
                    .midi
                    .input_device
                    .as_ref()
                    .map(|s| s == RTP_VIRTUAL_INPUT)
                    .unwrap_or(false),
            rtp_bound_port: None,
            rtp_advertised_host: None,
            rtp_advertised_addresses: Vec::new(),
            rtp_network_warning: None,
            last_error: None,
            audio_running: false,
            audio_latency_ms: None,
            audio_buffer_period_ms: None,
            audio_backend_latency_ms: None,
            plugin_latency_samples: None,
            bridge_latency_samples: None,
            vst_hosting_mode: None,
            audio_backend: None,
            audio_device: None,
            audio_device_id: None,
            audio_sample_rate: None,
            audio_buffer_size: None,
            audio_requested_buffer_size: None,
            audio_stream_buffer_size: None,
            audio_buffer_mismatch: None,
            vst_loaded: false,
            vst_midi_compatible: None,
            audio_xruns: None,
            audio_stream_recovery_requests: None,
            audio_stream_route_changes: None,
            audio_midi_drops: None,
            audio_lock_misses: None,
            audio_emergency_resets: None,
            audio_callback_max_us: None,
            audio_callback_last_us: None,
            audio_callback_over_budget_count: None,
            consecutive_deadline_misses: None,
            dsp_process_last_us: None,
            dsp_process_p95_us: None,
            dsp_process_p99_us: None,
            dsp_process_max_us: None,
            audio_midi_queue_depth: None,
            audio_midi_queue_max_depth: None,
            audio_midi_oldest_us: None,
            audio_lifecycle_state: "stopped".to_string(),
            vst_worker_state: "disabled".to_string(),
            vst_worker_restarts: 0,
            vst_worker_last_exit: None,
            realtime: Default::default(),
            audio_mmcss_enabled: None,
            audio_power_throttling_disabled: None,
            audio_limiter_enabled: None,
            x86_bridge_underruns: None,
            x86_bridge_overruns: None,
            x86_worker_alive: None,
        }
    }
}

fn default_game_mode() -> bool {
    true
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_delayed_migration_cannot_overwrite_a_newer_successful_save() {
        use std::sync::{mpsc, Arc};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut legacy = serde_yaml::to_value(super::AppConfig::default()).unwrap();
        legacy["version"] = 3.into();
        std::fs::write(&path, serde_yaml::to_string(&legacy).unwrap()).unwrap();
        let store = Arc::new(super::ConfigStore::with_path(path));
        let (read_tx, read_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let reader = {
            let store = store.clone();
            std::thread::spawn(move || {
                store.load_checked_with(|path| {
                    let raw = std::fs::read_to_string(path)?;
                    read_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(raw)
                })
            })
        };
        read_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut next = super::AppConfig::default();
        next.osc.listen_port = 9200;
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let writer = {
            let store = store.clone();
            let next = next.clone();
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                done_tx.send(store.save(&next)).unwrap();
            })
        };
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let premature_save = done_rx.recv_timeout(Duration::from_millis(250));
        release_tx.send(()).unwrap();
        reader.join().unwrap().unwrap();
        writer.join().unwrap();
        assert_eq!(store.load_checked().unwrap(), next);
        assert!(matches!(
            premature_save,
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
    }

    #[test]
    fn checked_loading_reports_corruption_instead_of_accepting_defaults() {
        for broken in [b"version: 4\naudio: [".as_slice(), b"version: 4\nui: \xff"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.yaml");
            std::fs::write(&path, broken).unwrap();
            let store = super::ConfigStore::with_path(path.clone());
            assert!(store.load_checked().is_err());
            assert_eq!(std::fs::read(path).unwrap(), broken);
        }
    }

    #[test]
    fn checked_loading_preserves_a_configuration_missing_a_required_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut value = serde_yaml::to_value(super::AppConfig::default()).unwrap();
        value["midi"].as_mapping_mut().unwrap().remove("hotplug");
        let raw = serde_yaml::to_string(&value).unwrap();
        std::fs::write(&path, &raw).unwrap();
        let store = super::ConfigStore::with_path(path.clone());
        assert!(store.load_checked().is_err());
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn checked_loading_reports_a_failed_migration_and_preserves_the_legacy_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut value = serde_yaml::to_value(super::AppConfig::default()).unwrap();
        value["version"] = 3.into();
        value["osc"]["listenPort"] = 9100.into();
        let raw = serde_yaml::to_string(&value).unwrap();
        std::fs::write(&path, &raw).unwrap();
        let store = super::ConfigStore::with_path(path.clone());
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&path)
            .unwrap();
        assert!(store.load_checked().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        drop(held);
        let migrated = store.load_checked().unwrap();
        assert_eq!(migrated.osc.listen_port, 9100);
        assert_eq!(migrated.version, 4);
        assert_eq!(store.load_checked().unwrap(), migrated);
    }

    #[test]
    fn oversized_versions_are_not_migrated_or_overwritten() {
        for version in [4_294_967_298u64, 4_294_967_299] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.yaml");
            let mut value = serde_yaml::to_value(super::AppConfig::default()).unwrap();
            value["version"] = version.into();
            let raw = serde_yaml::to_string(&value).unwrap();
            std::fs::write(&path, &raw).unwrap();
            super::ConfigStore::with_path(path.clone()).load();
            assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
            assert!(super::AppConfig::parse_yaml(&raw).is_err());
        }
    }

    #[test]
    fn saving_preserves_an_existing_invalid_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Cover a second boundary without relying on timing or sleeps.
        let backups: Vec<_> = (stamp..=stamp + 2)
            .map(|stamp| {
                let backup = path.with_extension(format!("yaml.invalid-{stamp}"));
                std::fs::write(&backup, "first damaged configuration").unwrap();
                backup
            })
            .collect();
        std::fs::write(&path, "second: [truncated").unwrap();
        super::ConfigStore::with_path(path)
            .save(&super::AppConfig::default())
            .unwrap();
        for backup in backups {
            assert_eq!(
                std::fs::read_to_string(backup).unwrap(),
                "first damaged configuration"
            );
        }
    }

    #[test]
    fn saving_archives_non_utf8_bytes_before_replacing_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let broken = b"version: 4\nui: \xff\xfe";
        std::fs::write(&path, broken).unwrap();
        let store = super::ConfigStore::with_path(path.clone());
        let next = super::AppConfig::default();
        store.save(&next).unwrap();
        assert_eq!(store.load(), next);
        let backup = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.path() != path)
            .unwrap();
        assert_eq!(std::fs::read(backup.path()).unwrap(), broken);
    }

    #[test]
    fn saving_rejects_eq_values_that_would_change_on_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let store = super::ConfigStore::with_path(path.clone());
        let before = std::fs::read(&path).unwrap();
        let mut next = super::AppConfig::default();
        let mut eq = super::VstEqSettings::default();
        eq.mid_peak.q = 50.0;
        next.audio.vst_eq_by_plugin.insert("piano".into(), eq);
        assert!(store.save(&next).is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn parsing_rejects_non_finite_gain_and_corner_radius() {
        for (section, field) in [("audio", "gainDb"), ("ui", "cornerRadius")] {
            for non_finite in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut value = serde_yaml::to_value(super::AppConfig::default()).unwrap();
                value[section][field] = serde_yaml::to_value(non_finite).unwrap();
                let raw = serde_yaml::to_string(&value).unwrap();
                assert!(
                    super::AppConfig::parse_yaml(&raw).is_err(),
                    "{section}.{field}"
                );
            }
        }
    }

    #[test]
    fn appearance_preferences_preserve_old_configs_and_round_trip() {
        let mut legacy = serde_json::to_value(super::UiConfig::default()).unwrap();
        for key in ["accentColor", "lightBackground", "darkBackground"] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let mut config: super::UiConfig = serde_json::from_value(legacy).unwrap();
        assert_eq!(config.accent_color, "blue");
        assert_eq!(config.light_background, "default");
        assert_eq!(config.dark_background, "default");
        config.accent_color = "purple".into();
        config.light_background = "white".into();
        config.dark_background = "graphite".into();
        let yaml = serde_yaml::to_string(&config).unwrap();
        let restored: super::UiConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(restored, config);
    }

    #[test]
    fn legacy_audio_config_enables_game_mode_without_changing_explicit_audio_format() {
        let mut legacy = serde_json::to_value(super::AudioConfig::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("gameMode");
        legacy["sampleRate"] = 48_000.into();
        legacy["bufferSize"] = 512.into();
        let config: super::AudioConfig = serde_json::from_value(legacy.clone()).unwrap();
        assert!(config.game_mode);
        assert_eq!((config.sample_rate, config.buffer_size), (48_000, 512));
        legacy["gameMode"] = false.into();
        legacy["bufferSize"] = 256.into();
        let explicit: super::AudioConfig = serde_json::from_value(legacy).unwrap();
        assert!(!explicit.game_mode);
        assert_eq!(explicit.buffer_size, 256);
    }

    #[test]
    fn legacy_audio_config_defaults_to_one_prepared_block_and_mmcss() {
        let mut legacy = serde_json::to_value(super::AudioConfig::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("renderAheadBlocks");
        legacy.as_object_mut().unwrap().remove("dspThreadPriority");
        let config: super::AudioConfig = serde_json::from_value(legacy).unwrap();
        let value = serde_json::to_value(config).unwrap();
        assert_eq!(value["renderAheadBlocks"], 1);
        assert_eq!(value["dspThreadPriority"], "mmcss");
    }

    #[test]
    fn audio_config_rejects_unbounded_render_ahead() {
        let mut value = serde_json::to_value(super::AudioConfig::default()).unwrap();
        value["renderAheadBlocks"] = 3.into();
        assert!(serde_json::from_value::<super::AudioConfig>(value).is_err());
    }

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn store_preserves_invalid_payload_while_using_defaults() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        std::fs::write(&path, "legacy: true").expect("write legacy");

        let store = ConfigStore::with_path(path.clone());
        let config = store.load();

        assert_eq!(config.version, AppConfig::CURRENT_VERSION);
        let raw = std::fs::read_to_string(path).expect("read preserved");
        assert_eq!(raw, "legacy: true");
    }

    #[test]
    fn store_preserves_future_version_while_using_defaults() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let legacy = AppConfig {
            version: AppConfig::CURRENT_VERSION + 1,
            ..AppConfig::default()
        };
        std::fs::write(&path, serde_yaml::to_string(&legacy).expect("yaml")).expect("write");

        let original = serde_yaml::to_string(&legacy).expect("yaml");
        let store = ConfigStore::with_path(path.clone());
        let config = store.load();

        assert_eq!(config.version, AppConfig::CURRENT_VERSION);
        assert_eq!(std::fs::read_to_string(path).expect("preserved"), original);
    }

    #[test]
    fn store_backs_up_invalid_config_on_save() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let broken = "invalid_yaml: [missing bracket";
        std::fs::write(&path, broken).expect("write broken");

        let store = ConfigStore::with_path(path.clone());
        let _ = store.load();

        let default_cfg = AppConfig::default();
        store.save(&default_cfg).expect("save valid");

        // The active config file now has the valid config
        let new_raw = std::fs::read_to_string(&path).expect("read new");
        assert!(AppConfig::parse_yaml(&new_raw).is_ok());

        // An invalid backup file was created containing the broken content
        let entries = std::fs::read_dir(dir.path()).expect("read_dir");
        let backup = entries.filter_map(|e| e.ok()).find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("config.yaml.invalid-")
        });
        assert!(backup.is_some(), "Backup file should exist");
        let backup_content = std::fs::read_to_string(backup.unwrap().path()).expect("read backup");
        assert_eq!(backup_content, broken);
    }

    #[test]
    fn store_save_fails_if_backup_of_invalid_config_fails() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let broken = "invalid_yaml: [missing bracket";
        std::fs::write(&path, broken).expect("write broken");

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let backup_path = path.with_extension(format!("yaml.invalid-{stamp}"));
        // Create a directory where the backup file would be written, causing fs::copy to fail
        std::fs::create_dir(&backup_path).expect("create dir collision");

        let store = ConfigStore::with_path(path.clone());
        let default_cfg = AppConfig::default();
        let result = store.save(&default_cfg);

        assert!(result.is_err(), "save should fail when backup fails");
        // Verify the original broken file is preserved and not overwritten
        let preserved = std::fs::read_to_string(&path).expect("read preserved");
        assert_eq!(preserved, broken);
    }

    #[test]
    fn v2_and_v3_audio_configs_migrate_without_losing_legacy_vst_path() {
        for version in [2, 3] {
            let dir = tempdir().expect("tempdir");
            let path = dir.path().join("config.yaml");
            let mut legacy = serde_yaml::to_string(&AppConfig::default()).expect("serialize");
            legacy = legacy
                .replace("version: 4", &format!("version: {version}"))
                .replace("  vstPluginId: null\n", "")
                .replace("  vstScanPaths: []\n", "")
                .replace("  vstPath: null", "  vstPath: C:\\Legacy\\Organ.dll");
            std::fs::write(&path, legacy).expect("write legacy");

            let migrated = ConfigStore::with_path(path.clone()).load();
            assert_eq!(migrated.version, AppConfig::CURRENT_VERSION);
            assert_eq!(migrated.audio.vst_plugin_id, None);
            assert!(migrated.audio.vst_scan_paths.is_empty());
            assert_eq!(
                migrated.audio.vst_path.as_deref(),
                Some("C:\\Legacy\\Organ.dll")
            );
            let persisted: AppConfig =
                serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
            assert_eq!(persisted, migrated);
        }
    }

    #[test]
    fn removed_v2_fields_are_ignored_and_removed_on_next_save() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let mut value = serde_yaml::to_value(AppConfig::default()).expect("serialize config");
        value["version"] = 2.into();
        value["audio"]["vstWorkerEnabled"] = false.into();
        value["ui"]["themePreset"] = "studio".into();
        value["ui"]["accent"] = "auto".into();
        value["ui"]["alwaysOnTop"] = false.into();
        value["logging"]["liveLogs"] = false.into();
        let legacy = serde_yaml::to_string(&value).unwrap();
        std::fs::write(&path, legacy).expect("write legacy config");

        let store = ConfigStore::with_path(path.clone());
        let config = store.load();
        assert!(config.audio.enabled);

        store.save(&config).expect("save migrated config");
        let migrated = std::fs::read_to_string(path).expect("read migrated config");
        assert!(!migrated.contains("vstWorkerEnabled"));
        assert!(!migrated.contains("themePreset"));
        assert!(!migrated.contains("alwaysOnTop"));
        assert!(!migrated.contains("liveLogs"));
    }

    #[test]
    fn current_config_without_eq_profiles_loads_as_neutral() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.yaml");
        let raw = serde_yaml::to_string(&AppConfig::default())
            .expect("serialize")
            .replace("  vstEqByPlugin: {}\n", "");
        std::fs::write(&path, raw).expect("write config without EQ");

        let loaded = ConfigStore::with_path(path).load();
        assert!(loaded.audio.vst_eq_by_plugin.is_empty());
    }

    #[test]
    fn eq_profiles_round_trip_independently_by_plugin() {
        let mut config = AppConfig::default();
        let piano = VstEqSettings {
            enabled: true,
            low_shelf: EqShelfSettings {
                gain_db: -6.0,
                ..VstEqSettings::default().low_shelf
            },
            ..VstEqSettings::default()
        };
        config
            .audio
            .vst_eq_by_plugin
            .insert("piano".into(), piano.clone());
        config.audio.vst_eq_by_plugin.insert(
            "organ".into(),
            VstEqSettings {
                enabled: true,
                mid_peak: EqPeakSettings {
                    gain_db: 3.0,
                    ..VstEqSettings::default().mid_peak
                },
                ..VstEqSettings::default()
            },
        );

        let raw = serde_yaml::to_string(&config).expect("serialize EQ profiles");
        let loaded: AppConfig = serde_yaml::from_str(&raw).expect("deserialize EQ profiles");
        assert_eq!(loaded.audio.vst_eq_by_plugin["piano"], piano);
        assert_eq!(loaded.audio.vst_eq_by_plugin["organ"].mid_peak.gain_db, 3.0);
    }

    #[test]
    fn yaml_parser_rejects_anchors_and_aliases_but_allows_ampersands_in_names() {
        let mut safe = AppConfig::default();
        safe.rtp.session_name = "Synth & Keys".into();
        safe.midi.input_device = Some("A&B Port".into());
        let safe_yaml = serde_yaml::to_string(&safe).unwrap();
        assert_eq!(AppConfig::parse_yaml(&safe_yaml).unwrap(), safe);

        let unquoted_ampersand = safe_yaml.replace("'Synth & Keys'", "Synth & Keys");
        assert!(AppConfig::parse_yaml(&unquoted_ampersand).is_ok());

        let anchor_bomb = format!("{safe_yaml}\n_anchor: &a [1, 2]\n_alias: *a\n");
        assert!(AppConfig::parse_yaml(&anchor_bomb).is_err());
    }

    #[test]
    fn config_validation_rejects_out_of_range_values_and_unc_paths() {
        let mut cfg = AppConfig::default();
        cfg.audio.sample_rate = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.audio.buffer_size = 0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.audio.gain_db = 99.0;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.rtp.port = u16::MAX;
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.audio.vst_path = Some(r"\\attacker\share\evil.dll".into());
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.audio.vst_path = Some(r"C:\Plugins\not_a_plugin.exe".into());
        assert!(cfg.validate().is_err());

        assert!(validate_local_file_path(r"\\server\share\cfg.yaml", &["yaml"]).is_err());
        assert!(validate_local_file_path(r"C:\tmp\cfg.txt", &["yaml", "yml"]).is_err());
        assert!(validate_local_file_path(r"C:\tmp\cfg.yaml", &["yaml", "yml"]).is_ok());
        assert!(validate_local_file_path(r"\\?\C:\tmp\cfg.yaml", &["yaml", "yml"]).is_ok());
        assert!(validate_local_file_path(r"\\?\UNC\server\share\cfg.yaml", &["yaml"]).is_err());
        assert!(validate_local_file_path(r"\\?\Volume{0000}\cfg.yaml", &["yaml"]).is_err());
        assert!(validate_local_file_path(r"C:\tmp\CON.yaml", &["yaml"]).is_err());
        assert!(validate_local_file_path(r"C:\tmp\nul", &[]).is_err());

        let multiline_quote = concat!(
            "rtp:\n  session_name: \"hello\n",
            "world\"\n_anchor: &a [1, 2]\n_alias: *a\n"
        );
        assert!(contains_yaml_anchor_or_alias(multiline_quote));
        let amp_inside_multiline = "rtp:\n  session_name: \"Synth &\n  Keys\"\n";
        assert!(!contains_yaml_anchor_or_alias(amp_inside_multiline));

        assert!(validate_local_file_path(r"relative\cfg.yaml", &["yaml"]).is_err());
        assert!(validate_local_file_path(r"C:\tmp\cfg.yaml:ads", &["yaml"]).is_err());
        assert!(validate_local_file_path(r"C:\tmp\CON\cfg.yaml", &["yaml"]).is_err());
    }

    #[test]
    fn yaml_block_scalar_quotes_do_not_hide_subsequent_anchors_or_aliases() {
        let block_with_single_quote = concat!(
            "rtp:\n",
            "  sessionName: |\n",
            "    don't desync single quotes\n",
            "\n",
            "    or \"double quotes\n",
            "_anchor: &a [1, 2]\n",
            "_alias: *a\n"
        );
        assert!(contains_yaml_anchor_or_alias(block_with_single_quote));

        let folded_with_modifiers = concat!(
            "rtp:\n",
            "  sessionName: >-2 # comment\n",
            "    it's fine\n",
            "  other: *alias\n"
        );
        assert!(contains_yaml_anchor_or_alias(folded_with_modifiers));

        let literal_ampersand_in_block = concat!(
            "rtp:\n",
            "  sessionName: |+\n",
            "    &literal *text\n",
            "  port: 5004\n"
        );
        assert!(!contains_yaml_anchor_or_alias(literal_ampersand_in_block));
    }

    #[test]
    fn yaml_lexical_desync_payloads_cannot_bypass_anchor_or_alias_rejection() {
        let cases = [
            "a: b:\"c\nd: &x [1,2]\ne: *x\n",
            "_x: [a:|\n  , &a [1, 2], *a]\n",
            "[a:#, &a [1, 2], *a]",
            "a: b-'c\nd: &x 1\ne: *x\n",
            "_x: [a: |\n  , &a [1, 2], *a]\n",
            "{\"a\":&x [1, 2], \"b\":*x}\n",
        ];
        for payload in cases {
            assert!(
                contains_yaml_anchor_or_alias(payload),
                "expected anchor/alias detection for payload: {payload:?}"
            );
            assert!(
                AppConfig::parse_yaml(payload).is_err(),
                "expected parse_yaml to reject payload: {payload:?}"
            );
        }
    }

    #[test]
    fn yaml_non_lf_line_breaks_cannot_bypass_anchor_or_alias_rejection() {
        // CRLF must be consumed as a single line break so blank lines stay exact.
        let crlf_lines: Vec<&[u8]> = YamlLines::new("a\r\nb\r\n\r\nc").collect();
        assert_eq!(
            crlf_lines.as_slice(),
            [&b"a"[..], &b"b"[..], &b""[..], &b"c"[..]]
        );

        let payloads = [
            "# comment\r_a: &a [1]\r_b: *a",
            "# comment\u{0085}_a: &a [1]\u{0085}_b: *a",
            "# comment\u{2028}_a: &a [1]\u{2028}_b: *a",
            "# comment\u{2029}_a: &a [1]\u{2029}_b: *a",
            "rtp:\n  sessionName: |\n    line\r_a: &a [1]\r_b: *a\n",
            "rtp:\n  sessionName: | # comment\r_a: &a [1]\r_b: *a\n",
            "rtp:\n  sessionName: |\n    line\u{0085}_a: &a [1]\u{0085}_b: *a\n",
        ];
        for payload in payloads {
            assert!(
                contains_yaml_anchor_or_alias(payload),
                "expected anchor/alias detection for payload: {payload:?}"
            );
            assert!(
                AppConfig::parse_yaml(payload).is_err(),
                "expected parse_yaml to reject payload: {payload:?}"
            );
        }

        // Valid YAML with CRLF line breaks and non-break UTF-8 characters still parses cleanly.
        let mut valid = AppConfig::default();
        valid.rtp.session_name = "Café — 90° & Synth".into();
        let crlf_yaml = serde_yaml::to_string(&valid).unwrap().replace('\n', "\r\n");
        assert!(!contains_yaml_anchor_or_alias(&crlf_yaml));
        assert_eq!(AppConfig::parse_yaml(&crlf_yaml).unwrap(), valid);
    }

    #[test]
    fn config_validation_checks_routing_maps_remote_ports_and_serialized_size() {
        let mut cfg = AppConfig::default();
        cfg.midi.routing_profiles.push(RoutingProfile {
            id: "p1".into(),
            name: "Bad CC".into(),
            enabled: true,
            channel_filter: None,
            note_min: None,
            note_max: None,
            cc_map: vec![RoutingMapping { from: 128, to: 1 }],
            program_map: vec![],
        });
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.midi.routing_profiles.push(RoutingProfile {
            id: "p2".into(),
            name: "Too Many CCs".into(),
            enabled: true,
            channel_filter: None,
            note_min: None,
            note_max: None,
            cc_map: (0..129)
                .map(|i| RoutingMapping {
                    from: (i % 128) as u8,
                    to: 0,
                })
                .collect(),
            program_map: vec![],
        });
        assert!(cfg.validate().is_err());

        let mut cfg = AppConfig::default();
        cfg.rtp.remotes.push(RtpRemoteEntry {
            id: "r1".into(),
            name: "Remote".into(),
            host: "127.0.0.1".into(),
            port: u16::MAX,
            auto_connect: true,
        });
        assert!(cfg.validate().is_err());

        cfg.rtp.remotes[0].port = 0;
        assert!(cfg.validate().is_err());

        cfg.rtp.remotes[0].port = 5004;
        assert!(cfg.validate().is_ok());

        let dir = tempdir().unwrap();
        let store = ConfigStore::with_path(dir.path().join("config.yaml"));
        let mut huge = AppConfig::default();
        huge.rtp.session_name = "a".repeat(MAX_CONFIG_BYTES + 16);
        assert!(store.save(&huge).is_err());
    }
}

#[cfg(test)]
mod reparse_tag_tests {
    use super::is_disallowed_reparse_tag;

    #[test]
    fn cloud_placeholder_tags_are_allowed() {
        for tag in [0x9000_001A_u32, 0x9000_101A, 0x9000_901A, 0x9000_F01A] {
            assert!(!is_disallowed_reparse_tag(tag), "{tag:#x}");
        }
    }

    #[test]
    fn symlinks_junctions_and_unknown_tags_are_rejected() {
        for tag in [
            0xA000_000C_u32, // symlink
            0xA000_0003,     // mount point / junction
            0x8000_001B,     // app exec link
            0x9000_001B,
            0x0000_0000,
        ] {
            assert!(is_disallowed_reparse_tag(tag), "{tag:#x}");
        }
    }
}
