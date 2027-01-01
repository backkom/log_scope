use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    net::{TcpStream, UdpSocket},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use regex::Regex;
use tauri::{Emitter, Manager};
use tauri::menu::{IconMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};

mod http_log;
mod update;
use update::{
    force_desktop_reinstall, get_desktop_build_info, get_desktop_latest_manifest_info,
    set_available_desktop_update,
};

#[derive(Clone, Debug, serde::Deserialize)]
struct MarkerKeywordRule {
    error: Vec<String>,
    warning: Vec<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct MarkerRuleEnabled {
    message_blocks: bool,
    error_stack: bool,
    json_event: bool,
    state_change: bool,
    keyword: bool,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct MarkerKindColors {
    error_stack: String,
    json_event: String,
    state_change: String,
    keyword_error: String,
    keyword_warning: String,
}

#[derive(Clone, Debug, serde::Deserialize)]
struct MarkerConfig {
    rule_enabled: MarkerRuleEnabled,
    kind_colors: MarkerKindColors,
    keyword_rules: MarkerKeywordRule,
    stack_trace_patterns: Vec<String>,
}

impl Default for MarkerConfig {
    fn default() -> Self {
        Self {
            rule_enabled: MarkerRuleEnabled {
                message_blocks: true,
                error_stack: true,
                json_event: true,
                state_change: true,
                keyword: true,
            },
            kind_colors: MarkerKindColors {
                error_stack: "#f46d75".to_string(),
                json_event: "#b693ff".to_string(),
                state_change: "#f0c84b".to_string(),
                keyword_error: "#f46d75".to_string(),
                keyword_warning: "#f0c84b".to_string(),
            },
            keyword_rules: MarkerKeywordRule {
                error: vec![
                    "error".to_string(),
                    "failed".to_string(),
                    "not found".to_string(),
                    "exception".to_string(),
                ],
                warning: vec![
                    "warn".to_string(),
                    "corrupt".to_string(),
                    "currupted".to_string(),
                ],
            },
            stack_trace_patterns: vec![
                "(Filename:".to_string(),
                "at ".to_string(),
                "[C]:".to_string(),
                "UnityEngine.".to_string(),
                "System.".to_string(),
                "SPGF.".to_string(),
                "Assets/".to_string(),
                ": in function ".to_string(),
                ": in main chunk".to_string(),
                ") [0x".to_string(),
            ],
        }
    }
}

struct AppState {
    next_session_id: AtomicU64,
    sessions: Mutex<HashMap<u64, Arc<Mutex<LogSession>>>>,
    session_sources: Mutex<HashMap<u64, SessionSource>>,
    socket_controls: Mutex<HashMap<u64, SocketControl>>,
    http_controls: Mutex<HashMap<u64, Arc<http_log::HttpLogControl>>>,
    http_client: reqwest::Client,
    http_meta_client: reqwest::Client,
    active_socket_connections: Arc<AtomicUsize>,
    socket_log_bytes: Arc<AtomicU64>,
    udp_discovery_active: Arc<AtomicBool>,
    marker_config: Mutex<MarkerConfig>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            next_session_id: AtomicU64::new(0),
            sessions: Mutex::new(HashMap::new()),
            session_sources: Mutex::new(HashMap::new()),
            socket_controls: Mutex::new(HashMap::new()),
            http_controls: Mutex::new(HashMap::new()),
            http_client: http_log::build_http_client(),
            http_meta_client: http_log::build_http_meta_client(),
            active_socket_connections: Arc::new(AtomicUsize::new(0)),
            socket_log_bytes: Arc::new(AtomicU64::new(0)),
            udp_discovery_active: Arc::new(AtomicBool::new(false)),
            marker_config: Mutex::new(MarkerConfig::default()),
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        let total_log_bytes = Arc::clone(&self.socket_log_bytes);
        if let Ok(controls) = self.socket_controls.get_mut() {
            for control in controls.values() {
                control.cleanup_on_exit.store(true, Ordering::Release);
                let _ = control.shutdown_stream.shutdown(std::net::Shutdown::Both);
                let path = control.path.clone();
                let log_bytes = Arc::clone(&control.log_bytes);
                let total_log_bytes = Arc::clone(&total_log_bytes);
                std::thread::spawn(move || {
                    cleanup_socket_log_file(&path, &log_bytes, &total_log_bytes)
                });
            }
        }
        if let Ok(http_controls) = self.http_controls.get_mut() {
            for control in http_controls.values() {
                control.cancelled.store(true, Ordering::Release);
                control.cleanup_on_exit.store(true, Ordering::Release);
                let path = control.path.clone();
                std::thread::spawn(move || http_log::cleanup_http_log_file(&path));
            }
        }
    }
}

#[derive(Clone)]
struct SessionSource {
    path: PathBuf,
    indexed_file_size: u64,
    indexed_modified_ns: u128,
    generation: u64,
}

struct SocketControl {
    shutdown_stream: TcpStream,
    cleanup_on_exit: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    reader_active: Arc<AtomicBool>,
    status_version: Arc<AtomicU64>,
    quota_exceeded: Arc<AtomicBool>,
    log_bytes: Arc<AtomicU64>,
    path: PathBuf,
    host: String,
    port: u16,
}

struct SocketSlotReservation {
    slots: Arc<AtomicUsize>,
    active: bool,
}

struct SocketReconnectReservation {
    connected: Arc<AtomicBool>,
    active: bool,
}

impl SocketSlotReservation {
    fn reserve(slots: Arc<AtomicUsize>) -> Result<Self, String> {
        slots
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
                (count < 4).then_some(count + 1)
            })
            .map_err(|_| "最多同时连接 4 个 Socket".to_string())?;
        Ok(Self { slots, active: true })
    }

    fn commit(&mut self) {
        self.active = false;
    }
}

impl Drop for SocketSlotReservation {
    fn drop(&mut self) {
        if self.active {
            self.slots.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl SocketReconnectReservation {
    fn reserve(connected: Arc<AtomicBool>) -> Result<Self, String> {
        connected
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "socket session is already connected or reconnecting".to_string())?;
        Ok(Self { connected, active: true })
    }

    fn commit(&mut self) {
        self.active = false;
    }
}

impl Drop for SocketReconnectReservation {
    fn drop(&mut self) {
        if self.active {
            self.connected.store(false, Ordering::Release);
        }
    }
}

struct LogSession {
    path: PathBuf,
    file_size: u64,
    modified_time_ns: u128,
    line_offsets: Vec<u64>,
    markers: Vec<LogMarker>,
    marker_payloads: HashMap<String, MarkerPayload>,
    shader_variant_missing_entries: Vec<String>,
    index_duration_ms: u128,
    ended_with_newline: bool,
}

struct SearchSnapshot {
    path: PathBuf,
    line_offsets: Vec<u64>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogFileMetadata {
    session_id: u64,
    path: String,
    file_size: u64,
    line_count: usize,
    index_duration_ms: u128,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogRefreshMetadata {
    session_id: u64,
    path: String,
    file_size: u64,
    line_count: usize,
    marker_count: usize,
    appended_bytes: u64,
    appended_lines: usize,
    was_truncated: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogSourceChange {
    session_id: u64,
    has_updates: bool,
    file_size: u64,
    modified_ns: u128,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogSocketStatus {
    status: &'static str,
    version: u64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SocketConnectMetadata {
    session_id: u64,
    host: String,
    port: u16,
    path: String,
    line_count: usize,
    protocol: &'static str,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscoveredServer {
    host: String,
    port: u16,
    hostname: String,
}

/// UDP broadcast discovery port (same as Python server).
const DISCOVERY_PORT: u16 = 9876;
const MAX_SOCKET_LOG_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_SOCKET_LOG_BYTES: u64 = 1024 * 1024 * 1024;
const SOCKET_LOG_QUOTA_ERROR: &str = "socket log quota exceeded";
const MAX_MARKER_PAYLOAD_BYTES: usize = 1024 * 1024;

/// Built-in palette for favorite color tags.
///
/// Must stay in sync with `FAVORITE_COLORS` in `src/main.tsx`.
const FAVORITE_COLORS: [&str; 8] = [
    "#60a5fa", "#34d399", "#fbbf24", "#f87171", "#a78bfa", "#f472b6", "#22d3ee", "#94a3b8",
];
const DEFAULT_FAVORITE_COLOR: &str = "#60a5fa";

fn default_favorite_color() -> String {
    DEFAULT_FAVORITE_COLOR.to_string()
}

/// Clamp any stored color back to the built-in palette so the menu icon renderer
/// never has to deal with arbitrary values.
fn normalize_favorite_color(color: &str) -> String {
    let normalized = color.trim().to_ascii_lowercase();
    FAVORITE_COLORS
        .iter()
        .find(|candidate| **candidate == normalized)
        .map(|candidate| candidate.to_string())
        .unwrap_or_else(default_favorite_color)
}

fn parse_hex_color(color: &str) -> Option<(u8, u8, u8)> {
    let hex = color.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

/// Render a filled, anti-aliased circle used as the color tag in front of a
/// favorite menu item. macOS scales the icon to 18pt height, Windows downsamples
/// it to 16x16, so a 36x36 source keeps the disc crisp on both.
fn favorite_color_icon(color: &str) -> Option<tauri::image::Image<'static>> {
    const SIZE: u32 = 36;
    let (r, g, b) = parse_hex_color(color)?;
    let center = (SIZE as f32 - 1.0) / 2.0;
    // Keep a small transparent margin so the disc does not touch the menu row
    // edges and visually matches the text line height better.
    let radius = center - 3.0;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let distance = (dx * dx + dy * dy).sqrt();
            // Smooth one-pixel falloff so the disc does not look pixelated.
            let coverage = (radius + 0.5 - distance).clamp(0.0, 1.0);
            rgba.push(r);
            rgba.push(g);
            rgba.push(b);
            rgba.push((coverage * 255.0).round() as u8);
        }
    }
    Some(tauri::image::Image::new_owned(rgba, SIZE, SIZE))
}

/// Red notification dot shown in front of the update menu item. Reuses the
/// anti-aliased disc renderer so it stays crisp on macOS and Windows.
fn update_badge_icon() -> Option<tauri::image::Image<'static>> {
    favorite_color_icon("#ef4444")
}

/// Give every LogScope process the same Windows taskbar identity. Without this,
/// an older LogScope install (different exe path) and the newly installed MSI
/// are grouped as two separate tasks, so the taskbar shows two icons.
#[cfg(windows)]
fn set_windows_app_user_model_id() {
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;

    const APP_USER_MODEL_ID: &str = "com.logscope.viewer";
    let wide: Vec<u16> = APP_USER_MODEL_ID
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call.
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
    }
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", default)]
struct PersistedStore {
    schema_version: u32,
    recent_files: Vec<PersistedFileSource>,
    recent_sockets: Vec<PersistedSocketSource>,
    #[serde(default)]
    http_server_url: String,
    #[serde(default)]
    recent_http_servers: Vec<String>,
    #[serde(default)]
    favorites: Vec<PersistedFavorite>,
    last_source: Option<PersistedDataSource>,
    ui_state: PersistedUiState,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedFavorite {
    kind: String,
    path: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    hostname: Option<String>,
    display_name: String,
    #[serde(default = "default_favorite_color")]
    color: String,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedFileSource {
    path: String,
    display_name: String,
    last_opened_at: u64,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedSocketSource {
    host: String,
    port: u16,
    hostname: Option<String>,
    display_name: String,
    last_opened_at: u64,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct PersistedDataSource {
    kind: String,
    path: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    hostname: Option<String>,
}

#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", default)]
struct PersistedUiState {
    theme: String,
    follow_tail: bool,
    show_source_panel: bool,
    show_global_minimap: bool,
    show_local_minimap: bool,
    log_color_mode: String,
    search_query: String,
    search_case_sensitive: bool,
    search_regex: bool,
    search_whole_word: bool,
    search_wrap_around: bool,
    search_find_all: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogLine {
    line_number: usize,
    text: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogLineRange {
    session_id: u64,
    start_line: usize,
    line_count: usize,
    total_lines: usize,
    lines: Vec<LogLine>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogMarker {
    id: String,
    kind: String,
    title: String,
    color: String,
    keyword_class: String,
    start_line: usize,
    end_line: usize,
    start_byte: u64,
    end_byte: u64,
    line_time: String,
    direction: String,
    message_id: u64,
    message_name: String,
    lane_ratio: f64,
    parse_status: String,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MarkerPayload {
    marker_id: String,
    raw_text: String,
    parse_status: String,
    parsed_json: Option<serde_json::Value>,
    parse_error: Option<String>,
    was_truncated: bool,
    original_bytes: usize,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogMarkerRange {
    session_id: u64,
    total_markers: usize,
    shader_variant_missing_count: usize,
    markers: Vec<LogMarker>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogSearchMatch {
    line_number: usize,
    start_column: usize,
    end_column: usize,
    line_preview: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LogSearchResult {
    session_id: u64,
    query: String,
    direction: String,
    case_sensitive: bool,
    use_regex: bool,
    whole_word: bool,
    start_line: usize,
    scanned_lines: usize,
    total_lines: usize,
    total_matches: usize,
    active_match_index: usize,
    duration_ms: u128,
    truncated: bool,
    wrapped: bool,
    matches: Vec<LogSearchMatch>,
}

#[derive(Clone)]
struct SearchCandidate {
    line_number: usize,
    start_column: usize,
    end_column: usize,
    line_preview: String,
    match_index: usize,
}

struct MessageHeader {
    line_time: String,
    direction: String,
    message_id: u64,
    message_name: String,
}

struct OpenMarker {
    header: MessageHeader,
    id: String,
    start_line: usize,
    start_byte: u64,
    body_lines: Vec<String>,
}

struct OpenTextBlock {
    id: String,
    kind: String,
    title: String,
    color: String,
    line_time: String,
    start_line: usize,
    start_byte: u64,
    lines: Vec<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SocketFrame {
    version: u16,
    record_type: String,
    payload: Option<String>,
    records: Option<Vec<SocketRecord>>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SocketRecord {
    text: String,
}

#[tauri::command]
async fn open_log_file(
    path: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<LogFileMetadata, String> {
    let config = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?
        .clone();
    let path_buf = canonicalize_path(PathBuf::from(path)).map_err(|err| err.to_string())?;
    let session = tauri::async_runtime::spawn_blocking(move || LogSession::open(path_buf, &config))
        .await
        .map_err(|err| format!("failed to join file indexing task: {err}"))?
        .map_err(|err| err.to_string())?;
    let session_id = state.next_session_id.fetch_add(1, Ordering::Relaxed) + 1;
    let metadata = LogFileMetadata {
        session_id,
        path: session.path.to_string_lossy().into_owned(),
        file_size: session.file_size,
        line_count: session.line_offsets.len(),
        index_duration_ms: session.index_duration_ms,
    };

    state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?
        .insert(
            session_id,
            SessionSource {
                path: PathBuf::from(metadata.path.as_str()),
                indexed_file_size: metadata.file_size,
                indexed_modified_ns: file_modified_time_ns(&PathBuf::from(metadata.path.as_str())),
                generation: 0,
            },
        );
    state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .insert(session_id, Arc::new(Mutex::new(session)));
    if let Err(err) = remember_recent_file(&app, metadata.path.clone()) {
        eprintln!("log_scope could not update recent files: {err}");
    }

    Ok(metadata)
}

#[tauri::command]
async fn register_log_file(
    path: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<LogFileMetadata, String> {
    let path_buf = canonicalize_path(PathBuf::from(path)).map_err(|err| err.to_string())?;
    let metadata = fs::metadata(&path_buf).map_err(|err| err.to_string())?;
    if !metadata.is_file() {
        return Err("选择的数据源不是文件".to_string());
    }
    File::open(&path_buf).map_err(|err| err.to_string())?;
    let session_id = state.next_session_id.fetch_add(1, Ordering::Relaxed) + 1;
    let path = path_buf.to_string_lossy().into_owned();
    let indexed_modified_ns = file_modified_time_ns(&path_buf);
    state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?
        .insert(
            session_id,
            SessionSource {
                path: path_buf,
                indexed_file_size: metadata.len(),
                indexed_modified_ns,
                generation: 0,
            },
        );
    if let Err(err) = remember_recent_file(&app, path.clone()) {
        eprintln!("log_scope could not update recent files: {err}");
    }
    Ok(LogFileMetadata {
        session_id,
        path,
        file_size: metadata.len(),
        line_count: 0,
        index_duration_ms: 0,
    })
}

#[tauri::command]
async fn load_log_session(
    session_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<LogFileMetadata, String> {
    if let Some(session) = state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .get(&session_id)
        .cloned()
    {
        let session = session.lock().map_err(|_| "log session state is unavailable".to_string())?;
        return Ok(LogFileMetadata {
            session_id,
            path: session.path.to_string_lossy().into_owned(),
            file_size: session.file_size,
            line_count: session.line_offsets.len(),
            index_duration_ms: session.index_duration_ms,
        });
    }

    let source = state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?
        .get(&session_id)
        .cloned()
        .ok_or_else(|| format!("log session {session_id} was closed"))?;
    let source_snapshot_generation = source.generation;
    let config = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?
        .clone();
    let path = source.path.clone();
    let session = tauri::async_runtime::spawn_blocking(move || LogSession::open(path, &config))
        .await
        .map_err(|err| format!("failed to join log indexing task: {err}"))?
        .map_err(|err| err.to_string())?;
    let metadata = LogFileMetadata {
        session_id,
        path: session.path.to_string_lossy().into_owned(),
        file_size: session.file_size,
        line_count: session.line_offsets.len(),
        index_duration_ms: session.index_duration_ms,
    };
    let mut sources = state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?;
    let Some(source) = sources.get_mut(&session_id) else {
        return Err(format!("log session {session_id} was closed while indexing"));
    };
    if source.generation != source_snapshot_generation {
        return Err(format!("log session {session_id} was unloaded while indexing"));
    }
    source.indexed_file_size = metadata.file_size;
    source.indexed_modified_ns = file_modified_time_ns(&source.path);
    state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .insert(session_id, Arc::new(Mutex::new(session)));
    drop(sources);
    Ok(metadata)
}

#[tauri::command]
fn unload_log_session(session_id: u64, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let mut sources = state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?;
    if let Some(source) = sources.get_mut(&session_id) {
        source.generation = source.generation.wrapping_add(1);
    }
    state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .remove(&session_id);
    drop(sources);
    Ok(())
}

#[tauri::command]
async fn connect_log_socket(
    host: String,
    port: u16,
    hostname: Option<String>,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<SocketConnectMetadata, String> {
    let normalized_host = host.trim().to_string();
    if normalized_host.is_empty() {
        return Err("请输入 socket host".to_string());
    }
    let mut reservation =
        SocketSlotReservation::reserve(Arc::clone(&state.active_socket_connections))?;

    let address = format!("{normalized_host}:{port}");
    let connect_host = normalized_host.clone();
    let stream = tauri::async_runtime::spawn_blocking(move || TcpStream::connect(address))
        .await
        .map_err(|err| format!("failed to join socket connect task: {err}"))?
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::ConnectionRefused {
                format!(
                    "failed to connect socket: {err}. target={connect_host}:{port}. \
possible causes: server is only listening on 127.0.0.1, the discovered port is stale after restart, or firewall blocked inbound TCP."
                )
            } else {
                format!("failed to connect socket: {err}")
            }
        })?;
    let shutdown_stream = stream
        .try_clone()
        .map_err(|err| format!("failed to create socket shutdown handle: {err}"))?;

    let config = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?
        .clone();
    let session_id = state.next_session_id.fetch_add(1, Ordering::Relaxed) + 1;
    let created_at_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let socket_dir = std::env::temp_dir().join("log_scope").join("socket");
    fs::create_dir_all(&socket_dir)
        .map_err(|err| format!("failed to create socket log dir: {err}"))?;
    let safe_host = safe_socket_filename_part(&normalized_host);
    let path = socket_dir.join(format!("socket-{session_id}-{created_at_ns}-{safe_host}-{port}.log"));
    File::options()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|err| format!("failed to create socket log file: {err}"))?;
    let session = match LogSession::open(path.clone(), &config) {
        Ok(session) => session,
        Err(err) => {
            let _ = fs::remove_file(&path);
            return Err(err.to_string());
        }
    };
    state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?
        .insert(
            session_id,
            SessionSource {
                path: path.clone(),
                indexed_file_size: 0,
                indexed_modified_ns: file_modified_time_ns(&path),
                generation: 0,
            },
        );
    state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .insert(session_id, Arc::new(Mutex::new(session)));
    let cleanup_on_exit = Arc::new(AtomicBool::new(false));
    let connected = Arc::new(AtomicBool::new(true));
    let reader_active = Arc::new(AtomicBool::new(true));
    let status_version = Arc::new(AtomicU64::new(0));
    let quota_exceeded = Arc::new(AtomicBool::new(false));
    let log_bytes = Arc::new(AtomicU64::new(0));
    state
        .socket_controls
        .lock()
        .map_err(|_| "socket control state is unavailable".to_string())?
        .insert(
            session_id,
            SocketControl {
                shutdown_stream,
                cleanup_on_exit: Arc::clone(&cleanup_on_exit),
                connected: Arc::clone(&connected),
                reader_active: Arc::clone(&reader_active),
                status_version: Arc::clone(&status_version),
                quota_exceeded: Arc::clone(&quota_exceeded),
                log_bytes: Arc::clone(&log_bytes),
                path: path.clone(),
                host: normalized_host.clone(),
                port,
            },
        );
    reservation.commit();

    let writer_path = path.clone();
    let app_handle = app.clone();
    let socket_slots = Arc::clone(&state.active_socket_connections);
    let socket_total_bytes = Arc::clone(&state.socket_log_bytes);
    let reader_log_bytes = Arc::clone(&log_bytes);
    let reader_quota_exceeded = Arc::clone(&quota_exceeded);
    let reader_active_flag = Arc::clone(&reader_active);
    let reader_status_version = Arc::clone(&status_version);
    tauri::async_runtime::spawn_blocking(move || {
        emit_log_socket_status(&app_handle, session_id, &reader_status_version, "connected");
        let result = read_socket_frames_to_file(
            stream,
            writer_path.clone(),
            app_handle.clone(),
            session_id,
            Arc::clone(&reader_log_bytes),
            Arc::clone(&socket_total_bytes),
        );
        if connected.swap(false, Ordering::AcqRel) {
            socket_slots.fetch_sub(1, Ordering::AcqRel);
        }
        if let Err(err) = result {
            eprintln!("log_scope socket reader stopped: {err}");
            let quota = err.to_string() == SOCKET_LOG_QUOTA_ERROR;
            if quota {
                reader_quota_exceeded.store(true, Ordering::Release);
            }
            emit_log_socket_status(
                &app_handle,
                session_id,
                &reader_status_version,
                if quota { "quota" } else { "disconnected" },
            );
        }
        reader_active_flag.store(false, Ordering::Release);
        if cleanup_on_exit.load(Ordering::Relaxed) {
            cleanup_socket_log_file(&writer_path, &reader_log_bytes, &socket_total_bytes);
        }
    });

    if let Err(err) = remember_recent_socket(&app, normalized_host.clone(), port, hostname) {
        eprintln!("log_scope could not update recent sockets: {err}");
    }

    Ok(SocketConnectMetadata {
        session_id,
        host: normalized_host,
        port,
        path: path.to_string_lossy().into_owned(),
        line_count: 0,
        protocol: "logscope-frame-v1",
    })
}

#[tauri::command]
async fn reconnect_log_socket(
    session_id: u64,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let (
        host,
        port,
        path,
        cleanup_on_exit,
        quota_exceeded,
        log_bytes,
        connected,
        reader_active,
        status_version,
        mut reconnect,
    ) = {
        let sources = state
            .session_sources
            .lock()
            .map_err(|_| "log source state is unavailable".to_string())?;
        let source = sources
            .get(&session_id)
            .cloned()
            .ok_or_else(|| format!("socket session {session_id} was closed"))?;
        let controls = state
            .socket_controls
            .lock()
            .map_err(|_| "socket control state is unavailable".to_string())?;
        let control = controls
            .get(&session_id)
            .ok_or_else(|| format!("socket session {session_id} is unavailable"))?;
        if control.connected.load(Ordering::Acquire) {
            return Err(format!("socket session {session_id} is already connected"));
        }
        if control.quota_exceeded.load(Ordering::Acquire) {
            return Err("该 Socket 日志已达到临时存储上限，不能继续接收".to_string());
        }
        if control.reader_active.load(Ordering::Acquire) {
            return Err("Socket reader is still stopping; retry reconnect shortly".to_string());
        }
        let connected = Arc::clone(&control.connected);
        let reconnect = SocketReconnectReservation::reserve(Arc::clone(&connected))?;
        (
            control.host.clone(),
            control.port,
            source.path,
            Arc::clone(&control.cleanup_on_exit),
            Arc::clone(&control.quota_exceeded),
            Arc::clone(&control.log_bytes),
            connected,
            Arc::clone(&control.reader_active),
            Arc::clone(&control.status_version),
            reconnect,
        )
    };
    let mut reservation =
        SocketSlotReservation::reserve(Arc::clone(&state.active_socket_connections))?;
    let address = format!("{host}:{port}");
    let connect_host = host.clone();
    let stream = tauri::async_runtime::spawn_blocking(move || TcpStream::connect(address))
        .await
        .map_err(|err| format!("failed to join socket reconnect task: {err}"))?
        .map_err(|err| format!("failed to reconnect socket: {err}. target={connect_host}:{port}"))?;
    let shutdown_stream = stream
        .try_clone()
        .map_err(|err| format!("failed to create socket shutdown handle: {err}"))?;
    let sources = state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?;
    if !sources.contains_key(&session_id) {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return Err(format!("socket session {session_id} was closed"));
    }
    let mut controls = state
        .socket_controls
        .lock()
        .map_err(|_| "socket control state is unavailable".to_string())?;
    let Some(current) = controls.get(&session_id) else {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return Err(format!("socket session {session_id} was closed"));
    };
    if !Arc::ptr_eq(&current.connected, &connected) {
        let _ = stream.shutdown(std::net::Shutdown::Both);
        return Err(format!("socket session {session_id} changed during reconnect"));
    }
    cleanup_on_exit.store(false, Ordering::Release);
    reader_active.store(true, Ordering::Release);
    controls.insert(
        session_id,
        SocketControl {
            shutdown_stream,
            cleanup_on_exit: Arc::clone(&cleanup_on_exit),
            connected: Arc::clone(&connected),
            reader_active: Arc::clone(&reader_active),
            status_version: Arc::clone(&status_version),
            quota_exceeded: Arc::clone(&quota_exceeded),
            log_bytes: Arc::clone(&log_bytes),
            path: path.clone(),
            host,
            port,
        },
    );
    drop(controls);
    drop(sources);
    reservation.commit();
    reconnect.commit();
    let app_handle = app.clone();
    let socket_slots = Arc::clone(&state.active_socket_connections);
    let socket_total_bytes = Arc::clone(&state.socket_log_bytes);
    let reader_log_bytes = Arc::clone(&log_bytes);
    let reader_quota_exceeded = Arc::clone(&quota_exceeded);
    let reader_active_flag = Arc::clone(&reader_active);
    let reader_status_version = Arc::clone(&status_version);
    tauri::async_runtime::spawn_blocking(move || {
        emit_log_socket_status(&app_handle, session_id, &reader_status_version, "connected");
        let result = read_socket_frames_to_file(
            stream,
            path.clone(),
            app_handle.clone(),
            session_id,
            Arc::clone(&reader_log_bytes),
            Arc::clone(&socket_total_bytes),
        );
        if connected.swap(false, Ordering::AcqRel) {
            socket_slots.fetch_sub(1, Ordering::AcqRel);
        }
        if let Err(err) = result {
            eprintln!("log_scope socket reader stopped: {err}");
            let quota = err.to_string() == SOCKET_LOG_QUOTA_ERROR;
            if quota {
                reader_quota_exceeded.store(true, Ordering::Release);
            }
            emit_log_socket_status(
                &app_handle,
                session_id,
                &reader_status_version,
                if quota { "quota" } else { "disconnected" },
            );
        }
        reader_active_flag.store(false, Ordering::Release);
        if cleanup_on_exit.load(Ordering::Relaxed) {
            cleanup_socket_log_file(&path, &reader_log_bytes, &socket_total_bytes);
        }
    });
    Ok(())
}

#[tauri::command]
async fn start_udp_discovery(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    // If already active, stop the previous listener first
    state.udp_discovery_active.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    state.udp_discovery_active.store(true, Ordering::SeqCst);

    let active_flag = Arc::clone(&state.udp_discovery_active);
    let app_handle = app.clone();

    std::thread::spawn(move || {
        let socket = match UdpSocket::bind(format!("0.0.0.0:{DISCOVERY_PORT}")) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("failed to bind UDP discovery port {DISCOVERY_PORT}: {e}");
                return;
            }
        };
        let _ = socket.set_read_timeout(Some(Duration::from_secs(1)));

        let mut buf = [0u8; 1024];
        while active_flag.load(Ordering::SeqCst) {
            match socket.recv_from(&mut buf) {
                Ok((len, addr)) => {
                    if let Ok(text) = std::str::from_utf8(&buf[..len]) {
                        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                            if value.get("protocol").and_then(|v| v.as_str())
                                == Some("logscope-discovery-v1")
                            {
                                let advertised_host = value
                                    .get("host")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .trim();
                                let host = if advertised_host.is_empty()
                                    || advertised_host == "127.0.0.1"
                                    || advertised_host == "0.0.0.0"
                                    || advertised_host.eq_ignore_ascii_case("localhost")
                                {
                                    addr.ip().to_string()
                                } else {
                                    advertised_host.to_string()
                                };
                                let server = DiscoveredServer {
                                    host,
                                    port: value
                                        .get("port")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(0) as u16,
                                    hostname: value
                                        .get("hostname")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string(),
                                };
                                if !server.host.is_empty() && server.port > 0 {
                                    let _ = app_handle.emit(
                                        "udp-server-discovered",
                                        &server,
                                    );
                                }
                            }
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    // Timeout — check stop flag and loop
                }
                Err(_) => break,
            }
        }
    });

    Ok(())
}

#[tauri::command]
fn stop_udp_discovery(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.udp_discovery_active.store(false, Ordering::SeqCst);
    Ok(())
}

#[tauri::command]
fn get_persisted_state(app: tauri::AppHandle) -> Result<PersistedStore, String> {
    load_persisted_store(&app).map_err(|err| err.to_string())
}

#[tauri::command]
fn save_ui_state(
    ui_state: PersistedUiState,
    app: tauri::AppHandle,
) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store.ui_state = sanitize_ui_state(ui_state);
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    Ok(store)
}

#[tauri::command]
fn save_http_server_url(url: String, app: tauri::AppHandle) -> Result<PersistedStore, String> {
    let normalized = http_log::normalize_http_server_url(&url)?;
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store.http_server_url = normalized.clone();
    store.recent_http_servers.retain(|item| item != &normalized);
    store.recent_http_servers.insert(0, normalized);
    store.recent_http_servers.truncate(10);
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    Ok(store)
}

#[tauri::command]
async fn fetch_http_service_logs(
    server_url: String,
    project: Option<String>,
    package: Option<String>,
    rid: Option<String>,
    rolename: Option<String>,
    udid: Option<String>,
    limit: Option<u32>,
    state: tauri::State<'_, AppState>,
) -> Result<http_log::HttpServiceLogListResponse, String> {
    http_log::fetch_service_log_list(
        &state.http_client,
        &server_url,
        project.as_deref(),
        package.as_deref(),
        rid.as_deref(),
        rolename.as_deref(),
        udid.as_deref(),
        limit,
    )
    .await
}

#[tauri::command]
async fn fetch_http_service_log_by_id(
    server_url: String,
    log_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<Option<http_log::HttpServiceLogItem>, String> {
    http_log::fetch_service_log_by_id(&state.http_meta_client, &server_url, log_id).await
}

#[tauri::command]
async fn open_http_log(
    server_url: String,
    log_id: u64,
    file_name: String,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<http_log::HttpOpenMetadata, String> {
    let normalized_url = http_log::normalize_http_server_url(&server_url)?;
    let config = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?
        .clone();
    let session_id = state.next_session_id.fetch_add(1, Ordering::Relaxed) + 1;
    let created_at_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let http_dir = std::env::temp_dir().join("log_scope").join("http");
    fs::create_dir_all(&http_dir)
        .map_err(|err| format!("failed to create http log dir: {err}"))?;
    let safe_name = http_log::safe_http_filename_part(&file_name);
    let path = http_dir.join(format!("http-{session_id}-{created_at_ns}-{log_id}-{safe_name}.log"));
    File::options()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|err| format!("failed to create http log file: {err}"))?;
    let session = match LogSession::open(path.clone(), &config) {
        Ok(session) => session,
        Err(err) => {
            let _ = fs::remove_file(&path);
            return Err(err.to_string());
        }
    };
    state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?
        .insert(
            session_id,
            SessionSource {
                path: path.clone(),
                indexed_file_size: 0,
                indexed_modified_ns: file_modified_time_ns(&path),
                generation: 0,
            },
        );
    state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .insert(session_id, Arc::new(Mutex::new(session)));
    let control = Arc::new(http_log::HttpLogControl::new(
        normalized_url.clone(),
        log_id,
        path.clone(),
    ));
    state
        .http_controls
        .lock()
        .map_err(|_| "http control state is unavailable".to_string())?
        .insert(session_id, Arc::clone(&control));

    let client = state.http_client.clone();
    let app_handle = app.clone();
    tauri::async_runtime::spawn(async move {
        http_log::run_initial_http_download(client, app_handle, session_id, control).await;
    });

    Ok(http_log::HttpOpenMetadata {
        session_id,
        server_url: normalized_url,
        log_id,
        path: path.to_string_lossy().into_owned(),
        file_size: 0,
        line_count: 0,
    })
}

#[tauri::command]
fn get_log_http_status(
    session_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<http_log::LogHttpStatus, String> {
    let controls = state
        .http_controls
        .lock()
        .map_err(|_| "http control state is unavailable".to_string())?;
    let control = controls
        .get(&session_id)
        .ok_or_else(|| format!("http session {session_id} was not found"))?;
    Ok(control.snapshot_status())
}

#[tauri::command]
async fn retry_http_log_sync(
    session_id: u64,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let control = {
        let controls = state
            .http_controls
            .lock()
            .map_err(|_| "http control state is unavailable".to_string())?;
        Arc::clone(
            controls
                .get(&session_id)
                .ok_or_else(|| format!("http session {session_id} was not found"))?,
        )
    };
    control.remote_deleted.store(false, Ordering::Release);
    http_log::sync_http_log_delta(&state.http_client, &app, session_id, &control).await
}

#[tauri::command]
fn remove_recent_file(path: String, app: tauri::AppHandle) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store.recent_files.retain(|source| source.path != path);
    if store.last_source.as_ref().is_some_and(|source| {
        source.kind == "file" && source.path.as_deref() == Some(path.as_str())
    }) {
        store.last_source = None;
    }
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    load_persisted_store(&app).map_err(|err| err.to_string())
}

#[tauri::command]
fn remove_recent_socket(
    host: String,
    port: u16,
    app: tauri::AppHandle,
) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store
        .recent_sockets
        .retain(|source| source.host != host || source.port != port);
    if store.last_source.as_ref().is_some_and(|source| {
        source.kind == "socket"
            && source.host.as_deref() == Some(host.as_str())
            && source.port == Some(port)
    }) {
        store.last_source = None;
    }
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    load_persisted_store(&app).map_err(|err| err.to_string())
}

#[tauri::command]
fn add_favorite_file(
    path: String,
    custom_name: Option<String>,
    color: Option<String>,
    app: tauri::AppHandle,
) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store.favorites.retain(|fav| !(fav.kind == "file" && fav.path.as_deref() == Some(path.as_str())));
    let display_name = custom_name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| path.clone());
    store.favorites.insert(0, PersistedFavorite {
        kind: "file".to_string(),
        path: Some(path),
        host: None,
        port: None,
        hostname: None,
        display_name,
        color: normalize_favorite_color(color.as_deref().unwrap_or_default()),
    });
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    deferred_update_app_menu(&app);
    load_persisted_store(&app).map_err(|err| err.to_string())
}

#[tauri::command]
fn add_favorite_socket(
    host: String,
    port: u16,
    hostname: Option<String>,
    custom_name: Option<String>,
    color: Option<String>,
    app: tauri::AppHandle,
) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store.favorites.retain(|fav| !(fav.kind == "socket" && fav.host.as_deref() == Some(host.as_str()) && fav.port == Some(port)));
    let full_addr = format!("{host}:{port}");
    let display_name = custom_name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or(full_addr);
    store.favorites.insert(0, PersistedFavorite {
        kind: "socket".to_string(),
        path: None,
        host: Some(host),
        port: Some(port),
        hostname,
        display_name,
        color: normalize_favorite_color(color.as_deref().unwrap_or_default()),
    });
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    deferred_update_app_menu(&app);
    load_persisted_store(&app).map_err(|err| err.to_string())
}

#[tauri::command]
fn remove_favorite(
    kind: String,
    path: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    app: tauri::AppHandle,
) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    store.favorites.retain(|fav| {
        if fav.kind != kind {
            return true;
        }
        if kind == "file" {
            fav.path != path
        } else {
            fav.host != host || fav.port != port
        }
    });
    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    deferred_update_app_menu(&app);
    load_persisted_store(&app).map_err(|err| err.to_string())
}

fn apply_favorite_update(
    favorites: &mut [PersistedFavorite],
    kind: &str,
    path: Option<&str>,
    host: Option<&str>,
    port: Option<u16>,
    custom_name: Option<&str>,
    color: Option<&str>,
) -> Result<(), String> {
    let favorite = favorites
        .iter_mut()
        .find(|fav| {
            if fav.kind != kind {
                return false;
            }
            if kind == "file" {
                fav.path.as_deref() == path
            } else {
                fav.host.as_deref() == host && fav.port == port
            }
        })
        .ok_or_else(|| "收藏项不存在".to_string())?;

    let fallback_name = if kind == "file" {
        path.unwrap_or_default().to_string()
    } else {
        format!("{}:{}", host.unwrap_or_default(), port.unwrap_or_default())
    };
    favorite.display_name = custom_name
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or(fallback_name);
    if let Some(color) = color {
        favorite.color = normalize_favorite_color(color);
    }

    Ok(())
}

#[tauri::command]
fn update_favorite(
    kind: String,
    path: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    custom_name: Option<String>,
    color: Option<String>,
    app: tauri::AppHandle,
) -> Result<PersistedStore, String> {
    let mut store = load_persisted_store(&app).map_err(|err| err.to_string())?;
    apply_favorite_update(
        &mut store.favorites,
        &kind,
        path.as_deref(),
        host.as_deref(),
        port,
        custom_name.as_deref(),
        color.as_deref(),
    )?;

    save_persisted_store(&app, &store).map_err(|err| err.to_string())?;
    deferred_update_app_menu(&app);
    load_persisted_store(&app).map_err(|err| err.to_string())
}

#[tauri::command]
fn get_log_lines(
    session_id: u64,
    start_line: usize,
    line_count: usize,
    state: tauri::State<'_, AppState>,
) -> Result<LogLineRange, String> {
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let session = session
        .lock()
        .map_err(|_| format!("log session {session_id} is unavailable"))?;

    session
        .read_lines(session_id, start_line, line_count)
        .map_err(|err| err.to_string())
}

#[tauri::command]
fn get_log_markers(
    session_id: u64,
    start_line: Option<usize>,
    end_line: Option<usize>,
    state: tauri::State<'_, AppState>,
) -> Result<LogMarkerRange, String> {
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let session = session
        .lock()
        .map_err(|_| format!("log session {session_id} is unavailable"))?;
    let start_line = start_line.unwrap_or(1);
    let end_line = end_line.unwrap_or(usize::MAX);
    let markers = session
        .markers
        .iter()
        .filter(|marker| marker.end_line >= start_line && marker.start_line <= end_line)
        .cloned()
        .collect::<Vec<_>>();

    Ok(LogMarkerRange {
        session_id,
        total_markers: session.markers.len(),
        shader_variant_missing_count: session.shader_variant_missing_entries.len(),
        markers,
    })
}

#[tauri::command]
fn get_shader_variant_missing_logs(
    session_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let session = session
        .lock()
        .map_err(|_| format!("log session {session_id} is unavailable"))?;
    Ok(session.shader_variant_missing_entries.join("\n"))
}

#[tauri::command]
fn get_marker_payload(
    session_id: u64,
    marker_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<MarkerPayload, String> {
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let session = session
        .lock()
        .map_err(|_| format!("log session {session_id} is unavailable"))?;
    let payload = session
        .marker_payloads
        .get(&marker_id)
        .cloned()
        .ok_or_else(|| format!("marker {marker_id} was not found"))?;

    Ok(limit_marker_payload_for_ui(payload))
}

#[tauri::command]
fn get_marker_copy_text(
    session_id: u64,
    marker_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<String, String> {
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let session = session
        .lock()
        .map_err(|_| format!("log session {session_id} is unavailable"))?;
    let marker = session
        .markers
        .iter()
        .find(|marker| marker.id == marker_id)
        .cloned()
        .ok_or_else(|| format!("marker {marker_id} was not found"))?;
    let payload = session
        .marker_payloads
        .get(&marker_id)
        .cloned()
        .ok_or_else(|| format!("marker {marker_id} payload was not found"))?;

    build_marker_copy_text(&session.path, &marker, &payload)
}

#[tauri::command]
fn read_text_from_clipboard() -> Result<String, String> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|err| format!("failed to open clipboard: {err}"))?;
    clipboard
        .get_text()
        .map_err(|err| format!("failed to read clipboard text: {err}"))
}

#[tauri::command]
fn copy_text_to_clipboard(text: String) -> Result<(), String> {
    write_text_to_system_clipboard(&text)
}

#[tauri::command]
async fn refresh_log_file(
    session_id: u64,
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<LogRefreshMetadata, String> {
    let http_control = state
        .http_controls
        .lock()
        .map_err(|_| "http control state is unavailable".to_string())?
        .get(&session_id)
        .cloned();
    if let Some(control) = http_control {
        http_log::sync_http_log_delta(&state.http_client, &app, session_id, &control).await?;
    }

    let config = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?
        .clone();
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let metadata = tauri::async_runtime::spawn_blocking(move || {
        let mut session = session
            .lock()
            .map_err(|_| format!("log session {session_id} is unavailable"))?;
        session.refresh(session_id, &config).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| format!("failed to join file refresh task: {err}"))??;
    if let Ok(mut sources) = state.session_sources.lock() {
        if let Some(source) = sources.get_mut(&session_id) {
            source.indexed_file_size = metadata.file_size;
            source.indexed_modified_ns = file_modified_time_ns(&source.path);
        }
    }
    Ok(metadata)
}

#[tauri::command]
async fn rescan_log_markers(
    session_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let config = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?
        .clone();
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };
    tauri::async_runtime::spawn_blocking(move || {
        session
            .lock()
            .map_err(|_| format!("log session {session_id} is unavailable"))?
            .rebuild_markers(&config)
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| format!("failed to join marker scan task: {err}"))?
}

#[tauri::command]
async fn get_log_source_changes(
    session_ids: Vec<u64>,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<LogSourceChange>, String> {
    let snapshot: Vec<(u64, SessionSource, Option<Arc<http_log::HttpLogControl>>)> = {
        let sources = state
            .session_sources
            .lock()
            .map_err(|_| "log source state is unavailable".to_string())?;
        let http_controls = state
            .http_controls
            .lock()
            .map_err(|_| "http control state is unavailable".to_string())?;
        session_ids
            .into_iter()
            .filter_map(|session_id| {
                sources
                    .get(&session_id)
                    .cloned()
                    .map(|source| (session_id, source, http_controls.get(&session_id).cloned()))
            })
            .collect()
    };

    let meta_client = state.http_meta_client.clone();
    let mut changes = Vec::with_capacity(snapshot.len());
    for (session_id, source, http_control) in snapshot {
        let local_file_size = fs::metadata(&source.path)
            .map(|metadata| metadata.len())
            .unwrap_or(source.indexed_file_size);
        let modified_ns = file_modified_time_ns(&source.path);
        let mut has_updates = local_file_size != source.indexed_file_size
            || modified_ns != source.indexed_modified_ns;
        let mut reported_size = local_file_size;

        if let Some(control) = http_control {
            if control.is_downloading.load(Ordering::Acquire) {
                has_updates = true;
            } else if !has_updates {
                if let Some(remote_size) = http_log::fetch_remote_file_size(&meta_client, &control).await {
                    reported_size = remote_size;
                    if remote_size != source.indexed_file_size {
                        has_updates = true;
                    }
                }
            }
        }

        changes.push(LogSourceChange {
            session_id,
            has_updates,
            file_size: reported_size,
            modified_ns,
        });
    }
    Ok(changes)
}

#[tauri::command]
async fn save_log_session_as(
    session_id: u64,
    destination_path: String,
    state: tauri::State<'_, AppState>,
) -> Result<u64, String> {
    let trimmed_dest = destination_path.trim();
    if trimmed_dest.is_empty() {
        return Err("destination path is empty".to_string());
    }

    let source_path = {
        let sources = state
            .session_sources
            .lock()
            .map_err(|_| "log source state is unavailable".to_string())?;
        sources
            .get(&session_id)
            .map(|source| source.path.clone())
            .ok_or_else(|| "log session not found".to_string())?
    };

    let dest_path = PathBuf::from(trimmed_dest);
    tauri::async_runtime::spawn_blocking(move || {
        // Avoid truncating the source file when the user saves over the exact same path.
        let is_same_file = source_path == dest_path
            || match (fs::canonicalize(&source_path), fs::canonicalize(&dest_path)) {
                (Ok(src), Ok(dst)) => src == dst,
                _ => false,
            };
        if is_same_file {
            return fs::metadata(&source_path)
                .map(|meta| meta.len())
                .map_err(|err| format!("failed to read source file metadata: {err}"));
        }

        fs::copy(&source_path, &dest_path)
            .map_err(|err| format!("failed to save log file: {err}"))
    })
    .await
    .map_err(|err| format!("save task failed: {err}"))?
}

#[tauri::command]
fn close_log_session(
    session_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let mut sources = state
        .session_sources
        .lock()
        .map_err(|_| "log source state is unavailable".to_string())?;
    let source = sources.remove(&session_id);
    let session = state
        .sessions
        .lock()
        .map_err(|_| "log session state is unavailable".to_string())?
        .remove(&session_id);
    drop(sources);
    let socket = state
        .socket_controls
        .lock()
        .map_err(|_| "socket control state is unavailable".to_string())?
        .remove(&session_id);
    if let Some(socket) = socket {
        socket.cleanup_on_exit.store(true, Ordering::Relaxed);
        let _ = socket.shutdown_stream.shutdown(std::net::Shutdown::Both);
        let path = source.as_ref().map(|s| s.path.clone()).unwrap_or(socket.path);
        let total_bytes = Arc::clone(&state.socket_log_bytes);
        let log_bytes = Arc::clone(&socket.log_bytes);
        std::thread::spawn(move || cleanup_socket_log_file(&path, &log_bytes, &total_bytes));
    }
    let http = state
        .http_controls
        .lock()
        .map_err(|_| "http control state is unavailable".to_string())?
        .remove(&session_id);
    if let Some(http) = http {
        http.cancelled.store(true, Ordering::Release);
        http.cleanup_on_exit.store(true, Ordering::Release);
        let path = source.map(|s| s.path).unwrap_or_else(|| http.path.clone());
        std::thread::spawn(move || http_log::cleanup_http_log_file(&path));
    }
    drop(session);
    Ok(())
}

#[tauri::command]
fn update_marker_config(
    config: MarkerConfig,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let mut stored = state
        .marker_config
        .lock()
        .map_err(|_| "marker config lock poisoned".to_string())?;
    *stored = config;
    Ok(())
}

#[tauri::command]
async fn search_log_text(
    session_id: u64,
    query: String,
    start_line: Option<usize>,
    start_column: Option<usize>,
    direction: String,
    case_sensitive: bool,
    use_regex: Option<bool>,
    whole_word: Option<bool>,
    wrap_around: Option<bool>,
    find_all: Option<bool>,
    state: tauri::State<'_, AppState>,
) -> Result<LogSearchResult, String> {
    let session = {
        let sessions = state
            .sessions
            .lock()
            .map_err(|_| "log session state is unavailable".to_string())?;
        Arc::clone(
            sessions
                .get(&session_id)
                .ok_or_else(|| format!("log session {session_id} was not found"))?,
        )
    };

    let use_regex = use_regex.unwrap_or(false);
    let whole_word = whole_word.unwrap_or(false);
    let find_all = find_all.unwrap_or(true);

    let snapshot = {
        let session = session
            .lock()
            .map_err(|_| format!("log session {session_id} is unavailable"))?;
        session.search_snapshot()
    };

    tauri::async_runtime::spawn_blocking(move || {
        search_text_snapshot(
            session_id,
            snapshot,
            query,
            start_line.unwrap_or(1),
            start_column.unwrap_or(0),
            direction,
            case_sensitive,
            use_regex,
            whole_word,
            wrap_around.unwrap_or(true),
            find_all,
        )
        .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| format!("failed to join log search task: {err}"))?
}

impl LogSession {
    fn open(path: PathBuf, config: &MarkerConfig) -> std::io::Result<Self> {
        let started_at = Instant::now();
        let file = File::open(&path)?;
        let file_metadata = file.metadata()?;
        let file_size = file_metadata.len();
        let modified_time_ns = file_metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let (line_offsets, ended_with_newline) = build_line_index(file, file_size)?;
        let (markers, marker_payloads, shader_variant_missing_entries) =
            scan_log_markers(&path, file_size, config)?;
        let index_duration_ms = started_at.elapsed().as_millis();

        Ok(Self {
            path,
            file_size,
            modified_time_ns,
            line_offsets,
            markers,
            marker_payloads,
            shader_variant_missing_entries,
            index_duration_ms,
            ended_with_newline,
        })
    }

    fn refresh(&mut self, session_id: u64, config: &MarkerConfig) -> std::io::Result<LogRefreshMetadata> {
        let metadata = fs::metadata(&self.path)?;
        let new_file_size = metadata.len();
        let modified_time_ns = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let old_file_size = self.file_size;
        let old_line_count = self.line_offsets.len();

        if new_file_size < old_file_size || (new_file_size == old_file_size && modified_time_ns != self.modified_time_ns) {
            let file = File::open(&self.path)?;
            let (line_offsets, ended_with_newline) = build_line_index(file, new_file_size)?;
            self.file_size = new_file_size;
            self.modified_time_ns = modified_time_ns;
            self.line_offsets = line_offsets;
            self.ended_with_newline = ended_with_newline;
            self.rebuild_markers(config)?;

            return Ok(self.refresh_metadata(
                session_id,
                0,
                self.line_offsets.len().saturating_sub(old_line_count),
                true,
            ));
        }

        if new_file_size == old_file_size {
            return Ok(self.refresh_metadata(session_id, 0, 0, false));
        }

        let appended_bytes = new_file_size - old_file_size;
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(old_file_size))?;
        let mut buffer = vec![0; appended_bytes as usize];
        file.read_exact(&mut buffer)?;

        if self.line_offsets.is_empty() && !buffer.is_empty() {
            self.line_offsets.push(0);
        } else if self.ended_with_newline && !buffer.is_empty() {
            self.line_offsets.push(old_file_size);
        }

        for (index, byte) in buffer.iter().enumerate() {
            if *byte == b'\n' {
                let next_offset = old_file_size + index as u64 + 1;
                if next_offset < new_file_size {
                    self.line_offsets.push(next_offset);
                }
            }
        }

        self.file_size = new_file_size;
        self.modified_time_ns = modified_time_ns;
        self.ended_with_newline = buffer.last().is_some_and(|byte| *byte == b'\n');
        self.rebuild_markers(config)?;

        Ok(self.refresh_metadata(
            session_id,
            appended_bytes,
            self.line_offsets.len().saturating_sub(old_line_count),
            false,
        ))
    }

    fn refresh_metadata(
        &self,
        session_id: u64,
        appended_bytes: u64,
        appended_lines: usize,
        was_truncated: bool,
    ) -> LogRefreshMetadata {
        LogRefreshMetadata {
            session_id,
            path: self.path.to_string_lossy().into_owned(),
            file_size: self.file_size,
            line_count: self.line_offsets.len(),
            marker_count: self.markers.len(),
            appended_bytes,
            appended_lines,
            was_truncated,
        }
    }

    fn rebuild_markers(&mut self, config: &MarkerConfig) -> std::io::Result<()> {
        let (markers, marker_payloads, shader_variant_missing_entries) =
            scan_log_markers(&self.path, self.file_size, config)?;
        self.markers = markers;
        self.marker_payloads = marker_payloads;
        self.shader_variant_missing_entries = shader_variant_missing_entries;
        Ok(())
    }

    fn search_snapshot(&self) -> SearchSnapshot {
        SearchSnapshot {
            path: self.path.clone(),
            line_offsets: self.line_offsets.clone(),
        }
    }

    fn read_lines(
        &self,
        session_id: u64,
        start_line: usize,
        line_count: usize,
    ) -> std::io::Result<LogLineRange> {
        let total_lines = self.line_offsets.len();
        if total_lines == 0 || line_count == 0 {
            return Ok(LogLineRange {
                session_id,
                start_line: 1,
                line_count: 0,
                total_lines,
                lines: Vec::new(),
            });
        }

        let normalized_start = start_line.clamp(1, total_lines);
        let end_line = normalized_start
            .saturating_add(line_count)
            .saturating_sub(1)
            .min(total_lines);
        let start_offset = self.line_offsets[normalized_start - 1];
        let end_offset = if end_line < total_lines {
            self.line_offsets[end_line]
        } else {
            self.file_size
        };
        let byte_count = end_offset.saturating_sub(start_offset);

        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(start_offset))?;
        let mut buffer = vec![0; byte_count as usize];
        file.read_exact(&mut buffer)?;

        let lines = split_lines(&buffer)
            .into_iter()
            .enumerate()
            .map(|(index, text)| LogLine {
                line_number: normalized_start + index,
                text,
            })
            .collect::<Vec<_>>();

        Ok(LogLineRange {
            session_id,
            start_line: normalized_start,
            line_count: lines.len(),
            total_lines,
            lines,
        })
    }
}

fn search_text_snapshot(
    session_id: u64,
    snapshot: SearchSnapshot,
    query: String,
    start_line: usize,
    start_column: usize,
    direction: String,
    case_sensitive: bool,
    use_regex: bool,
    whole_word: bool,
    wrap_around: bool,
    find_all: bool,
) -> std::io::Result<LogSearchResult> {
    let started_at = Instant::now();
    let total_lines = snapshot.line_offsets.len();
    let safe_start_line = start_line.clamp(1, total_lines.max(1));

    if query.is_empty() || total_lines == 0 {
        return Ok(LogSearchResult {
            session_id,
            query,
            direction,
            case_sensitive,
            use_regex,
            whole_word,
            start_line: safe_start_line,
            scanned_lines: 0,
            total_lines,
            total_matches: 0,
            active_match_index: 0,
            duration_ms: started_at.elapsed().as_millis(),
            truncated: false,
            wrapped: false,
            matches: Vec::new(),
        });
    }

    let pattern = build_search_pattern(&query, case_sensitive, use_regex, whole_word)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
    let forward = direction != "previous";
    let mut file = File::open(&snapshot.path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, &mut file);
    let mut raw_line = Vec::new();
    let mut scanned_lines = 0_usize;
    let mut total_matches = 0_usize;
    let mut all_matches: Vec<SearchCandidate> = Vec::new();
    let mut first_match: Option<SearchCandidate> = None;
    let mut first_after_cursor: Option<SearchCandidate> = None;
    let mut last_before_cursor: Option<SearchCandidate> = None;
    let mut last_match: Option<SearchCandidate> = None;

    for line_number in 1..=total_lines {
        raw_line.clear();
        reader.read_until(b'\n', &mut raw_line)?;
        scanned_lines += 1;

        let text = decode_log_line(&raw_line);
        for mat in pattern.find_iter(&text) {
            total_matches += 1;
            let candidate = SearchCandidate {
                line_number,
                start_column: mat.start(),
                end_column: mat.end(),
                line_preview: preview_line(&text),
                match_index: total_matches,
            };

            if first_match.is_none() {
                first_match = Some(candidate.clone());
            }
            if is_after_cursor(line_number, mat.start(), safe_start_line, start_column)
                && first_after_cursor.is_none()
            {
                first_after_cursor = Some(candidate.clone());
            }
            if is_before_cursor(line_number, mat.start(), safe_start_line, start_column) {
                last_before_cursor = Some(candidate.clone());
            }
            if find_all {
                all_matches.push(candidate.clone());
            }
            last_match = Some(candidate);

            if !find_all && forward && first_after_cursor.is_some() {
                break;
            }
        }

        if !find_all && forward && first_after_cursor.is_some() {
            break;
        }
        if !find_all && !forward && !wrap_around && line_number > safe_start_line {
            break;
        }
    }

    let (matched, wrapped) = if forward {
        match first_after_cursor {
            Some(candidate) => (Some(candidate), false),
            None if wrap_around => {
                let wrapped = first_match.is_some();
                (first_match, wrapped)
            }
            None => (None, false),
        }
    } else {
        match last_before_cursor {
            Some(candidate) => (Some(candidate), false),
            None if wrap_around => {
                let wrapped = last_match.is_some();
                (last_match, wrapped)
            }
            None => (None, false),
        }
    };

    Ok(search_result(
        session_id,
        query,
        direction,
        case_sensitive,
        use_regex,
        whole_word,
        safe_start_line,
        scanned_lines,
        total_lines,
        total_matches,
        started_at,
        wrapped,
        matched,
        if find_all { all_matches } else { Vec::new() },
    ))
}

fn build_search_pattern(
    query: &str,
    case_sensitive: bool,
    use_regex: bool,
    whole_word: bool,
) -> Result<Regex, String> {
    let body = if use_regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    let pattern = if whole_word {
        format!(r"\b(?:{})\b", body)
    } else {
        body
    };
    let pattern = if case_sensitive {
        pattern
    } else {
        format!("(?i:{})", pattern)
    };
    let regex = Regex::new(&pattern).map_err(|err| format!("invalid search pattern: {err}"))?;
    if regex.is_match("") {
        return Err("search pattern must not match empty text".to_string());
    }
    Ok(regex)
}

fn is_after_cursor(
    line_number: usize,
    match_column: usize,
    start_line: usize,
    start_column: usize,
) -> bool {
    line_number > start_line || (line_number == start_line && match_column >= start_column)
}

fn is_before_cursor(
    line_number: usize,
    match_column: usize,
    start_line: usize,
    start_column: usize,
) -> bool {
    line_number < start_line || (line_number == start_line && match_column < start_column)
}

fn search_result(
    session_id: u64,
    query: String,
    direction: String,
    case_sensitive: bool,
    use_regex: bool,
    whole_word: bool,
    start_line: usize,
    scanned_lines: usize,
    total_lines: usize,
    total_matches: usize,
    started_at: Instant,
    wrapped: bool,
    matched: Option<SearchCandidate>,
    all_matches: Vec<SearchCandidate>,
) -> LogSearchResult {
    let active_match_index = matched
        .as_ref()
        .map_or(0, |candidate| candidate.match_index);
    let matches = if all_matches.is_empty() {
        matched.into_iter().collect::<Vec<_>>()
    } else {
        all_matches
    };
    LogSearchResult {
        session_id,
        query,
        direction,
        case_sensitive,
        use_regex,
        whole_word,
        start_line,
        scanned_lines,
        total_lines,
        total_matches,
        active_match_index,
        duration_ms: started_at.elapsed().as_millis(),
        truncated: false,
        wrapped,
        matches: matches
            .into_iter()
            .map(|candidate| LogSearchMatch {
                line_number: candidate.line_number,
                start_column: candidate.start_column,
                end_column: candidate.end_column,
                line_preview: candidate.line_preview,
            })
            .collect(),
    }
}

fn preview_line(line: &str) -> String {
    const PREVIEW_CHARS: usize = 240;
    let mut preview = line.chars().take(PREVIEW_CHARS).collect::<String>();
    if line.chars().count() > PREVIEW_CHARS {
        preview.push_str("...");
    }
    preview
}

fn scan_log_markers(
    path: &PathBuf,
    file_size: u64,
    config: &MarkerConfig,
) -> std::io::Result<(Vec<LogMarker>, HashMap<String, MarkerPayload>, Vec<String>)> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut raw_line = Vec::new();
    let mut line_number = 0_usize;
    let mut byte_offset = 0_u64;
    let mut next_marker_index = 1_usize;
    let mut open_marker: Option<OpenMarker> = None;
    let mut open_stack: Option<OpenTextBlock> = None;
    let mut open_change_state: Option<OpenTextBlock> = None;
    let mut markers = Vec::new();
    let mut payloads = HashMap::new();
    let mut shader_variant_missing_entries = Vec::new();
    let mut seen_shader_variant_missing_entries = HashSet::new();

    loop {
        raw_line.clear();
        let read_count = reader.read_until(b'\n', &mut raw_line)?;
        if read_count == 0 {
            break;
        }

        line_number += 1;
        let line_start_byte = byte_offset;
        let line_end_byte = line_start_byte + read_count as u64;
        byte_offset = line_end_byte;
        let line_text = decode_log_line(&raw_line);
        let timestamp_content = split_timestamped_line(&line_text);
        let shader_variant_content = timestamp_content
            .map(|(_, content)| content)
            .unwrap_or(line_text.as_str());
        if is_shader_variant_missing_log(shader_variant_content)
            && seen_shader_variant_missing_entries.insert(shader_variant_content.to_string())
        {
            shader_variant_missing_entries.push(line_text.clone());
        }

        if let Some(current) = open_stack.take() {
            if timestamp_content.is_some()
                || parse_message_header(&line_text).is_some()
                || !is_stack_trace_continuation(&line_text, &config.stack_trace_patterns)
            {
                close_text_marker(
                    current,
                    line_number.saturating_sub(1),
                    line_start_byte,
                    &mut markers,
                    &mut payloads,
                );
            } else {
                let mut current = current;
                current.lines.push(line_text);
                open_stack = Some(current);
                continue;
            }
        }

        if let Some(current) = open_change_state.take() {
            let done = line_text.trim() == "}";
            let mut current = current;
            current.lines.push(line_text);
            if done {
                close_text_marker(
                    current,
                    line_number,
                    line_end_byte,
                    &mut markers,
                    &mut payloads,
                );
            } else {
                open_change_state = Some(current);
            }
            continue;
        }

        if config.rule_enabled.message_blocks {
            if let Some(header) = parse_message_header(&line_text) {
                if let Some(current) = open_marker.take() {
                    close_message_marker(
                        current,
                        line_number.saturating_sub(1),
                        line_start_byte,
                        &mut markers,
                        &mut payloads,
                    );
                }

                let marker_id = format!("message-{next_marker_index}");
                next_marker_index += 1;
                open_marker = Some(OpenMarker {
                    header,
                    id: marker_id,
                    start_line: line_number,
                    start_byte: line_start_byte,
                    body_lines: Vec::new(),
                });
                continue;
            }
        }

        if config.rule_enabled.message_blocks && is_message_separator(&line_text) {
            if let Some(current) = open_marker.take() {
                close_message_marker(
                    current,
                    line_number,
                    line_end_byte,
                    &mut markers,
                    &mut payloads,
                );
                continue;
            }
        }

        if let Some(current) = open_marker.as_mut() {
            current.body_lines.push(line_text);
            continue;
        }

        if config.rule_enabled.error_stack && line_text.trim() == "stack traceback:" {
            let marker_id = format!("stack-{next_marker_index}");
            next_marker_index += 1;
            open_stack = Some(OpenTextBlock {
                id: marker_id,
                kind: "error_stack".to_string(),
                title: "stack traceback".to_string(),
                color: config.kind_colors.error_stack.clone(),
                line_time: String::new(),
                start_line: line_number,
                start_byte: line_start_byte,
                lines: vec![line_text],
            });
            continue;
        }

        if let Some((line_time, content)) = timestamp_content {
            if config.rule_enabled.json_event {
                if let Some(value) = parse_timestamped_json(content) {
                    let marker_id = format!("json-{next_marker_index}");
                    next_marker_index += 1;
                    let title = value
                        .get("event_name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("JSON event")
                        .to_string();
                    push_json_marker(
                        marker_id,
                        "json_event",
                        title,
                        &config.kind_colors.json_event,
                        line_number,
                        line_start_byte,
                        line_end_byte,
                        line_time,
                        content.to_string(),
                        value,
                        &mut markers,
                        &mut payloads,
                    );
                    continue;
                }
            }

            if config.rule_enabled.state_change && content.starts_with("ChangeState") {
                let marker_id = format!("state-{next_marker_index}");
                next_marker_index += 1;
                if content.contains('{') && !content.trim_end().ends_with('}') {
                    open_change_state = Some(OpenTextBlock {
                        id: marker_id,
                        kind: "state_change".to_string(),
                        title: content.trim_end_matches('{').trim().to_string(),
                        color: config.kind_colors.state_change.clone(),
                        line_time: line_time.to_string(),
                        start_line: line_number,
                        start_byte: line_start_byte,
                        lines: vec![content.to_string()],
                    });
                } else {
                    push_raw_marker(
                        marker_id,
                        "state_change",
                        content.to_string(),
                        &config.kind_colors.state_change,
                        None,
                        line_number,
                        line_number,
                        line_start_byte,
                        line_end_byte,
                        line_time,
                        content.to_string(),
                        &mut markers,
                        &mut payloads,
                    );
                }
                continue;
            }

            if config.rule_enabled.keyword {
                if let Some((kind, keyword_class, title, color)) =
                    keyword_marker(content, &config.kind_colors, &config.keyword_rules)
                {
                    let marker_id = format!("keyword-{next_marker_index}");
                    next_marker_index += 1;
                    push_raw_marker(
                        marker_id,
                        kind,
                        title,
                        &color,
                        Some(keyword_class),
                        line_number,
                        line_number,
                        line_start_byte,
                        line_end_byte,
                        line_time,
                        content.to_string(),
                        &mut markers,
                        &mut payloads,
                    );
                }
            }
        }
    }

    if let Some(current) = open_marker.take() {
        close_message_marker(current, line_number, file_size, &mut markers, &mut payloads);
    }
    if let Some(current) = open_stack.take() {
        close_text_marker(current, line_number, file_size, &mut markers, &mut payloads);
    }
    if let Some(current) = open_change_state.take() {
        close_text_marker(current, line_number, file_size, &mut markers, &mut payloads);
    }

    apply_message_lanes(&mut markers);

    Ok((markers, payloads, shader_variant_missing_entries))
}

fn is_shader_variant_missing_log(line: &str) -> bool {
    line.contains("Shader")
        && line.contains("subshader")
        && line.contains("pass")
        && line.contains("stage ")
        && line.contains(": variant ")
        && line.contains("not found.")
}

fn close_message_marker(
    marker: OpenMarker,
    end_line: usize,
    end_byte: u64,
    markers: &mut Vec<LogMarker>,
    payloads: &mut HashMap<String, MarkerPayload>,
) {
    let raw_text = trim_body_lines(&marker.body_lines);
    let (parse_status, parsed_json, parse_error) = try_parse_json_lenient(&raw_text);
    let color = color_for_message_id(marker.header.message_id);

    payloads.insert(
        marker.id.clone(),
        MarkerPayload {
            marker_id: marker.id.clone(),
            raw_text,
            parse_status: parse_status.clone(),
            parsed_json,
            parse_error,
            was_truncated: false,
            original_bytes: 0,
        },
    );

    markers.push(LogMarker {
        id: marker.id,
        kind: "message".to_string(),
        title: format!(
            "[{}] {}",
            marker.header.message_id, marker.header.message_name
        ),
        color: color.to_string(),
        keyword_class: String::new(),
        start_line: marker.start_line,
        end_line,
        start_byte: marker.start_byte,
        end_byte,
        line_time: marker.header.line_time,
        direction: marker.header.direction,
        message_id: marker.header.message_id,
        message_name: marker.header.message_name,
        lane_ratio: 0.0,
        parse_status,
    });
}

fn close_text_marker(
    marker: OpenTextBlock,
    end_line: usize,
    end_byte: u64,
    markers: &mut Vec<LogMarker>,
    payloads: &mut HashMap<String, MarkerPayload>,
) {
    let raw_text = trim_body_lines(&marker.lines);
    let (parse_status, parsed_json, parse_error) = try_parse_json_lenient(&raw_text);

    payloads.insert(
        marker.id.clone(),
        MarkerPayload {
            marker_id: marker.id.clone(),
            raw_text,
            parse_status: parse_status.clone(),
            parsed_json,
            parse_error,
            was_truncated: false,
            original_bytes: 0,
        },
    );

    markers.push(LogMarker {
        id: marker.id,
        kind: marker.kind,
        title: marker.title,
        color: marker.color,
        keyword_class: String::new(),
        start_line: marker.start_line,
        end_line,
        start_byte: marker.start_byte,
        end_byte,
        line_time: marker.line_time,
        direction: String::new(),
        message_id: 0,
        message_name: String::new(),
        lane_ratio: 0.5,
        parse_status,
    });
}

fn push_json_marker(
    marker_id: String,
    kind: &str,
    title: String,
    color: &str,
    line_number: usize,
    start_byte: u64,
    end_byte: u64,
    line_time: &str,
    raw_text: String,
    parsed_json: serde_json::Value,
    markers: &mut Vec<LogMarker>,
    payloads: &mut HashMap<String, MarkerPayload>,
) {
    payloads.insert(
        marker_id.clone(),
        MarkerPayload {
            marker_id: marker_id.clone(),
            raw_text,
            parse_status: "ok".to_string(),
            parsed_json: Some(parsed_json),
            parse_error: None,
            was_truncated: false,
            original_bytes: 0,
        },
    );

    markers.push(LogMarker {
        id: marker_id,
        kind: kind.to_string(),
        title,
        color: color.to_string(),
        keyword_class: String::new(),
        start_line: line_number,
        end_line: line_number,
        start_byte,
        end_byte,
        line_time: line_time.to_string(),
        direction: String::new(),
        message_id: 0,
        message_name: String::new(),
        lane_ratio: 0.5,
        parse_status: "ok".to_string(),
    });
}

fn push_raw_marker(
    marker_id: String,
    kind: &str,
    title: String,
    color: &str,
    keyword_class: Option<&str>,
    start_line: usize,
    end_line: usize,
    start_byte: u64,
    end_byte: u64,
    line_time: &str,
    raw_text: String,
    markers: &mut Vec<LogMarker>,
    payloads: &mut HashMap<String, MarkerPayload>,
) {
    payloads.insert(
        marker_id.clone(),
        MarkerPayload {
            marker_id: marker_id.clone(),
            raw_text,
            parse_status: "raw".to_string(),
            parsed_json: None,
            parse_error: None,
            was_truncated: false,
            original_bytes: 0,
        },
    );

    markers.push(LogMarker {
        id: marker_id,
        kind: kind.to_string(),
        title,
        color: color.to_string(),
        keyword_class: keyword_class.unwrap_or_default().to_string(),
        start_line,
        end_line,
        start_byte,
        end_byte,
        line_time: line_time.to_string(),
        direction: String::new(),
        message_id: 0,
        message_name: String::new(),
        lane_ratio: 0.5,
        parse_status: "raw".to_string(),
    });
}

fn parse_message_header(line: &str) -> Option<MessageHeader> {
    let (line_time, content) = line.split_once('\t')?;
    if !is_hhmmss(line_time) {
        return None;
    }

    let content = content.trim();
    let content = content.trim_matches('=').trim();
    let (direction, rest) = if let Some(rest) = content.strip_prefix("Receive Message ([") {
        ("Receive", rest)
    } else if let Some(rest) = content.strip_prefix("Send Message ([") {
        ("Send", rest)
    } else {
        return None;
    };
    let (message_id, rest) = rest.split_once(']')?;
    let message_id = message_id.parse::<u64>().ok()?;
    let rest = rest.trim_start();
    let (message_name, _) = rest.split_once(')')?;
    let message_name = message_name.trim();
    if message_name.is_empty() {
        return None;
    }

    Some(MessageHeader {
        line_time: line_time.to_string(),
        direction: direction.to_string(),
        message_id,
        message_name: message_name.to_string(),
    })
}

fn split_timestamped_line(line: &str) -> Option<(&str, &str)> {
    let (line_time, content) = line.split_once('\t')?;
    if is_hhmmss(line_time) {
        Some((line_time, content))
    } else {
        None
    }
}

fn parse_timestamped_json(content: &str) -> Option<serde_json::Value> {
    let trimmed = content.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    serde_json::from_str(trimmed)
        .ok()
        .or_else(|| try_lenient_json_parse(trimmed))
}

/// Try strict JSON parse first, then fall back to lenient approaches that
/// mirror the Python LogReceiver.py logic:
/// 1. Strip illegal control characters (U+0000..U+001F except \t, \n, \r)
/// 2. Remove outer quotes from nested JSON fields ("key": "{...}" → "key": {...})
/// 3. Fallback: wrap in [...] and parse as array
fn try_parse_json_lenient(raw: &str) -> (String, Option<serde_json::Value>, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("raw".to_string(), None, None);
    }

    // Step 1: strict parse
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return ("ok".to_string(), Some(value), None);
    }

    // Step 2: lenient pipeline (control chars → outer-quote removal → array wrap)
    if let Some(value) = try_lenient_json_parse(trimmed) {
        return ("ok".to_string(), Some(value), None);
    }

    let err = serde_json::from_str::<serde_json::Value>(trimmed)
        .err()
        .map(|e| e.to_string());
    ("raw".to_string(), None, err)
}

/// Multi-stage lenient JSON parse following LogReceiver.py strategy:
/// 1. Strip illegal control characters and retry
/// 2. Remove outer quotes for nested JSON fields and retry
/// 3. Wrap in [...] and retry (handles malformed concatenated JSON)
fn try_lenient_json_parse(raw: &str) -> Option<serde_json::Value> {
    // Stage 1: strip control characters
    let cleaned = strip_json_control_chars(raw);
    let s1 = cleaned.as_deref().unwrap_or(raw);
    if cleaned.is_some() {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(s1) {
            return Some(value);
        }
    }

    // Stage 2: remove outer quotes from nested JSON fields
    // e.g. "fieldName": "{\"a\":1}" → "fieldName": {"a":1}
    let unquoted = remove_outer_quotes_for_json_fields(s1);
    if let Some(ref uq) = unquoted {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(uq) {
            return Some(value);
        }
    }

    // Stage 3: wrap in [] and try parsing as array
    let s2 = unquoted.as_deref().unwrap_or(s1);
    let wrapped = format!("[{}]", s2);
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&wrapped) {
        return Some(value);
    }

    None
}

fn is_stack_trace_continuation(line: &str, patterns: &[String]) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }

    patterns.iter().any(|pattern| {
        if pattern.ends_with(' ') || pattern.ends_with(':') || pattern.starts_with(')') {
            trimmed.contains(pattern.as_str())
        } else {
            trimmed.starts_with(pattern.as_str())
        }
    })
}

fn limit_marker_payload_for_ui(mut payload: MarkerPayload) -> MarkerPayload {
    payload.original_bytes = payload.raw_text.len();
    if payload.raw_text.len() <= MAX_MARKER_PAYLOAD_BYTES {
        return payload;
    }

    let truncated = truncate_utf8_to_bytes(&payload.raw_text, MAX_MARKER_PAYLOAD_BYTES);
    payload.raw_text = format!(
        "{truncated}\n\n...[truncated, showing first {} bytes of {} bytes]",
        MAX_MARKER_PAYLOAD_BYTES, payload.original_bytes
    );
    payload.parsed_json = None;
    payload.was_truncated = true;
    payload.parse_status = "truncated".to_string();
    payload.parse_error = Some(format!(
        "Marker payload exceeds {} bytes; UI preview is truncated to {} bytes.",
        MAX_MARKER_PAYLOAD_BYTES, MAX_MARKER_PAYLOAD_BYTES
    ));
    payload
}

fn truncate_utf8_to_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }

    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Escape control characters (U+0000..U+001F) that appear **inside JSON
/// string values** as `\uXXXX`.  Structural whitespace outside strings
/// (newlines, tabs between keys) is left untouched so the JSON structure
/// stays valid.  Uses a lightweight state machine to track in-string state.
/// Returns None if nothing was changed.
fn strip_json_control_chars(raw: &str) -> Option<String> {
    use std::fmt::Write;
    let mut cleaned = String::with_capacity(raw.len());
    let mut changed = false;
    let mut in_string = false;
    let mut escape_next = false;

    for ch in raw.chars() {
        if escape_next {
            // Previous char was `\` inside a string — emit as-is
            cleaned.push(ch);
            escape_next = false;
            continue;
        }

        if in_string {
            if ch == '\\' {
                escape_next = true;
                cleaned.push(ch);
            } else if ch == '"' {
                in_string = false;
                cleaned.push(ch);
            } else if ch.is_control() {
                // Control char inside a string value — escape it
                let _ = write!(cleaned, "\\u{:04x}", ch as u32);
                changed = true;
            } else {
                cleaned.push(ch);
            }
        } else {
            // Outside a string — only toggle on unescaped `"`
            if ch == '"' {
                in_string = true;
            }
            cleaned.push(ch);
        }
    }

    if changed { Some(cleaned) } else { None }
}


/// Port of Python remove_outer_quotes_for_json_fields():
/// Match `"key": "{...}"` patterns and strip the outer quotes wrapping the
/// nested JSON object, turning it into `"key": {...}`.
/// Returns None if nothing was changed.
fn remove_outer_quotes_for_json_fields(raw: &str) -> Option<String> {
    use regex::Regex;
    use std::sync::OnceLock;

    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        // Match:  "someKey" : "{ ... }"
        // Group 1: the prefix  "someKey" :
        // Group 2: the inner JSON object text including braces
        Regex::new(r#"("[\w]+")\s*:\s*"(\{.*?\})""#).unwrap()
    });

    let result = re.replace_all(raw, |caps: &regex::Captures| {
        format!("{}: {}", &caps[1], &caps[2])
    });

    if result.as_ref() == raw {
        None
    } else {
        Some(result.into_owned())
    }
}

fn keyword_marker<'a>(
    content: &str,
    colors: &MarkerKindColors,
    rules: &MarkerKeywordRule,
) -> Option<(&'static str, &'static str, String, String)> {
    let lower = content.to_ascii_lowercase();
    if rules.error.iter().any(|kw| lower.contains(kw.as_str())) {
        return Some((
            "keyword",
            "error",
            content.to_string(),
            colors.keyword_error.clone(),
        ));
    }
    if rules.warning.iter().any(|kw| lower.contains(kw.as_str())) {
        return Some((
            "keyword",
            "warning",
            content.to_string(),
            colors.keyword_warning.clone(),
        ));
    }
    None
}

fn color_for_message_id(message_id: u64) -> String {
    let mut value = message_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value ^= value >> 33;
    value = value.wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    let hue = value % 360;
    format!("hsl({hue}, 72%, 58%)")
}

fn apply_message_lanes(markers: &mut [LogMarker]) {
    let max_message_id = markers
        .iter()
        .filter(|marker| marker.kind == "message")
        .map(|marker| marker.message_id)
        .max()
        .unwrap_or(0);
    if max_message_id == 0 {
        return;
    }

    for marker in markers.iter_mut().filter(|marker| marker.kind == "message") {
        marker.lane_ratio = (marker.message_id as f64 / max_message_id as f64).clamp(0.0, 1.0);
    }
}

fn is_hhmmss(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 8
        && bytes[2] == b':'
        && bytes[5] == b':'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 2 || index == 5 || byte.is_ascii_digit())
}

fn is_message_separator(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 12 && trimmed.bytes().all(|byte| byte == b'=')
}

fn decode_log_line(raw_line: &[u8]) -> String {
    let line = raw_line.strip_suffix(b"\n").unwrap_or(raw_line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    String::from_utf8_lossy(line).into_owned()
}

fn trim_body_lines(lines: &[String]) -> String {
    let mut start = 0;
    let mut end = lines.len();
    while start < end && lines[start].trim().is_empty() {
        start += 1;
    }
    while end > start && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    lines[start..end].join("\n")
}

fn build_line_index(file: File, file_size: u64) -> std::io::Result<(Vec<u64>, bool)> {
    if file_size == 0 {
        return Ok((Vec::new(), false));
    }

    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut line_offsets = vec![0];
    let mut absolute_offset = 0_u64;
    let mut buffer = [0_u8; 1024 * 1024];
    let mut ended_with_newline = false;

    loop {
        let read_count = reader.read(&mut buffer)?;
        if read_count == 0 {
            break;
        }

        ended_with_newline = buffer[read_count - 1] == b'\n';

        for (index, byte) in buffer[..read_count].iter().enumerate() {
            if *byte == b'\n' {
                let next_offset = absolute_offset + index as u64 + 1;
                if next_offset < file_size {
                    line_offsets.push(next_offset);
                }
            }
        }

        absolute_offset += read_count as u64;
    }

    Ok((line_offsets, ended_with_newline))
}

fn split_lines(buffer: &[u8]) -> Vec<String> {
    let mut chunks = buffer.split(|byte| *byte == b'\n').collect::<Vec<_>>();
    if matches!(chunks.last(), Some(last) if last.is_empty()) {
        chunks.pop();
    }

    chunks
        .into_iter()
        .map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            String::from_utf8_lossy(line).into_owned()
        })
        .collect()
}

fn read_socket_frames_to_file(
    mut stream: TcpStream,
    path: PathBuf,
    app: tauri::AppHandle,
    session_id: u64,
    log_bytes: Arc<AtomicU64>,
    total_log_bytes: Arc<AtomicU64>,
) -> std::io::Result<()> {
    const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

    let file = File::options().append(true).open(path)?;
    let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, file);
    let mut last_change_notification = Instant::now();
    let mut has_notified_change = false;

    loop {
        let mut length_bytes = [0_u8; 4];
        stream.read_exact(&mut length_bytes)?;
        let frame_len = u32::from_be_bytes(length_bytes) as usize;
        if frame_len == 0 || frame_len > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid socket frame length: {frame_len}"),
            ));
        }

        let mut payload = vec![0_u8; frame_len];
        stream.read_exact(&mut payload)?;
        let frame: SocketFrame = serde_json::from_slice(&payload).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid socket frame json: {err}"),
            )
        })?;

        if frame.version != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported socket protocol version: {}", frame.version),
            ));
        }

        let additional_bytes = socket_frame_output_bytes(&frame);
        if !reserve_socket_frame_space(&log_bytes, &total_log_bytes, additional_bytes) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                SOCKET_LOG_QUOTA_ERROR,
            ));
        }

        match frame.record_type.as_str() {
            "log.batch" => {
                if let Some(records) = frame.records {
                    for record in records {
                        write_socket_text_record(&mut writer, &record.text)?;
                    }
                }
            }
            "log.text" => {
                if let Some(payload) = frame.payload {
                    write_socket_text_record(&mut writer, &payload)?;
                }
            }
            other => {
                write_socket_text_record(
                    &mut writer,
                    &format!(
                        "00:00:00\tWARN unsupported socket record_type={other} in logscope-frame-v1"
                    ),
                )?;
            }
        }

        writer.flush()?;
        if additional_bytes > 0
            && (!has_notified_change
                || last_change_notification.elapsed() >= Duration::from_millis(100))
        {
            let _ = app.emit(
                "log-source-changed",
                serde_json::json!({ "sessionId": session_id }),
            );
            last_change_notification = Instant::now();
            has_notified_change = true;
        }
    }
}

fn socket_frame_output_bytes(frame: &SocketFrame) -> u64 {
    fn record_bytes(text: &str) -> u64 {
        text.len() as u64 + if text.ends_with(char::from(10)) { 0 } else { 1 }
    }

    match frame.record_type.as_str() {
        "log.batch" => frame
            .records
            .as_ref()
            .into_iter()
            .flatten()
            .map(|record| record_bytes(&record.text))
            .fold(0_u64, u64::saturating_add),
        "log.text" => frame.payload.as_deref().map(record_bytes).unwrap_or(0),
        other => record_bytes(&format!(
            "00:00:00\tWARN unsupported socket record_type={other} in logscope-frame-v1"
        )),
    }
}

fn reserve_socket_frame_space(
    log_bytes: &AtomicU64,
    total_log_bytes: &AtomicU64,
    amount: u64,
) -> bool {
    if amount == 0 {
        return true;
    }
    if log_bytes
        .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
            current
                .checked_add(amount)
                .filter(|next| *next <= MAX_SOCKET_LOG_BYTES)
        })
        .is_err()
    {
        return false;
    }
    if total_log_bytes
        .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
            current
                .checked_add(amount)
                .filter(|next| *next <= MAX_TOTAL_SOCKET_LOG_BYTES)
        })
        .is_err()
    {
        log_bytes.fetch_sub(amount, Ordering::AcqRel);
        return false;
    }
    true
}

fn safe_socket_filename_part(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '.' || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn file_modified_time_ns(path: &PathBuf) -> u128 {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

fn emit_log_socket_status(
    app: &tauri::AppHandle,
    session_id: u64,
    status_version: &AtomicU64,
    status: &'static str,
) {
    let version = status_version.fetch_add(1, Ordering::AcqRel) + 1;
    let _ = app.emit(
        "log-socket-status",
        serde_json::json!({ "sessionId": session_id, "status": status, "version": version }),
    );
}

#[tauri::command]
fn get_log_socket_status(
    session_id: u64,
    state: tauri::State<'_, AppState>,
) -> Result<LogSocketStatus, String> {
    let controls = state
        .socket_controls
        .lock()
        .map_err(|_| "socket control state is unavailable".to_string())?;
    let control = controls
        .get(&session_id)
        .ok_or_else(|| format!("socket session {session_id} was not found"))?;
    let (status, version) = loop {
        let version_before = control.status_version.load(Ordering::Acquire);
        let status = if control.quota_exceeded.load(Ordering::Acquire) {
            "quota"
        } else if control.connected.load(Ordering::Acquire) {
            if control.reader_active.load(Ordering::Acquire) {
                "connected"
            } else {
                "loading"
            }
        } else {
            "disconnected"
        };
        let version_after = control.status_version.load(Ordering::Acquire);
        if version_before == version_after {
            break (status, version_after);
        }
    };
    Ok(LogSocketStatus {
        status,
        version,
    })
}

fn cleanup_socket_log_file(path: &PathBuf, log_bytes: &AtomicU64, total_log_bytes: &AtomicU64) {
    for _ in 0..600 {
        match fs::remove_file(path) {
            Ok(()) => {
                total_log_bytes.fetch_sub(log_bytes.swap(0, Ordering::AcqRel), Ordering::AcqRel);
                return;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                total_log_bytes.fetch_sub(log_bytes.swap(0, Ordering::AcqRel), Ordering::AcqRel);
                return;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    eprintln!("log_scope could not remove socket log file: {}", path.display());
}

fn write_socket_text_record<W: Write>(writer: &mut W, text: &str) -> std::io::Result<()> {
    writer.write_all(text.as_bytes())?;
    if !text.ends_with('\n') {
        writer.write_all(b"\n")?;
    }
    Ok(())
}

fn read_marker_text_from_file(path: &PathBuf, start_byte: u64, end_byte: u64) -> std::io::Result<String> {
    let byte_len = end_byte.saturating_sub(start_byte) as usize;
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start_byte))?;
    let mut buffer = vec![0_u8; byte_len];
    file.read_exact(&mut buffer)?;
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn build_marker_copy_text(
    path: &PathBuf,
    marker: &LogMarker,
    payload: &MarkerPayload,
) -> Result<String, String> {
    if marker.kind == "message" {
        let payload_value = payload
            .parsed_json
            .clone()
            .unwrap_or_else(|| serde_json::Value::String(payload.raw_text.clone()));
        let value = serde_json::json!({
            "direction": marker.direction,
            "messageId": marker.message_id,
            "messageName": marker.message_name,
            "lineTime": marker.line_time,
            "startLine": marker.start_line,
            "endLine": marker.end_line,
            "parseStatus": payload.parse_status,
            "payload": payload_value,
        });
        return serde_json::to_string_pretty(&value)
            .map_err(|err| format!("failed to encode message json: {err}"));
    }

    if let Some(value) = &payload.parsed_json {
        return serde_json::to_string_pretty(value)
            .map_err(|err| format!("failed to encode marker json: {err}"));
    }

    read_marker_text_from_file(path, marker.start_byte, marker.end_byte)
        .map_err(|err| format!("failed to read marker text: {err}"))
}

fn write_text_to_system_clipboard(text: &str) -> Result<(), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|err| format!("failed to open clipboard: {err}"))?;
    clipboard
        .set_text(text)
        .map_err(|err| format!("failed to write clipboard text: {err}"))
}

impl Default for PersistedStore {
    fn default() -> Self {
        Self {
            schema_version: 1,
            recent_files: Vec::new(),
            recent_sockets: Vec::new(),
            http_server_url: String::new(),
            recent_http_servers: Vec::new(),
            favorites: Vec::new(),
            last_source: None,
            ui_state: PersistedUiState::default(),
        }
    }
}

impl Default for PersistedUiState {
    fn default() -> Self {
        Self {
            theme: "monokai".to_string(),
            follow_tail: true,
            show_source_panel: false,
            show_global_minimap: true,
            show_local_minimap: true,
            log_color_mode: "full".to_string(),
            search_query: String::new(),
            search_case_sensitive: false,
            search_regex: false,
            search_whole_word: false,
            search_wrap_around: true,
            search_find_all: true,
        }
    }
}

fn load_persisted_store(app: &tauri::AppHandle) -> std::io::Result<PersistedStore> {
    let path = persisted_store_path(app)?;
    if !path.exists() {
        return Ok(PersistedStore::default());
    }

    let bytes = fs::read(path)?;
    let store = serde_json::from_slice::<PersistedStore>(&bytes).unwrap_or_default();
    Ok(sanitize_store(store))
}

fn save_persisted_store(app: &tauri::AppHandle, store: &PersistedStore) -> std::io::Result<()> {
    let path = persisted_store_path(app)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&sanitize_store(store.clone())).map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("failed to encode persisted state: {err}"),
        )
    })?;
    fs::write(path, bytes)
}

fn persisted_store_path(app: &tauri::AppHandle) -> std::io::Result<PathBuf> {
    let dir = app.path().app_data_dir().map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::Other,
            format!("failed to resolve app data dir: {err}"),
        )
    })?;
    Ok(dir.join("state-v1.json"))
}

fn remember_recent_file(app: &tauri::AppHandle, path: String) -> Result<(), String> {
    let mut store = load_persisted_store(app).map_err(|err| err.to_string())?;
    let now = unix_timestamp_seconds();
    store.recent_files.retain(|source| source.path != path);
    store.recent_files.insert(
        0,
        PersistedFileSource {
            display_name: display_name_for_path(&path),
            path: path.clone(),
            last_opened_at: now,
        },
    );
    store.recent_files.truncate(12);
    store.last_source = Some(PersistedDataSource {
        kind: "file".to_string(),
        path: Some(path),
        host: None,
        port: None,
        hostname: None,
    });
    let result = save_persisted_store(app, &store).map_err(|err| err.to_string());
    deferred_update_app_menu(app);
    result
}

fn remember_recent_socket(
    app: &tauri::AppHandle,
    host: String,
    port: u16,
    hostname: Option<String>,
) -> Result<(), String> {
    let mut store = load_persisted_store(app).map_err(|err| err.to_string())?;
    let now = unix_timestamp_seconds();
    let existing_hostname = store
        .recent_sockets
        .iter()
        .find(|source| source.host == host && source.port == port)
        .and_then(|source| source.hostname.clone());
    let normalized_hostname = normalize_hostname(hostname.as_deref(), &host)
        .or(existing_hostname);
    store
        .recent_sockets
        .retain(|source| source.host != host || source.port != port);
    store.recent_sockets.insert(
        0,
        PersistedSocketSource {
            display_name: display_name_for_socket(
                normalized_hostname.as_deref(),
                &host,
                port,
            ),
            host: host.clone(),
            port,
            hostname: normalized_hostname.clone(),
            last_opened_at: now,
        },
    );
    store.recent_sockets.truncate(12);
    store.last_source = Some(PersistedDataSource {
        kind: "socket".to_string(),
        path: None,
        host: Some(host),
        port: Some(port),
        hostname: normalized_hostname,
    });
    let result = save_persisted_store(app, &store).map_err(|err| err.to_string());
    deferred_update_app_menu(app);
    result
}

fn sanitize_store(mut store: PersistedStore) -> PersistedStore {
    store.schema_version = 1;
    store
        .recent_files
        .retain(|source| !source.path.trim().is_empty());
    let mut seen_recent = HashSet::new();
    store.recent_files.retain_mut(|source| {
        let stripped = strip_verbatim_prefix(&source.path);
        if source.display_name == source.path {
            source.display_name = stripped.clone();
        }
        source.path = stripped;
        seen_recent.insert(source.path.clone())
    });
    store
        .recent_sockets
        .retain(|source| !source.host.trim().is_empty() && source.port > 0);
    for source in &mut store.recent_sockets {
        source.hostname = normalize_hostname(source.hostname.as_deref(), &source.host);
        source.display_name = display_name_for_socket(
            source.hostname.as_deref(),
            &source.host,
            source.port,
        );
    }
    if let Some(last_source) = &mut store.last_source {
        if last_source.kind == "file" {
            last_source.path = last_source.path.as_deref().map(strip_verbatim_prefix);
        }
        last_source.hostname = normalize_hostname(last_source.hostname.as_deref(), last_source.host.as_deref().unwrap_or_default());
        if last_source.kind == "socket" && last_source.hostname.is_none() {
            if let (Some(host), Some(port)) = (last_source.host.as_deref(), last_source.port) {
                last_source.hostname = store
                    .recent_sockets
                    .iter()
                    .find(|source| source.host == host && source.port == port)
                    .and_then(|source| source.hostname.clone());
            }
        }
    }
    store.recent_files.truncate(12);
    store.recent_sockets.truncate(12);
    store.http_server_url = store.http_server_url.trim().trim_end_matches('/').to_string();
    let mut seen_http_servers = HashSet::new();
    store.recent_http_servers.retain_mut(|url| {
        let normalized = url.trim().trim_end_matches('/').to_string();
        if normalized.is_empty() {
            return false;
        }
        *url = normalized.clone();
        seen_http_servers.insert(normalized)
    });
    store.recent_http_servers.truncate(10);
    store.favorites.retain(|fav| {
        if fav.kind == "file" {
            fav.path.as_deref().is_some_and(|p| !p.trim().is_empty())
        } else if fav.kind == "socket" {
            fav.host.as_deref().is_some_and(|h| !h.trim().is_empty()) && fav.port.is_some_and(|p| p > 0)
        } else {
            false
        }
    });
    for fav in &mut store.favorites {
        if fav.kind == "file" {
            if let Some(path) = fav.path.as_deref() {
                let stripped = strip_verbatim_prefix(path);
                if fav.display_name == path {
                    fav.display_name = stripped.clone();
                }
                fav.path = Some(stripped);
            }
        }
        fav.color = normalize_favorite_color(&fav.color);
    }
    store.favorites.truncate(50);
    store.ui_state = sanitize_ui_state(store.ui_state);
    store
}

fn sanitize_ui_state(mut ui_state: PersistedUiState) -> PersistedUiState {
    if !matches!(
        ui_state.theme.as_str(),
        "monokai" | "nord" | "dracula" | "forest" | "obsidian"
    ) {
        ui_state.theme = "monokai".to_string();
    }
    if !matches!(
        ui_state.log_color_mode.as_str(),
        "full" | "severity" | "off"
    ) {
        ui_state.log_color_mode = "full".to_string();
    }
    ui_state.search_query = ui_state.search_query.chars().take(256).collect();
    ui_state
}

fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
            return format!(r"\\{}", &rest[4..]);
        }
        if matches!(rest.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic()) {
            return rest.to_string();
        }
    }
    path.to_string()
}

fn canonicalize_path(path: PathBuf) -> std::io::Result<PathBuf> {
    let canonical = fs::canonicalize(path)?;
    if cfg!(windows) {
        if let Some(raw) = canonical.to_str() {
            let stripped = strip_verbatim_prefix(raw);
            if stripped != raw
                && fs::canonicalize(&stripped).ok().as_ref() == Some(&canonical)
            {
                return Ok(PathBuf::from(stripped));
            }
        }
    }
    Ok(canonical)
}

fn display_name_for_path(path: &str) -> String {
    path.to_string()
}

fn normalize_hostname(hostname: Option<&str>, host: &str) -> Option<String> {
    let trimmed = hostname.unwrap_or_default().trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(host) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn display_name_for_socket(hostname: Option<&str>, host: &str, port: u16) -> String {
    let trimmed_host = host.trim();
    match hostname.map(str::trim).filter(|value| !value.is_empty()) {
        Some(name) => format!("{name} · {trimmed_host}:{port}"),
        None => format!("{trimmed_host}:{port}"),
    }
}

fn unix_timestamp_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn deferred_update_app_menu(app_handle: &tauri::AppHandle) {
    let app_clone = app_handle.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let app_clone2 = app_clone.clone();
        let _ = app_clone.run_on_main_thread(move || {
            let _ = update_app_menu(&app_clone2);
        });
    });
}

/// Build a favorite list submenu with a separator between entries. Native menus
/// have no per-item padding, so separators are the only way to add vertical
/// breathing room between color-tagged entries.
fn favorite_submenu_with_spacing(
    app_handle: &tauri::AppHandle,
    title: &str,
    items: &[IconMenuItem<tauri::Wry>],
) -> tauri::Result<Submenu<tauri::Wry>> {
    let separators: Vec<PredefinedMenuItem<tauri::Wry>> = (1..items.len())
        .map(|_| PredefinedMenuItem::separator(app_handle))
        .collect::<tauri::Result<Vec<_>>>()?;

    let mut item_refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            item_refs.push(&separators[index - 1]);
        }
        item_refs.push(item);
    }

    Submenu::with_items(app_handle, title, true, &item_refs)
}

pub fn update_app_menu(app_handle: &tauri::AppHandle) -> tauri::Result<()> {
    let mut file_items = Vec::new();
    let mut socket_items = Vec::new();
    let mut separator1 = None;
    let mut separator2 = None;

    if let Ok(store) = load_persisted_store(app_handle) {
        let has_files = !store.recent_files.is_empty();
        let has_sockets = !store.recent_sockets.is_empty();
        
        for file in store.recent_files {
            let item = MenuItem::with_id(app_handle, format!("open_recent_file_{}", file.path), file.display_name, true, None::<&str>)?;
            file_items.push(item);
        }
        
        if has_files && has_sockets {
            separator1 = Some(PredefinedMenuItem::separator(app_handle)?);
        }
        
        for socket in store.recent_sockets {
            let id_host_port = format!("{}:{}", socket.host, socket.port);
            let item = MenuItem::with_id(app_handle, format!("open_recent_socket_{id_host_port}"), socket.display_name, true, None::<&str>)?;
            socket_items.push(item);
        }
        
        if has_files || has_sockets {
            separator2 = Some(PredefinedMenuItem::separator(app_handle)?);
        }
    }

    let clear_item = MenuItem::with_id(app_handle, "clear_all_recent", "Clear All", true, None::<&str>)?;

    let mut recent_items_refs: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = Vec::new();
    for item in &file_items {
        recent_items_refs.push(item);
    }
    if let Some(sep) = &separator1 {
        recent_items_refs.push(sep);
    }
    for item in &socket_items {
        recent_items_refs.push(item);
    }
    if let Some(sep) = &separator2 {
        recent_items_refs.push(sep);
    }
    recent_items_refs.push(&clear_item);

    let open_recent_submenu = Submenu::with_items(
        app_handle,
        "Open Recent",
        true,
        &recent_items_refs,
    )?;

    // ---- Favorites submenu ----
    let mut fav_open_items: Vec<IconMenuItem<tauri::Wry>> = Vec::new();
    let mut fav_edit_items: Vec<IconMenuItem<tauri::Wry>> = Vec::new();
    let mut fav_remove_items: Vec<IconMenuItem<tauri::Wry>> = Vec::new();

    if let Ok(store) = load_persisted_store(app_handle) {
        for fav in &store.favorites {
            let icon = favorite_color_icon(&fav.color);
            if fav.kind == "file" {
                if let Some(ref path) = fav.path {
                    fav_open_items.push(IconMenuItem::with_id(app_handle, format!("open_favorite_file_{path}"), &fav.display_name, true, icon.clone(), None::<&str>)?);
                    fav_edit_items.push(IconMenuItem::with_id(app_handle, format!("edit_favorite_file_{path}"), &fav.display_name, true, icon.clone(), None::<&str>)?);
                    fav_remove_items.push(IconMenuItem::with_id(app_handle, format!("remove_favorite_file_{path}"), &fav.display_name, true, icon, None::<&str>)?);
                }
            } else if fav.kind == "socket" {
                if let (Some(ref host), Some(port)) = (&fav.host, fav.port) {
                    let id_key = format!("{host}:{port}");
                    fav_open_items.push(IconMenuItem::with_id(app_handle, format!("open_favorite_socket_{id_key}"), &fav.display_name, true, icon.clone(), None::<&str>)?);
                    fav_edit_items.push(IconMenuItem::with_id(app_handle, format!("edit_favorite_socket_{id_key}"), &fav.display_name, true, icon.clone(), None::<&str>)?);
                    fav_remove_items.push(IconMenuItem::with_id(app_handle, format!("remove_favorite_socket_{id_key}"), &fav.display_name, true, icon, None::<&str>)?);
                }
            }
        }
    }

    let fav_open_separators: Vec<PredefinedMenuItem<tauri::Wry>> = (1..fav_open_items.len())
        .map(|_| PredefinedMenuItem::separator(app_handle))
        .collect::<tauri::Result<Vec<_>>>()?;
    let mut fav_menu_items: Vec<&dyn tauri::menu::IsMenuItem<tauri::Wry>> = Vec::new();
    for (index, item) in fav_open_items.iter().enumerate() {
        if index > 0 {
            fav_menu_items.push(&fav_open_separators[index - 1]);
        }
        fav_menu_items.push(item);
    }
    let fav_separator;
    if !fav_open_items.is_empty() {
        fav_separator = PredefinedMenuItem::separator(app_handle)?;
        fav_menu_items.push(&fav_separator);
    }
    let add_fav_item = MenuItem::with_id(app_handle, "add_favorite", "Add to Favorites", true, None::<&str>)?;
    fav_menu_items.push(&add_fav_item);

    let fav_edit_submenu = if fav_edit_items.is_empty() {
        None
    } else {
        Some(favorite_submenu_with_spacing(
            app_handle,
            "Edit Favorites",
            &fav_edit_items,
        )?)
    };
    if let Some(ref submenu) = fav_edit_submenu {
        fav_menu_items.push(submenu);
    }

    let fav_remove_submenu = if fav_remove_items.is_empty() {
        None
    } else {
        Some(favorite_submenu_with_spacing(
            app_handle,
            "Remove from Favorites",
            &fav_remove_items,
        )?)
    };
    if let Some(ref submenu) = fav_remove_submenu {
        fav_menu_items.push(submenu);
    }

    let favorites_submenu = Submenu::with_items(app_handle, "Favorites", true, &fav_menu_items)?;

    let open_file_item = MenuItem::with_id(app_handle, "open_file", "Open...", true, Some("CmdOrCtrl+O"))?;
    let connect_socket_item = MenuItem::with_id(app_handle, "connect_socket", "Connect Socket", true, Some("CmdOrCtrl+Shift+O"))?;
    let open_http_item = MenuItem::with_id(app_handle, "open_http_server", "Open from HTTP Server...", true, Some("CmdOrCtrl+Shift+H"))?;
    let save_as_item = MenuItem::with_id(app_handle, "save_as", "Save As...", true, Some("CmdOrCtrl+Shift+S"))?;

    // The startup check records a newer version here. When present, the menu bar
    // shows a red dot and the update item carries a matching red icon.
    let available_update = update::available_version();
    let check_updates_label = match &available_update {
        Some(version) => format!("Check for Updates (v{version})"),
        None => "Check for Updates...".to_string(),
    };
    let help_title = if available_update.is_some() {
        "Help 🔴"
    } else {
        "Help"
    };
    let help_submenu = if available_update.is_some() {
        let check_updates_item = IconMenuItem::with_id(
            app_handle,
            "check_for_updates",
            &check_updates_label,
            true,
            update_badge_icon(),
            None::<&str>,
        )?;
        Submenu::with_items(app_handle, help_title, true, &[&check_updates_item])?
    } else {
        let check_updates_item = MenuItem::with_id(
            app_handle,
            "check_for_updates",
            &check_updates_label,
            true,
            None::<&str>,
        )?;
        Submenu::with_items(app_handle, help_title, true, &[&check_updates_item])?
    };

    let file_submenu = Submenu::with_items(
        app_handle,
        "File",
        true,
        &[
            &open_file_item,
            &connect_socket_item,
            &open_http_item,
            &open_recent_submenu,
            &PredefinedMenuItem::separator(app_handle)?,
            &save_as_item,
            &PredefinedMenuItem::separator(app_handle)?,
            &PredefinedMenuItem::quit(app_handle, Some("Quit LogScope"))?,
        ],
    )?;

    #[cfg(target_os = "macos")]
    {
        let app_menu = Submenu::with_items(
            app_handle,
            "LogScope",
            true,
            &[
                &PredefinedMenuItem::about(
                    app_handle,
                    Some("About LogScope"),
                    Some(tauri::menu::AboutMetadata {
                        credits: Some("© leaf All rights reserved.\n[flying_butterfly@126.com]".to_string()),
                        ..Default::default()
                    }),
                )?,
                &PredefinedMenuItem::separator(app_handle)?,
                &PredefinedMenuItem::services(app_handle, None)?,
                &PredefinedMenuItem::separator(app_handle)?,
                &PredefinedMenuItem::hide(app_handle, None)?,
                &PredefinedMenuItem::hide_others(app_handle, None)?,
                &PredefinedMenuItem::show_all(app_handle, None)?,
                &PredefinedMenuItem::separator(app_handle)?,
                &PredefinedMenuItem::quit(app_handle, None)?,
            ],
        )?;
        let menu = Menu::with_items(
            app_handle,
            &[&app_menu, &file_submenu, &favorites_submenu, &help_submenu],
        )?;
        app_handle.set_menu(menu)?;
    }
    
    #[cfg(not(target_os = "macos"))]
    {
        let menu = Menu::with_items(
            app_handle,
            &[&file_submenu, &favorites_submenu, &help_submenu],
        )?;
        app_handle.set_menu(menu)?;
    }

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // reqwest needs the provider before AppState builds its HTTP clients.
    let _ = rustls::crypto::ring::default_provider().install_default();

    #[cfg(windows)]
    set_windows_app_user_model_id();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .setup(|app| {
            let app_handle = app.handle();
            #[cfg(any(target_os = "macos", windows))]
            {
                app_handle.plugin(tauri_plugin_process::init())?;
                app_handle.plugin(tauri_plugin_updater::Builder::new().build())?;
            }
            let _ = update_app_menu(app_handle);


            app.on_menu_event(move |app_handle, event| {
                let id = event.id().0.as_str();
                if id == "check_for_updates"
                    || id == "open_file"
                    || id == "connect_socket"
                    || id == "open_http_server"
                    || id == "save_as"
                {
                    let _ = app_handle.emit(
                        "menu-event",
                        serde_json::json!({ "action": id }),
                    );
                } else if let Some(path) = id.strip_prefix("open_recent_file_") {
                    let _ = app_handle.emit(
                        "menu-event",
                        serde_json::json!({ "action": "open_recent_file", "path": path }),
                    );
                } else if id == "clear_all_recent" {
                    let mut store = load_persisted_store(app_handle).unwrap_or_else(|_| PersistedStore::default());
                    store.recent_files.clear();
                    store.recent_sockets.clear();
                    let _ = save_persisted_store(app_handle, &store);
                    deferred_update_app_menu(app_handle);
                } else if let Some(path) = id.strip_prefix("clear_recent_file_") {
                    let _ = remove_recent_file(path.to_string(), app_handle.clone());
                    deferred_update_app_menu(app_handle);
                } else if let Some(host_port) = id.strip_prefix("open_recent_socket_") {
                    if let Some((host, port)) = host_port.rsplit_once(':') {
                        if let Ok(port) = port.parse::<u16>() {
                            let _ = app_handle.emit(
                                "menu-event",
                                serde_json::json!({ "action": "open_recent_socket", "host": host, "port": port }),
                            );
                        }
                    }
                } else if let Some(host_port) = id.strip_prefix("clear_recent_socket_") {
                    if let Some((host, port)) = host_port.rsplit_once(':') {
                        if let Ok(port) = port.parse::<u16>() {
                            let _ = remove_recent_socket(host.to_string(), port, app_handle.clone());
                            deferred_update_app_menu(app_handle);
                        }
                    }
                } else if let Some(path) = id.strip_prefix("open_favorite_file_") {
                    let _ = app_handle.emit(
                        "menu-event",
                        serde_json::json!({ "action": "open_favorite_file", "path": path }),
                    );
                } else if let Some(host_port) = id.strip_prefix("open_favorite_socket_") {
                    if let Some((host, port)) = host_port.rsplit_once(':') {
                        if let Ok(port) = port.parse::<u16>() {
                            let hostname = load_persisted_store(app_handle)
                                .ok()
                                .and_then(|store| store.favorites.into_iter()
                                    .find(|f| f.kind == "socket" && f.host.as_deref() == Some(host) && f.port == Some(port))
                                    .and_then(|f| f.hostname));
                            let _ = app_handle.emit(
                                "menu-event",
                                serde_json::json!({ "action": "open_favorite_socket", "host": host, "port": port, "hostname": hostname }),
                            );
                        }
                    }
                } else if id == "add_favorite" {
                    let _ = app_handle.emit(
                        "menu-event",
                        serde_json::json!({ "action": "add_favorite" }),
                    );
                } else if let Some(path) = id.strip_prefix("edit_favorite_file_") {
                    let favorite = load_persisted_store(app_handle)
                        .ok()
                        .and_then(|store| store.favorites.into_iter()
                            .find(|f| f.kind == "file" && f.path.as_deref() == Some(path)));
                    if let Some(favorite) = favorite {
                        let _ = app_handle.emit(
                            "menu-event",
                            serde_json::json!({
                                "action": "edit_favorite_file",
                                "path": path,
                                "displayName": favorite.display_name,
                                "color": favorite.color,
                            }),
                        );
                    }
                } else if let Some(host_port) = id.strip_prefix("edit_favorite_socket_") {
                    if let Some((host, port)) = host_port.rsplit_once(':') {
                        if let Ok(port) = port.parse::<u16>() {
                            let favorite = load_persisted_store(app_handle)
                                .ok()
                                .and_then(|store| store.favorites.into_iter()
                                    .find(|f| f.kind == "socket" && f.host.as_deref() == Some(host) && f.port == Some(port)));
                            if let Some(favorite) = favorite {
                                let _ = app_handle.emit(
                                    "menu-event",
                                    serde_json::json!({
                                        "action": "edit_favorite_socket",
                                        "host": host,
                                        "port": port,
                                        "hostname": favorite.hostname,
                                        "displayName": favorite.display_name,
                                        "color": favorite.color,
                                    }),
                                );
                            }
                        }
                    }
                } else if let Some(path) = id.strip_prefix("remove_favorite_file_") {
                    let _ = remove_favorite("file".to_string(), Some(path.to_string()), None, None, app_handle.clone());
                    deferred_update_app_menu(app_handle);
                } else if let Some(host_port) = id.strip_prefix("remove_favorite_socket_") {
                    if let Some((host, port)) = host_port.rsplit_once(':') {
                        if let Ok(port) = port.parse::<u16>() {
                            let _ = remove_favorite("socket".to_string(), None, Some(host.to_string()), Some(port), app_handle.clone());
                            deferred_update_app_menu(app_handle);
                        }
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            open_log_file,
            register_log_file,
            load_log_session,
            unload_log_session,
            connect_log_socket,
            reconnect_log_socket,
            get_log_socket_status,
            close_log_session,
            save_log_session_as,
            get_log_source_changes,
            start_udp_discovery,
            stop_udp_discovery,
            get_persisted_state,
            save_ui_state,
            save_http_server_url,
            fetch_http_service_logs,
            fetch_http_service_log_by_id,
            open_http_log,
            get_log_http_status,
            retry_http_log_sync,
            remove_recent_file,
            remove_recent_socket,
            add_favorite_file,
            add_favorite_socket,
            update_favorite,
            remove_favorite,
            get_log_lines,
            get_log_markers,
            get_shader_variant_missing_logs,
            get_marker_payload,
            get_marker_copy_text,
            copy_text_to_clipboard,
            read_text_from_clipboard,
            refresh_log_file,
            rescan_log_markers,
            search_log_text,
            update_marker_config,
            get_desktop_build_info,
            get_desktop_latest_manifest_info,
            force_desktop_reinstall,
            set_available_desktop_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running log_scope");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn builds_offsets_for_lf_and_crlf_lines() {
        let path = test_file_path("line-index.log");
        fs::write(&path, b"one\r\ntwo\nthree").unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        assert_eq!(session.line_offsets, vec![0, 5, 9]);
        assert_eq!(session.file_size, 14);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_only_requested_line_range() {
        let path = test_file_path("line-range.log");
        fs::write(&path, b"alpha\nbeta\ngamma\ndelta\n").unwrap();
        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        let range = session.read_lines(7, 2, 2).unwrap();

        assert_eq!(range.session_id, 7);
        assert_eq!(range.start_line, 2);
        assert_eq!(range.total_lines, 4);
        assert_eq!(
            range
                .lines
                .iter()
                .map(|line| (line.line_number, line.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(2, "beta"), (3, "gamma")]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn treats_empty_file_as_zero_lines() {
        let path = test_file_path("empty.log");
        File::create(&path).unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        assert!(session.line_offsets.is_empty());
        assert_eq!(session.read_lines(1, 1, 20).unwrap().line_count, 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn collects_unique_shader_variant_missing_logs_in_source_order() {
        let path = test_file_path("shader-variant-missing.log");
        let first = "Shader SPGF/Scenes/Scene_City01_water_PC, subshader 0, pass 0, stage all: variant FOG_LINEAR _SHADOWS_SOFT not found.";
        let second = "Shader SPGF/Characters/Hero, subshader 1, pass 2, stage all: variant SKIN_ON not found.";
        let pixel = "Shader SPGF/Cartoon/Toon, subshader 0, pass 0, stage pixel: variant FOG_LINEAR _ADDITIONAL_LIGHTS _ADDITIONAL_LIGHT_SHADOWS _MAIN_LIGHT_SHADOWS_CASCADE _SCREEN_SPACE_OCCLUSION _SHADOWS_SOFT not found.";
        fs::write(
            &path,
            format!(
                "16:31:55\t{first}\nUnityEngine.Rendering.RenderPipelineManager:DoRenderLoop_Internal(RenderPipelineAsset, IntPtr, Object)\n16:31:56\t{first}\nnot a shader variant\n16:31:57\t{second}\n16:31:58\t{pixel}\n"
            ),
        )
        .unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        assert_eq!(
            session.shader_variant_missing_entries,
            vec![
                format!("16:31:55\t{first}"),
                format!("16:31:57\t{second}"),
                format!("16:31:58\t{pixel}"),
            ]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn refresh_indexes_appended_lines_without_rebuilding() {
        let path = test_file_path("append.log");
        fs::write(&path, b"one\n").unwrap();
        let mut session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        append_bytes(&path, b"two\nthree").unwrap();
        let metadata = session.refresh(9, &MarkerConfig::default()).unwrap();
        let range = session.read_lines(9, 1, 10).unwrap();

        assert_eq!(metadata.session_id, 9);
        assert_eq!(metadata.appended_bytes, 9);
        assert_eq!(metadata.appended_lines, 2);
        assert!(!metadata.was_truncated);
        assert_eq!(
            range
                .lines
                .iter()
                .map(|line| (line.line_number, line.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "one"), (2, "two"), (3, "three")]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn refresh_rebuilds_after_truncation() {
        let path = test_file_path("truncate.log");
        fs::write(&path, b"one\ntwo\nthree\n").unwrap();
        let mut session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        fs::write(&path, b"fresh\n").unwrap();
        let metadata = session.refresh(3, &MarkerConfig::default()).unwrap();
        let range = session.read_lines(3, 1, 10).unwrap();

        assert!(metadata.was_truncated);
        assert_eq!(metadata.appended_bytes, 0);
        assert_eq!(metadata.line_count, 1);
        assert_eq!(range.lines[0].text, "fresh");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn extracts_send_and_receive_message_markers() {
        let path = test_file_path("messages.log");
        fs::write(
            &path,
            concat!(
                "13:05:41\t========= Send Message ([10] GETSERVER) [05:05:41] =========\n",
                "{\n",
                "    \"AppVersion\": 300\n",
                "}\n",
                "============================================\n",
                "\n",
                "13:05:42\tOpenUI\tUIShield\n",
                "13:05:42\t========= Receive Message ([43] S_LOGIN_RESULT) [05:05:42] =========\n",
                "\n",
                "13:05:42\tGOT LOGIN RESPOSE\t1\n",
            ),
        )
        .unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        assert_eq!(session.markers.len(), 2);
        assert_eq!(session.markers[0].title, "[10] GETSERVER");
        assert_eq!(session.markers[0].direction, "Send");
        assert_eq!(session.markers[0].start_line, 1);
        assert_eq!(session.markers[0].end_line, 5);
        assert_eq!(session.markers[0].parse_status, "ok");
        assert_eq!(session.markers[1].title, "[43] S_LOGIN_RESULT");
        assert_eq!(session.markers[1].parse_status, "raw");

        let payload = session
            .marker_payloads
            .get(&session.markers[0].id)
            .expect("payload exists");
        assert_eq!(payload.parsed_json.as_ref().unwrap()["AppVersion"], 300);
        assert!(!payload.was_truncated);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn gives_same_message_id_stable_color_and_lane() {
        let path = test_file_path("message-lanes.log");
        fs::write(
            &path,
            concat!(
                "13:05:41\t========= Send Message ([42] LOGIN) [05:05:41] =========\n",
                "{}\n",
                "============================================\n",
                "13:05:42\t========= Receive Message ([84] PING) [05:05:42] =========\n",
                "{}\n",
                "============================================\n",
                "13:05:43\t========= Receive Message ([42] LOGIN) [05:05:43] =========\n",
                "{}\n",
                "============================================\n",
            ),
        )
        .unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();
        let login_markers = session
            .markers
            .iter()
            .filter(|marker| marker.message_id == 42)
            .collect::<Vec<_>>();

        assert_eq!(login_markers.len(), 2);
        assert_eq!(login_markers[0].color, login_markers[1].color);
        assert_eq!(login_markers[0].lane_ratio, login_markers[1].lane_ratio);
        assert_eq!(login_markers[0].lane_ratio, 0.5);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn extracts_json_state_stack_and_keyword_markers() {
        let path = test_file_path("mixed-markers.log");
        fs::write(
            &path,
            concat!(
                "13:04:34\t{\"event_name\":\"c_p_010_launch_game\",\"value\":1}\n",
                "13:05:41\tChangeState\tInit\tframe\t1\t{\n",
                "    \"n\": 0\n",
                "}\n",
                "stack traceback:\n",
                "\tApplication.lua:28: in function <Application.lua:27>\n",
                "13:05:42\tSaves/SaveFunc.lua:6: FuncUnlock not found: 149\n",
            ),
        )
        .unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        assert!(session
            .markers
            .iter()
            .any(|marker| marker.kind == "json_event" && marker.title == "c_p_010_launch_game"));
        assert!(session
            .markers
            .iter()
            .any(|marker| marker.kind == "state_change"
                && marker.start_line == 2
                && marker.end_line == 4));
        assert!(session
            .markers
            .iter()
            .any(|marker| marker.kind == "error_stack"
                && marker.start_line == 5
                && marker.end_line == 6));
        assert!(session
            .markers
            .iter()
            .any(|marker| marker.kind == "keyword" && marker.start_line == 7));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn respects_rule_enabled_switches() {
        let path = test_file_path("mixed-markers-disabled.log");
        fs::write(
            &path,
            concat!(
                "13:04:34\t{\"event_name\":\"c_p_010_launch_game\",\"value\":1}\n",
                "13:05:41\tChangeState\tInit\tframe\t1\t{\n",
                "    \"n\": 0\n",
                "}\n",
                "13:05:41\t========= Send Message ([42] LOGIN) [05:05:41] =========\n",
                "{}\n",
                "============================================\n",
                "stack traceback:\n",
                "\tApplication.lua:28: in function <Application.lua:27>\n",
                "13:05:42\tSaves/SaveFunc.lua:6: FuncUnlock not found: 149\n",
            ),
        )
        .unwrap();

        let mut config = MarkerConfig::default();
        config.rule_enabled.json_event = false;
        config.rule_enabled.state_change = false;
        config.rule_enabled.message_blocks = false;

        let session = LogSession::open(path.clone(), &config).unwrap();

        assert!(!session.markers.iter().any(|marker| marker.kind == "json_event"));
        assert!(!session.markers.iter().any(|marker| marker.kind == "state_change"));
        assert!(!session.markers.iter().any(|marker| marker.kind == "message"));
        assert!(session.markers.iter().any(|marker| marker.kind == "error_stack"));
        assert!(session.markers.iter().any(|marker| marker.kind == "keyword"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn closes_stack_trace_before_next_plain_log_line() {
        let path = test_file_path("stack-end.log");
        fs::write(
            &path,
            concat!(
                "System.Exception: boom\n",
                "stack traceback:\n",
                "\tAssets/Lua~/foo.lua:1: in main chunk\n",
                "  at Game.Main() [0x00001] in Game.cs:10\n",
                "\n",
                "(Filename: Game.cs Line: 10)\n",
                "\n",
                "Failed to create MaterialEnum, enum UnityEngine.Rendering.ztest not found\n",
            ),
        )
        .unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();
        let stack_marker = session
            .markers
            .iter()
            .find(|marker| marker.kind == "error_stack")
            .expect("stack marker exists");
        assert_eq!(stack_marker.start_line, 2);
        assert_eq!(stack_marker.end_line, 7);
        let payload = session
            .marker_payloads
            .get(&stack_marker.id)
            .expect("stack payload exists");
        assert!(!payload.raw_text.contains("Failed to create MaterialEnum"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn truncates_large_marker_payload_for_ui_preview() {
        let payload = MarkerPayload {
            marker_id: "marker-1".to_string(),
            raw_text: "a".repeat(MAX_MARKER_PAYLOAD_BYTES + 128),
            parse_status: "raw".to_string(),
            parsed_json: Some(serde_json::json!({ "large": true })),
            parse_error: None,
            was_truncated: false,
            original_bytes: 0,
        };

        let limited = limit_marker_payload_for_ui(payload);
        assert!(limited.was_truncated);
        assert_eq!(limited.original_bytes, MAX_MARKER_PAYLOAD_BYTES + 128);
        assert_eq!(limited.parse_status, "truncated");
        assert!(limited.parsed_json.is_none());
        assert!(limited.raw_text.len() > MAX_MARKER_PAYLOAD_BYTES);
        assert!(limited.raw_text.contains("truncated"));
    }

    #[test]
    fn searches_forward_and_previous_with_wraparound() {
        let path = test_file_path("search.log");
        fs::write(
            &path,
            concat!(
                "alpha first\n",
                "beta target one\n",
                "gamma\n",
                "target two\n",
                "omega\n",
            ),
        )
        .unwrap();
        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        let next = search_text_snapshot(
            4,
            session.search_snapshot(),
            "target".to_string(),
            3,
            0,
            "next".to_string(),
            false,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert_eq!(next.matches[next.active_match_index - 1].line_number, 4);
        assert_eq!(next.total_matches, 2);
        assert_eq!(next.active_match_index, 2);
        assert!(!next.wrapped);

        let previous = search_text_snapshot(
            4,
            session.search_snapshot(),
            "target".to_string(),
            3,
            0,
            "previous".to_string(),
            false,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            previous.matches[previous.active_match_index - 1].line_number,
            2
        );
        assert_eq!(previous.total_matches, 2);
        assert_eq!(previous.active_match_index, 1);

        let wrapped_next = search_text_snapshot(
            4,
            session.search_snapshot(),
            "target".to_string(),
            4,
            1,
            "next".to_string(),
            false,
            false,
            false,
            true,
            true,
        )
        .unwrap();
        assert_eq!(
            wrapped_next.matches[wrapped_next.active_match_index - 1].line_number,
            2
        );
        assert_eq!(wrapped_next.active_match_index, 1);
        assert!(wrapped_next.wrapped);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn searches_regex_and_whole_word_with_total_count() {
        let path = test_file_path("search-regex.log");
        fs::write(
            &path,
            concat!("error err error42\n", "WARN warning\n", "fatal exception\n",),
        )
        .unwrap();
        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        let regex = search_text_snapshot(
            7,
            session.search_snapshot(),
            "WARN|fatal".to_string(),
            1,
            0,
            "next".to_string(),
            true,
            true,
            false,
            true,
            true,
        )
        .unwrap();
        assert_eq!(regex.total_matches, 2);
        assert_eq!(regex.matches[regex.active_match_index - 1].line_number, 2);
        assert_eq!(regex.active_match_index, 1);

        let whole_word = search_text_snapshot(
            7,
            session.search_snapshot(),
            "error".to_string(),
            1,
            1,
            "next".to_string(),
            false,
            false,
            true,
            true,
            true,
        )
        .unwrap();
        assert_eq!(whole_word.total_matches, 1);
        assert_eq!(whole_word.matches[0].line_number, 1);
        assert_eq!(whole_word.active_match_index, 1);

        let single = search_text_snapshot(
            7,
            session.search_snapshot(),
            "error".to_string(),
            1,
            0,
            "next".to_string(),
            false,
            false,
            false,
            true,
            false,
        )
        .unwrap();
        assert_eq!(single.matches.len(), 1);
        assert_eq!(single.matches[0].line_number, 1);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn keeps_multiline_csv_message_as_raw_payload() {
        let path = test_file_path("csv-message.log");
        fs::write(
            &path,
            concat!(
                "13:05:42\t========= Receive Message ([342] S_GET_CSVFILE_RESULT) [21:07:24, 0.058000] =========\n",
                "{\n",
                "    \"File\": {\n",
                "        \"Data\": \"A,B\n",
                "1,2\n",
                "\",\n",
                "        \"Info\": {\"Filename\": \"BadJsonCsv.csv\"}\n",
                "    },\n",
                "    \"Result\": 1\n",
                "}\n",
                "============================================\n",
            ),
        )
        .unwrap();

        let session = LogSession::open(path.clone(), &MarkerConfig::default()).unwrap();

        assert_eq!(session.markers.len(), 1);
        assert_eq!(session.markers[0].message_id, 342);
        assert_eq!(session.markers[0].parse_status, "raw");
        let payload = session
            .marker_payloads
            .get(&session.markers[0].id)
            .expect("payload exists");
        assert!(payload.raw_text.contains("BadJsonCsv.csv"));
        assert!(payload.parse_error.is_some());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn scans_real_game_log_when_available() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("com.sevenpirates.monster.gameLog.log");
        if !path.exists() {
            return;
        }

        let session = LogSession::open(path, &MarkerConfig::default()).unwrap();

        assert!(session.markers.len() >= 100);
        assert!(session.markers.iter().any(
            |marker| marker.message_id == 342 && marker.message_name == "S_GET_CSVFILE_RESULT"
        ));
        assert!(session
            .markers
            .iter()
            .any(|marker| marker.message_id == 42 && marker.message_name == "LOGIN"));
    }

    #[test]
    fn normalizes_favorite_colors_to_palette() {
        assert_eq!(normalize_favorite_color("#34d399"), "#34d399");
        assert_eq!(normalize_favorite_color("  #34D399 "), "#34d399");
        assert_eq!(normalize_favorite_color(""), DEFAULT_FAVORITE_COLOR);
        assert_eq!(normalize_favorite_color("#123456"), DEFAULT_FAVORITE_COLOR);
    }

    #[test]
    fn renders_favorite_color_icon_as_rgba_disc() {
        let image = favorite_color_icon("#f87171").unwrap();
        assert_eq!(image.width(), 36);
        assert_eq!(image.height(), 36);
        let rgba = image.rgba();
        assert_eq!(rgba.len(), 36 * 36 * 4);
        // Center pixel is opaque, corner pixel is fully transparent.
        assert_eq!(&rgba[(18 * 36 + 18) * 4..(18 * 36 + 18) * 4 + 4], &[248, 113, 113, 255]);
        assert_eq!(rgba[3], 0);
    }

    #[test]
    fn updates_favorite_name_and_color_without_changing_identity() {
        let mut favorites = vec![
            PersistedFavorite {
                kind: "file".to_string(),
                path: Some("a.log".to_string()),
                host: None,
                port: None,
                hostname: None,
                display_name: "a.log".to_string(),
                color: "#60a5fa".to_string(),
            },
            PersistedFavorite {
                kind: "socket".to_string(),
                path: None,
                host: Some("127.0.0.1".to_string()),
                port: Some(8765),
                hostname: Some("dev-host".to_string()),
                display_name: "old".to_string(),
                color: "#34d399".to_string(),
            },
        ];

        apply_favorite_update(
            &mut favorites,
            "file",
            Some("a.log"),
            None,
            None,
            Some("My Log"),
            Some("#f87171"),
        )
        .unwrap();
        assert_eq!(favorites[0].display_name, "My Log");
        assert_eq!(favorites[0].color, "#f87171");
        assert_eq!(favorites[0].path.as_deref(), Some("a.log"));

        apply_favorite_update(
            &mut favorites,
            "socket",
            None,
            Some("127.0.0.1"),
            Some(8765),
            Some("   "),
            None,
        )
        .unwrap();
        assert_eq!(favorites[1].display_name, "127.0.0.1:8765");
        assert_eq!(favorites[1].color, "#34d399");
        assert_eq!(favorites[1].host.as_deref(), Some("127.0.0.1"));

        assert!(apply_favorite_update(
            &mut favorites,
            "file",
            Some("missing.log"),
            None,
            None,
            None,
            None,
        )
        .is_err());
    }

    #[test]
    fn renders_update_badge_as_red_disc() {
        let image = update_badge_icon().unwrap();
        assert_eq!(image.width(), 36);
        assert_eq!(image.height(), 36);
        let rgba = image.rgba();
        assert_eq!(
            &rgba[(18 * 36 + 18) * 4..(18 * 36 + 18) * 4 + 4],
            &[239, 68, 68, 255]
        );
    }

    #[test]
    fn strips_windows_verbatim_prefix_when_canonicalizing() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\Y:\pm-devs\Output\PersistentData\gameLog.log"),
            r"Y:\pm-devs\Output\PersistentData\gameLog.log"
        );
        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share\logs\game.log"),
            r"\\server\share\logs\game.log"
        );
        let path = test_file_path("canonicalize.log");
        fs::write(&path, b"hello\n").unwrap();
        let canonical = canonicalize_path(path.clone()).unwrap();
        assert!(!canonical.to_string_lossy().starts_with(r"\\?\"));
        fs::remove_file(path).unwrap();
    }

    fn test_file_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        path.push(format!("log-scope-{suffix}-{name}"));
        path
    }

    fn append_bytes(path: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(bytes)
    }
}
