//! Tray app that supervises the `model-proxy-v3` SEA binary.
//!
//! The app owns the proxy process and drives it over the JSON-RPC control
//! channel on stdio (`--rpc`, doc §3). It never proxies model traffic itself:
//! clients keep talking HTTP to the proxy's own port. This file is the
//! supervisor, the tray and the window's command surface; `rpc.rs` is the
//! protocol half.

mod firewall;
mod rpc;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use tauri::{
    image::Image,
    menu::{MenuBuilder, MenuEvent, MenuItem, MenuItemBuilder, SubmenuBuilder},
    tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, WindowEvent,
};
use tauri_plugin_opener::OpenerExt;
use tauri_plugin_shell::{process::CommandEvent, ShellExt};
use tokio::sync::mpsc;

use rpc::{NdjsonFramer, RpcClient, RPC_SHUTDOWN_TIMEOUT};

/// Tray art. `image-png` is a non-default tauri feature — without it these
/// compile but fail to decode at runtime; see src-tauri/Cargo.toml.
const ICON_RUNNING: &[u8] = include_bytes!("../icons/tray-running.png");
const ICON_STOPPED: &[u8] = include_bytes!("../icons/tray-stopped.png");
const ICON_ERROR: &[u8] = include_bytes!("../icons/tray-error.png");

/// The proxy's own default port (`src/server.ts`).
const DEFAULT_PORT: u16 = 8788;
/// The proxy's home-config default, relative to the user's home directory.
///
/// Must match `HOME_PROXY_CONFIG_PATH` in `src/utils/config-loader.ts`. Both are
/// deliberately this same literal on *every* platform — not
/// `~/Library/Application Support`, not `%APPDATA%` — so the tray and a directly
/// launched proxy resolve to the same file.
const HOME_CONFIG_RELATIVE: &str = ".config/model-proxy-v3/proxy_config.toml";
/// How long to wait for the port to be released after a kill before spawning
/// anyway, and how often to re-check.
const PORT_FREE_TIMEOUT: Duration = Duration::from_secs(5);
const PORT_FREE_POLL: Duration = Duration::from_millis(50);
/// Bounded timeout for live health probes (`status.get` + loopback TCP).
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Wake watchdog cadence and sleep-gap detection threshold (Windows & macOS).
const WAKE_WATCHDOG_TICK: Duration = Duration::from_secs(5);
const WAKE_JUMP_THRESHOLD: Duration = Duration::from_secs(15);
/// Periodic health/uptime refresh cadence (2 * 5s = 10s).
const PERIODIC_HEALTH_TICKS: u32 = 2;
/// Auto-restart after this many consecutive failed periodic health probes.
const UNHEALTHY_RESTART_THRESHOLD: u32 = 2;
/// Bounded lossy sink queue for decoupling sidecar pipe reads from logging/UI emits.
const SIDECAR_SINK_QUEUE_CAPACITY: usize = 256;

/// Detect whether the OS likely slept and woke up between two watchdog ticks.
///
/// - On macOS, `Instant` (`CLOCK_UPTIME_RAW`) pauses during sleep while `SystemTime` jumps.
/// - On Windows, `SystemTime` and `Instant` (`QueryPerformanceCounter`) advance across
///   S3 / Modern Standby sleep, causing a single 5s sleep tick to span >= 15s.
fn is_wake_jump(wall_elapsed: Option<Duration>, mono_elapsed: Duration) -> bool {
    let wall_jumped = wall_elapsed
        .map(|d| d >= WAKE_JUMP_THRESHOLD)
        .unwrap_or(false);
    let mono_jumped = mono_elapsed >= WAKE_JUMP_THRESHOLD;
    wall_jumped || mono_jumped
}

enum SidecarSinkEvent {
    Notification(Value),
    StderrLine(String),
    StreamError(String),
}

#[derive(Clone, Debug, PartialEq)]
enum ProxyStatus {
    Stopped,
    Running,
    /// The child could not be spawned, or exited on its own with an error.
    Failed(String),
}

impl ProxyStatus {
    fn is_running(&self) -> bool {
        matches!(self, ProxyStatus::Running)
    }
}

/// Classify a child exit: a stop we asked for — or a clean exit — is `Stopped`;
/// anything else is a failure the window and the tray must show (doc §5).
fn exit_status(expected: bool, code: Option<i32>, signal: Option<i32>) -> ProxyStatus {
    if expected {
        return ProxyStatus::Stopped;
    }
    match code {
        Some(0) => ProxyStatus::Stopped,
        _ => ProxyStatus::Failed(format!(
            "the proxy exited unexpectedly (code {code:?}, signal {signal:?})"
        )),
    }
}

struct ProxyState {
    rpc: Arc<RpcClient>,
    /// Absolute path handed to the child, and shown in the window (doc §7).
    config_path: Option<PathBuf>,
    port: u16,
    status: Mutex<ProxyStatus>,
    /// `version` from the last successful `status.get`; `None` until then.
    proxy_version: Mutex<Option<String>>,
    /// Message from the last failed `config.reload`. Drives the amber icon
    /// even while the proxy keeps running (doc §5).
    reload_error: Mutex<Option<String>>,
    /// Set while a stop is in progress, so the reader can tell an exit we asked
    /// for from a crash (doc §5). Cleared by the reader when it classifies the
    /// exit.
    stopping: AtomicBool,
    /// Serializes start/stop/restart/wake-recovery transitions so concurrent
    /// callers cannot spawn duplicate sidecars.
    lifecycle_lock: tokio::sync::Mutex<()>,
    /// Consecutive failed health probes while attached; drives auto-recovery.
    consecutive_health_failures: Mutex<u32>,
}

impl ProxyState {
    fn status(&self) -> ProxyStatus {
        self.status.lock().unwrap().clone()
    }

    fn set_status(&self, status: ProxyStatus) {
        *self.status.lock().unwrap() = status;
    }
}

/// Handles to the two menu items whose text tracks the status. The menu itself
/// is not kept — the `TrayIcon` owns its own copy.
struct TrayMenu {
    status: MenuItem<tauri::Wry>,
    toggle: MenuItem<tauri::Wry>,
}

/// Clone the shared state out of an app handle.
///
/// `State<'_, T>` borrows the handle, so it cannot cross an `.await` in an
/// async command or a spawned task. Cloning the `Arc` gives an owned handle.
fn state_of(app: &AppHandle) -> Arc<ProxyState> {
    let state = app.state::<Arc<ProxyState>>();
    Arc::clone(state.inner())
}

/// `~/.config/model-proxy-v3/proxy_config.toml`, creating the directory first.
///
/// The directory is created here rather than left to the proxy: passing
/// `PROXY_CONFIG_PATH` explicitly means the proxy's own resolver
/// (`resolveDefaultProxyConfigPath`, `config-loader.ts`) never runs, and that is
/// what would otherwise create it. `persistProxyConfigToPath` writes
/// `<path>.tmp` with no mkdir, so without this a first `config.put` on a fresh
/// install would fail.
///
/// `None` only when the home directory cannot be determined.
fn home_config_path() -> Option<PathBuf> {
    let path = dirs::home_dir()?.join(HOME_CONFIG_RELATIVE);
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            eprintln!("[tray] could not create {}: {err}", parent.display());
        }
    }
    Some(path)
}

/// Resolve the config the proxy will read (doc §7).
///
/// `PROXY_CONFIG_PATH` wins, then the absolute path in `tauri.conf.json` under
/// `plugins."proxy-tray".configPath`, then [`home_config_path`]. Never derived
/// from the working directory: a Finder launch has cwd `/`, where any relative
/// path resolves to something that does not exist.
///
/// `None` means the home directory could not be determined. The caller then
/// omits `PROXY_CONFIG_PATH` entirely rather than passing an empty string — an
/// empty value is falsy and `server.ts`'s `||` would discard it. Omitting is
/// harmless: the proxy's own resolver lands on the same home path.
fn resolve_config_path(config: &tauri::Config) -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PROXY_CONFIG_PATH") {
        return Some(PathBuf::from(path));
    }
    let configured = config
        .plugins
        .0
        .get("proxy-tray")
        .and_then(|plugin| plugin.get("configPath"))
        .and_then(serde_json::Value::as_str);
    if let Some(path) = configured.filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(path));
    }
    match home_config_path() {
        Some(path) => {
            eprintln!(
                "[tray] no PROXY_CONFIG_PATH and no plugins.\"proxy-tray\".configPath: using {}",
                path.display()
            );
            Some(path)
        }
        None => {
            eprintln!("[tray] could not determine the home directory; the proxy will resolve its own default");
            None
        }
    }
}

/// Resolve the port the proxy listens on.
///
/// `PORT` wins, then `plugins."proxy-tray".port` in `tauri.conf.json`, then
/// [`DEFAULT_PORT`]. The proxy itself has no port setting — it reads `PORT` from
/// the environment (`server.ts:13`) — so this is the only knob, and the file
/// fallback is what lets a Finder launch choose a port at all.
fn resolve_port(config: &tauri::Config) -> u16 {
    if let Ok(raw) = std::env::var("PORT") {
        match raw.parse() {
            Ok(port) => return port,
            Err(err) => eprintln!("[tray] ignoring PORT={raw:?} ({err})"),
        }
    }

    match config
        .plugins
        .0
        .get("proxy-tray")
        .and_then(|plugin| plugin.get("port"))
        .and_then(Value::as_u64)
    {
        Some(port) if port <= u16::MAX as u64 => port as u16,
        Some(port) => {
            eprintln!(
                "[tray] ignoring plugins.\"proxy-tray\".port={port}: not a valid port; \
                 using {DEFAULT_PORT}"
            );
            DEFAULT_PORT
        }
        None => DEFAULT_PORT,
    }
}

pub fn run() {
    tauri::Builder::default()
        // Must be first: a second launch hands off to the running app instead of
        // starting a second proxy that would fight over the same port (doc §7).
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_window(app);
        }))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            proxy_status,
            proxy_start,
            proxy_stop,
            proxy_restart,
            proxy_check_health,
            rpc_call,
            reload_config,
            export_provider,
            open_dashboard,
        ])
        .setup(|app| {
            let state = Arc::new(ProxyState {
                rpc: RpcClient::new(),
                config_path: resolve_config_path(app.config()),
                port: resolve_port(app.config()),
                status: Mutex::new(ProxyStatus::Stopped),
                proxy_version: Mutex::new(None),
                reload_error: Mutex::new(None),
                stopping: AtomicBool::new(false),
                lifecycle_lock: tokio::sync::Mutex::new(()),
                consecutive_health_failures: Mutex::new(0),
            });
            app.manage(Arc::clone(&state));
            app.manage(build_tray(app)?);
            hide_on_close(app.handle());
            // A failed autostart is not fatal: the tray goes amber and the
            // window shows why, which beats an app that will not launch.
            if let Err(err) = spawn_proxy_locked(app.handle().clone(), &state) {
                eprintln!("[tray] {err}");
            }
            // Start the cross-platform OS wake detector and periodic health watchdog.
            spawn_wake_watchdog(app.handle().clone(), state);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let RunEvent::Exit = event {
                let state = state_of(app_handle);
                tauri::async_runtime::block_on(stop_proxy(app_handle, &state));
            }
        });
}

/// Build the tray icon and its menu.
///
/// Built here rather than through the `app.trayIcon` config key, which would
/// create a second, menu-less icon alongside this one.
fn build_tray(app: &tauri::App) -> tauri::Result<TrayMenu> {
    let status = MenuItemBuilder::with_id("status", "Stopped")
        .enabled(false)
        .build(app)?;
    let toggle = MenuItemBuilder::with_id("toggle", "Start").build(app)?;
    let restart = MenuItemBuilder::with_id("restart", "Restart").build(app)?;
    let open = MenuItemBuilder::with_id("open_dashboard", "Open Dashboard").build(app)?;
    let reload = MenuItemBuilder::with_id("reload_config", "Reload Config").build(app)?;

    let export_pi = MenuItemBuilder::with_id("export_pi", "for pi").build(app)?;
    let export_openclaw = MenuItemBuilder::with_id("export_openclaw", "for openclaw").build(app)?;
    let export_dsh = MenuItemBuilder::with_id("export_dsh", "for dsh").build(app)?;
    let export = SubmenuBuilder::with_id(app, "export", "Export Provider Config")
        .item(&export_pi)
        .item(&export_openclaw)
        .item(&export_dsh)
        .build()?;

    let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&status)
        .item(&toggle)
        .item(&restart)
        .separator()
        .item(&open)
        .item(&reload)
        .item(&export)
        .separator()
        .item(&quit)
        .build()?;

    TrayIconBuilder::with_id("main")
        .icon(Image::from_bytes(ICON_STOPPED)?)
        .icon_as_template(false)
        .tooltip("model_proxy_v3")
        .menu(&menu)
        // Left click opens the window; the menu is bound to right click (§5).
        .show_menu_on_left_click(false)
        .on_menu_event(on_menu_event)
        .on_tray_icon_event(on_tray_icon_event)
        .build(app)?;

    Ok(TrayMenu { status, toggle })
}

/// Live liveness probe: verifies both stdio JSON-RPC (`status.get`) and loopback
/// TCP listener reachability (`127.0.0.1:<port>`) concurrently within `timeout`.
async fn probe_health(state: &Arc<ProxyState>, timeout: Duration) -> Result<Value, String> {
    if !state.rpc.is_attached() {
        return Err("the proxy is not running".to_string());
    }
    let port = state.port;
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let tcp_handle =
        tauri::async_runtime::spawn_blocking(move || TcpStream::connect_timeout(&addr, timeout));
    let rpc_res = Arc::clone(&state.rpc)
        .call_with_timeout("status.get", json!({}), timeout)
        .await;
    let tcp_res = tcp_handle.await;
    let status_val = rpc_res.map_err(|err| format!("RPC status.get probe failed: {err}"))?;
    match tcp_res {
        Ok(Ok(stream)) => {
            drop(stream);
            Ok(status_val)
        }
        Ok(Err(err)) => Err(format!("HTTP loopback 127.0.0.1:{port} unreachable: {err}")),
        Err(err) => Err(format!("HTTP loopback probe task failed: {err}")),
    }
}

/// Update the tray icon, tooltip, menu, and window status from cached state
/// without issuing a blocking RPC round-trip.
fn refresh_tray_snapshot(
    app: &AppHandle,
    state: &Arc<ProxyState>,
    uptime_ms: Option<u64>,
    active_requests: Option<u64>,
) {
    let status = state.status();
    let reload_error = state.reload_error.lock().unwrap().clone();
    let version = state.proxy_version.lock().unwrap().clone();

    let (icon, label, error) = match &status {
        ProxyStatus::Running => {
            let label = match &version {
                Some(version) => format!("Running on :{} · (ver {})", state.port, version),
                None => format!("Running on :{}", state.port),
            };
            (ICON_RUNNING, label, None)
        }
        ProxyStatus::Stopped => (ICON_STOPPED, "Stopped".to_string(), None),
        ProxyStatus::Failed(err) => (ICON_ERROR, format!("Error: {err}"), Some(err.clone())),
    };

    // A failed reload is amber even while the proxy runs (doc §5).
    let icon = if reload_error.is_some() {
        ICON_ERROR
    } else {
        icon
    };
    let label = match (&reload_error, status.is_running()) {
        (Some(err), true) => format!("{label} — reload failed: {err}"),
        _ => label,
    };

    match app.tray_by_id("main") {
        Some(tray) => {
            match Image::from_bytes(icon) {
                Ok(image) => {
                    let _ = tray.set_icon_with_as_template(Some(image), false);
                }
                Err(err) => eprintln!("[tray] could not decode the tray icon: {err}"),
            }
            let _ = tray.set_tooltip(Some(label.as_str()));
        }
        None => eprintln!("[tray] no tray icon registered under id \"main\""),
    }

    match app.try_state::<TrayMenu>() {
        Some(menu) => {
            let _ = menu.status.set_text(&label);
            let _ = menu
                .toggle
                .set_text(if status.is_running() { "Stop" } else { "Start" });
        }
        None => eprintln!("[tray] no tray menu in state"),
    }

    let mut payload = json!({
        "running": status.is_running(),
        "port": state.port,
        "label": label,
        "error": error,
        "reloadError": reload_error,
        "configPath": state
            .config_path
            .as_ref()
            .map(|path| path.to_string_lossy()),
        "cwd": std::env::current_dir()
            .ok()
            .map(|path| path.to_string_lossy().into_owned()),
        "homeConfigPath": dirs::home_dir().map(|home| {
            home.join(HOME_CONFIG_RELATIVE)
                .to_string_lossy()
                .into_owned()
        }),
    });
    if status.is_running() {
        if let Some(pid) = state.rpc.pid() {
            payload["pid"] = json!(pid);
        }
    }
    if let Some(uptime) = uptime_ms {
        payload["uptimeMs"] = json!(uptime);
    }
    if let Some(active) = active_requests {
        payload["activeRequests"] = json!(active);
    }
    if let Some(ver) = version {
        payload["version"] = json!(ver);
    }
    let _ = app.emit("proxy://status", payload);
}

/// Re-derive the tray icon, tooltip and status label from the current state,
/// fetching bounded live uptime when running.
async fn refresh_tray(app: &AppHandle, state: &Arc<ProxyState>) {
    let (uptime_ms, active_requests) = if state.status().is_running() && state.rpc.is_attached() {
        match Arc::clone(&state.rpc)
            .call_with_timeout("status.get", json!({}), HEALTH_PROBE_TIMEOUT)
            .await
        {
            Ok(result) => (
                result.get("uptimeMs").and_then(|v| v.as_u64()),
                result.get("activeRequests").and_then(|v| v.as_u64()),
            ),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };
    refresh_tray_snapshot(app, state, uptime_ms, active_requests);
}

async fn start_proxy(app: AppHandle, state: &Arc<ProxyState>) -> Result<(), String> {
    let _guard = state.lifecycle_lock.lock().await;
    spawn_proxy_locked(app, state)
}

/// Spawn the sidecar and pump its stdout into the RPC client (caller holds `lifecycle_lock` or runs during setup).
fn spawn_proxy_locked(app: AppHandle, state: &Arc<ProxyState>) -> Result<(), String> {
    if state.rpc.is_attached() {
        return Err("the proxy is already running".to_string());
    }

    let command = match app.shell().sidecar("model-proxy-v3") {
        Ok(command) => {
            let command = command.args(["--rpc"]).env("PORT", state.port.to_string());
            // Omit the variable entirely when unset: an empty `PROXY_CONFIG_PATH`
            // is falsy and `server.ts:45`'s `||` would silently swap in
            // `./proxy_config.toml`.
            match &state.config_path {
                Some(path) => command.env("PROXY_CONFIG_PATH", path.to_string_lossy().to_string()),
                None => command,
            }
        }
        Err(err) => {
            return Err(fail_start(
                &app,
                state,
                format!("could not locate the sidecar: {err}"),
            ))
        }
    };

    let (mut events, child) = match command.spawn() {
        Ok(spawned) => spawned,
        Err(err) => {
            return Err(fail_start(
                &app,
                state,
                format!("could not start the proxy: {err}"),
            ))
        }
    };

    state.stopping.store(false, Ordering::SeqCst);
    *state.consecutive_health_failures.lock().unwrap() = 0;
    state.rpc.attach(child);
    state.set_status(ProxyStatus::Running);

    // Best-effort: a tray-launched proxy needs a Defender inbound rule to be
    // reachable from other hosts. Adding one needs Administrator, so a failure
    // is reported to the window's LOG and does not stop the start (doc §6).
    match firewall::ensure_inbound_rule() {
        Ok(Some(message)) => log_line(&app, format!("[tray] {message}")),
        Ok(None) => {}
        Err(err) => log_line(&app, format!("[tray] {err}")),
    }

    // Decoupled sink task so the stdout/stderr pipe reader below NEVER blocks
    // on stderr logging or WebView IPC (preventing Windows 4 KB sync pipe freezes).
    let (sink_tx, mut sink_rx) = mpsc::channel::<SidecarSinkEvent>(SIDECAR_SINK_QUEUE_CAPACITY);
    let sink_app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(item) = sink_rx.recv().await {
            match item {
                SidecarSinkEvent::Notification(notification) => {
                    let _ = sink_app.emit("proxy://notification", notification);
                }
                SidecarSinkEvent::StderrLine(line) => {
                    log_line(&sink_app, line);
                }
                SidecarSinkEvent::StreamError(line) => {
                    log_line(&sink_app, line);
                }
            }
        }
    });

    let reader_state = Arc::clone(state);
    let reader_app = app.clone();
    let rpc = Arc::clone(&state.rpc);
    tauri::async_runtime::spawn(async move {
        let mut framer = NdjsonFramer::default();
        while let Some(event) = events.recv().await {
            match event {
                CommandEvent::Stdout(bytes) => {
                    for line in framer.push_bytes(&bytes) {
                        if let Some(notification) = rpc.handle_line(&line) {
                            let _ = sink_tx.try_send(SidecarSinkEvent::Notification(notification));
                        }
                    }
                }
                // stdout is the frame channel, so logs stay on stderr (§3) —
                // and go to the window, where a GUI launch can see them.
                CommandEvent::Stderr(bytes) => {
                    let raw = String::from_utf8_lossy(&bytes);
                    for line in raw.lines() {
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            let _ = sink_tx.try_send(SidecarSinkEvent::StderrLine(format!(
                                "[proxy] {trimmed}"
                            )));
                        }
                    }
                }
                CommandEvent::Error(err) => {
                    let _ = sink_tx.try_send(SidecarSinkEvent::StreamError(format!(
                        "[proxy] stream error: {err}"
                    )));
                }
                CommandEvent::Terminated(payload) => {
                    if let Some(remaining) = framer.flush_remaining() {
                        let _ = rpc.handle_line(&remaining);
                    }
                    log_line(
                        &reader_app,
                        format!(
                            "[tray] the proxy exited (code {:?}, signal {:?})",
                            payload.code, payload.signal
                        ),
                    );
                    rpc.detach();
                    rpc.fail_pending("the proxy exited");
                    *reader_state.proxy_version.lock().unwrap() = None;
                    *reader_state.consecutive_health_failures.lock().unwrap() = 0;
                    let expected = reader_state.stopping.swap(false, Ordering::SeqCst);
                    reader_state.set_status(exit_status(expected, payload.code, payload.signal));
                    refresh_tray_snapshot(&reader_app, &reader_state, None, None);
                    break;
                }
                _ => {}
            }
        }
    });

    // `status.get` only answers once the HTTP socket is bound, so this both
    // fills in the version and confirms the port is live (doc §3). It must run
    // in its own task: the reader above is the only thing pumping stdout, so
    // awaiting a reply from inside it would deadlock.
    let probe_state = Arc::clone(state);
    let probe_rpc = Arc::clone(&state.rpc);
    let probe_app = app.clone();
    tauri::async_runtime::spawn(async move {
        match probe_rpc.call("status.get", json!({})).await {
            Ok(result) => {
                let uptime_ms = result.get("uptimeMs").and_then(|v| v.as_u64());
                let active_requests = result.get("activeRequests").and_then(|v| v.as_u64());
                if let Some(version) = result.get("version").and_then(Value::as_str) {
                    *probe_state.proxy_version.lock().unwrap() = Some(version.to_string());
                }
                *probe_state.consecutive_health_failures.lock().unwrap() = 0;
                refresh_tray_snapshot(&probe_app, &probe_state, uptime_ms, active_requests);
            }
            Err(err) => eprintln!("[tray] status.get failed: {err}"),
        }
    });

    Ok(())
}

/// Check proxy liveness and auto-recover if wedged (or cleanly recycle when idle
/// after an OS wake to flush stale Node/Undici keep-alive TCP sockets).
async fn check_health_and_recover(
    app: &AppHandle,
    state: &Arc<ProxyState>,
    reason: &str,
    recycle_if_idle: bool,
) {
    let should_check = state.status().is_running() || state.rpc.is_attached();
    if !should_check {
        return;
    }

    // Skip if a manual start/stop/restart is already in progress.
    let Ok(lock_probe) = state.lifecycle_lock.try_lock() else {
        return;
    };
    drop(lock_probe);

    match probe_health(state, HEALTH_PROBE_TIMEOUT).await {
        Ok(result) => {
            let uptime_ms = result.get("uptimeMs").and_then(|v| v.as_u64());
            let active_requests = result
                .get("activeRequests")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            if let Some(version) = result.get("version").and_then(Value::as_str) {
                *state.proxy_version.lock().unwrap() = Some(version.to_string());
            }
            *state.consecutive_health_failures.lock().unwrap() = 0;
            if !state.status().is_running() && state.rpc.is_attached() {
                state.set_status(ProxyStatus::Running);
            }

            if recycle_if_idle && active_requests == 0 {
                log_line(
                    app,
                    format!(
                        "[tray] {reason}: recycling idle proxy to flush stale post-wake sockets"
                    ),
                );
                if let Err(err) = restart_proxy(app, state).await {
                    log_line(app, format!("[tray] post-wake recycle failed: {err}"));
                }
            } else {
                if recycle_if_idle {
                    log_line(
                        app,
                        format!(
                            "[tray] {reason}: proxy healthy with {active_requests} active request(s); keeping running"
                        ),
                    );
                }
                refresh_tray_snapshot(app, state, uptime_ms, Some(active_requests));
            }
        }
        Err(err) => {
            let failures = {
                let mut count = state.consecutive_health_failures.lock().unwrap();
                *count = count.saturating_add(1);
                *count
            };
            let msg = format!("the proxy is unresponsive ({err})");
            state.set_status(ProxyStatus::Failed(msg));
            refresh_tray_snapshot(app, state, None, None);

            if recycle_if_idle || failures >= UNHEALTHY_RESTART_THRESHOLD {
                log_line(
                    app,
                    format!(
                        "[tray] {reason}: proxy unresponsive ({err}, failures={failures}); auto-restarting"
                    ),
                );
                if let Err(restart_err) = restart_proxy(app, state).await {
                    log_line(
                        app,
                        format!("[tray] automatic proxy recovery failed: {restart_err}"),
                    );
                }
            } else {
                eprintln!(
                    "[tray] {reason}: health probe failed ({err}, failures={failures}/{UNHEALTHY_RESTART_THRESHOLD})"
                );
            }
        }
    }
}

/// Spawn a lightweight cross-platform OS wake detector and periodic liveness watchdog.
fn spawn_wake_watchdog(app: AppHandle, state: Arc<ProxyState>) {
    tauri::async_runtime::spawn(async move {
        let mut last_wall = SystemTime::now();
        let mut last_mono = Instant::now();
        let mut tick_count: u32 = 0;

        loop {
            tokio::time::sleep(WAKE_WATCHDOG_TICK).await;
            let now_wall = SystemTime::now();
            let now_mono = Instant::now();
            let wall_elapsed = now_wall.duration_since(last_wall).ok();
            let mono_elapsed = now_mono.saturating_duration_since(last_mono);
            last_wall = now_wall;
            last_mono = now_mono;
            tick_count = tick_count.wrapping_add(1);

            if is_wake_jump(wall_elapsed, mono_elapsed) {
                let approx_secs = wall_elapsed
                    .map(|d| d.as_secs())
                    .unwrap_or_else(|| mono_elapsed.as_secs());
                let reason = format!("OS wake detected (sleep gap ~{approx_secs}s)");
                check_health_and_recover(&app, &state, &reason, true).await;
                tick_count = 0;
            } else if tick_count.is_multiple_of(PERIODIC_HEALTH_TICKS) {
                check_health_and_recover(&app, &state, "periodic health check", false).await;
            }
        }
    });
}

/// Send one line to the window's LOG section (doc §5).
fn emit_log(app: &AppHandle, line: &str) {
    let _ = app.emit("proxy://log", json!({ "line": line }));
}

/// Mirror one diagnostic line to the process stderr and to the window's LOG
/// section. A GUI launch shows neither a terminal nor the process stderr, so
/// the event is the only way a user sees why a start failed.
fn log_line(app: &AppHandle, line: impl AsRef<str>) {
    let line = line.as_ref();
    eprintln!("{line}");
    emit_log(app, line);
}

/// Record a failed start and refresh the tray, handing the message back so the
/// caller surfaces it: the window shows it, the menu logs it.
///
/// The message also goes to the LOG section — a spawn failure produces no
/// stderr, so without this the window's log would stay empty on a failed start.
fn fail_start(app: &AppHandle, state: &Arc<ProxyState>, message: String) -> String {
    emit_log(app, &format!("[tray] {message}"));
    state.set_status(ProxyStatus::Failed(message.clone()));
    refresh_tray_snapshot(app, state, None, None);
    message
}

/// Stop the proxy: ask it to shut down (bounded), then make sure it is gone.
async fn stop_proxy(app: &AppHandle, state: &Arc<ProxyState>) {
    let _guard = state.lifecycle_lock.lock().await;
    stop_proxy_locked(app, state).await;
}

async fn stop_proxy_locked(app: &AppHandle, state: &Arc<ProxyState>) {
    if !state.rpc.is_attached() {
        state.set_status(ProxyStatus::Stopped);
        *state.consecutive_health_failures.lock().unwrap() = 0;
        refresh_tray_snapshot(app, state, None, None);
        return;
    }

    // Mark the exit as requested so the reader classifies it `Stopped` rather
    // than a crash (doc §5).
    state.stopping.store(true, Ordering::SeqCst);

    // `shutdown` replies `{ok}` and *then* exits (src/rpc.ts), so a successful
    // reply is not proof it is gone — the kill is the backstop.
    let graceful_ok = match Arc::clone(&state.rpc)
        .call_with_timeout("shutdown", json!({}), RPC_SHUTDOWN_TIMEOUT)
        .await
    {
        Ok(_) => true,
        Err(err) => {
            eprintln!("[tray] shutdown call failed ({err}); killing the child immediately");
            false
        }
    };

    if graceful_ok {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while state.rpc.is_attached() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    if state.rpc.kill() {
        state.rpc.fail_pending("the proxy was stopped");
    }
    *state.proxy_version.lock().unwrap() = None;
    *state.consecutive_health_failures.lock().unwrap() = 0;
    state.set_status(ProxyStatus::Stopped);
    refresh_tray_snapshot(app, state, None, None);
}

async fn restart_proxy(app: &AppHandle, state: &Arc<ProxyState>) -> Result<(), String> {
    let _guard = state.lifecycle_lock.lock().await;
    stop_proxy_locked(app, state).await;
    // The child exits asynchronously, so the port may still be held. Spawning
    // into a held port fails `listen`, so RPC never starts and the child dies
    // (doc §3) — waiting is the difference between a restart and a crash.
    wait_for_port_free(state.port).await;
    spawn_proxy_locked(app.clone(), state)
}

/// Wait, bounded, for the proxy's port to be released after a kill.
///
/// The timeout keeps a socket stuck in TIME_WAIT from hanging the tray forever;
/// if it expires the spawn is attempted anyway and its failure is reported.
async fn wait_for_port_free(port: u16) {
    let deadline = tokio::time::Instant::now() + PORT_FREE_TIMEOUT;
    loop {
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            eprintln!(
                "[tray] port {port} is still busy after {PORT_FREE_TIMEOUT:?}; starting anyway"
            );
            return;
        }
        tokio::time::sleep(PORT_FREE_POLL).await;
    }
}

/// Reload the config from the local file and record whether it worked, so the
/// tray icon can go amber (doc §5).
async fn reload_config_impl(app: &AppHandle, state: &Arc<ProxyState>) {
    let outcome = if state.rpc.is_attached() {
        Arc::clone(&state.rpc)
            .call("config.reload", json!({}))
            .await
            .map(|_| ())
    } else {
        Err(rpc::RpcError::new(
            -32603,
            "the proxy is not running, so there is nothing to reload",
        ))
    };

    let message = outcome.err().map(|err| {
        eprintln!("[tray] config.reload failed: {err}");
        err.to_string()
    });
    *state.reload_error.lock().unwrap() = message;
    refresh_tray(app, state).await;
}

/// Run one of the CLI helpers and hand its stdout to the window.
///
/// The Rust `Command` has no `output()`, so the output is collected from the
/// event stream until `Terminated` (doc §4).
async fn run_export(app: &AppHandle, kind: &str) {
    let flag = match kind {
        "pi" => "--export-pi-models",
        "openclaw" => "--export-openclaw-providers",
        "dsh" => "--export-dsh",
        other => {
            let message = format!("unknown export kind {other:?}");
            eprintln!("[tray] {message}");
            emit_export(app, kind, "", Some(message));
            return;
        }
    };

    let command = match app.shell().sidecar("model-proxy-v3") {
        Ok(command) => {
            let command = command.args([flag]);
            // The export reads the same config as the proxy, so it needs the
            // same `PROXY_CONFIG_PATH`: without it the CLI falls back to the
            // cwd-relative `./proxy_config.toml` and fails under a Finder
            // launch (doc §7). Omit the variable when unset, as in `spawn_proxy`.
            match &state_of(app).config_path {
                Some(path) => command.env("PROXY_CONFIG_PATH", path.to_string_lossy().to_string()),
                None => command,
            }
        }
        Err(err) => {
            let message = format!("could not locate the sidecar: {err}");
            eprintln!("[tray] {message}");
            emit_export(app, kind, "", Some(message));
            return;
        }
    };

    let (mut events, child) = match command.spawn() {
        Ok(spawned) => spawned,
        Err(err) => {
            let message = format!("could not run the export: {err}");
            eprintln!("[tray] {message}");
            emit_export(app, kind, "", Some(message));
            return;
        }
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut code = None;
    let mut terminated = false;
    while let Some(event) = events.recv().await {
        match event {
            // The shell plugin reads line-by-line and keeps the terminator, so
            // each chunk already ends in `\n` — adding another would double the
            // spacing. Only terminate the final partial line (EOF, no newline).
            CommandEvent::Stdout(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                stdout.push_str(&text);
                if !text.ends_with('\n') {
                    stdout.push('\n');
                }
            }
            CommandEvent::Stderr(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                stderr.push_str(&text);
                if !text.ends_with('\n') {
                    stderr.push('\n');
                }
            }
            CommandEvent::Error(err) => stderr.push_str(&format!("{err}\n")),
            CommandEvent::Terminated(payload) => {
                code = payload.code;
                terminated = true;
                break;
            }
            _ => {}
        }
    }

    // Fail loud: anything but a clean exit means the printed block is not
    // trustworthy, so the window gets the error instead of a silent success.
    let error = if !terminated {
        let _ = child.kill();
        Some(format!("the export did not terminate: {}", stderr.trim()))
    } else if code != Some(0) {
        Some(format!(
            "the export exited with code {code:?}: {}",
            stderr.trim()
        ))
    } else {
        None
    };
    if let Some(err) = &error {
        eprintln!("[tray] {err}");
    }
    emit_export(app, kind, stdout.trim_end(), error);
}

fn emit_export(app: &AppHandle, kind: &str, output: &str, error: Option<String>) {
    let _ = app.emit(
        "proxy://export",
        json!({ "kind": kind, "output": output, "error": error }),
    );
}

fn open_dashboard_impl(app: &AppHandle, state: &Arc<ProxyState>) -> Result<(), String> {
    let url = format!("http://127.0.0.1:{}/dashboard", state.port);
    app.opener()
        .open_url(url.clone(), None::<&str>)
        .map_err(|err| format!("could not open {url}: {err}"))
}

fn on_menu_event(app: &AppHandle, event: MenuEvent) {
    let id = event.id().as_ref().to_string();
    let app = app.clone();
    let state = state_of(&app);

    tauri::async_runtime::spawn(async move {
        match id.as_str() {
            "toggle" => {
                if state.status().is_running() || state.rpc.is_attached() {
                    stop_proxy(&app, &state).await;
                } else if let Err(err) = start_proxy(app.clone(), &state).await {
                    eprintln!("[tray] {err}");
                }
            }
            "restart" => {
                if let Err(err) = restart_proxy(&app, &state).await {
                    eprintln!("[tray] {err}");
                }
            }
            "reload_config" => reload_config_impl(&app, &state).await,
            "open_dashboard" => {
                if let Err(err) = open_dashboard_impl(&app, &state) {
                    eprintln!("[tray] {err}");
                }
            }
            "export_pi" => run_export(&app, "pi").await,
            "export_openclaw" => run_export(&app, "openclaw").await,
            "export_dsh" => run_export(&app, "dsh").await,
            "quit" => {
                stop_proxy(&app, &state).await;
                app.exit(0);
            }
            other => eprintln!("[tray] unhandled menu id {other:?}"),
        }
    });
}

/// Left click opens the window; the menu is on right click (doc §5).
fn on_tray_icon_event(tray: &TrayIcon, event: TrayIconEvent) {
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        show_window(tray.app_handle());
    }
}

fn show_window(app: &AppHandle) {
    match app.get_webview_window("main") {
        Some(window) => {
            let _ = window.show();
            let _ = window.set_focus();
        }
        None => eprintln!("[tray] no window labelled \"main\""),
    }
}

/// Closing the window hides it; only Quit stops the proxy (doc §5).
fn hide_on_close(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        eprintln!("[tray] no window labelled \"main\" to hook");
        return;
    };
    let window_to_hide = window.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = window_to_hide.hide();
        }
    });
}

/// Current status for the window.
///
/// Falls back to a stopped-shaped answer when the child is down, so the UI never
/// has to special-case an RPC failure. The resolved config path and any reload
/// error ride along because the window shows both.
#[tauri::command]
async fn proxy_status(app: AppHandle) -> Result<Value, String> {
    let state = state_of(&app);

    let mut payload = if state.rpc.is_attached() {
        match probe_health(&state, HEALTH_PROBE_TIMEOUT).await {
            Ok(result) => result,
            Err(err) => json!({ "running": false, "error": err }),
        }
    } else {
        match state.status() {
            ProxyStatus::Failed(err) => json!({ "running": false, "error": err }),
            _ => json!({ "running": false }),
        }
    };

    let Some(object) = payload.as_object_mut() else {
        return Err(format!("status.get returned a non-object: {payload}"));
    };
    object.insert("port".into(), json!(state.port));
    object.insert(
        "configPath".into(),
        json!(state
            .config_path
            .as_ref()
            .map(|path| path.to_string_lossy())),
    );
    // Where the proxy's own resolver looks when no path was handed to it (doc
    // §7): the working directory it inherits, then the home path. The window
    // shows both when `configPath` is null, so a user with no config knows
    // where to drop one.
    object.insert(
        "cwd".into(),
        json!(std::env::current_dir()
            .ok()
            .map(|path| path.to_string_lossy().into_owned())),
    );
    object.insert(
        "homeConfigPath".into(),
        json!(dirs::home_dir().map(|home| home
            .join(HOME_CONFIG_RELATIVE)
            .to_string_lossy()
            .into_owned())),
    );
    object.insert(
        "reloadError".into(),
        json!(state.reload_error.lock().unwrap().clone()),
    );
    Ok(payload)
}

#[tauri::command]
async fn proxy_start(app: AppHandle) -> Result<(), String> {
    let state = state_of(&app);
    start_proxy(app, &state).await
}

#[tauri::command]
async fn proxy_stop(app: AppHandle) -> Result<(), String> {
    let state = state_of(&app);
    stop_proxy(&app, &state).await;
    Ok(())
}

#[tauri::command]
async fn proxy_restart(app: AppHandle) -> Result<(), String> {
    let state = state_of(&app);
    restart_proxy(&app, &state).await
}

#[tauri::command]
async fn proxy_check_health(
    app: AppHandle,
    reason: Option<String>,
    recycle_if_idle: Option<bool>,
) -> Result<(), String> {
    let state = state_of(&app);
    let label = reason.unwrap_or_else(|| "client resume health check".to_string());
    check_health_and_recover(&app, &state, &label, recycle_if_idle.unwrap_or(false)).await;
    Ok(())
}

/// Thin pass-through so the window can reach the rest of the doc §3 surface
/// (`models.list`, `config.get`, `stats.*`, `quota.get`, …) without a command
/// per method.
#[tauri::command]
async fn rpc_call(app: AppHandle, method: String, params: Option<Value>) -> Result<Value, String> {
    let state = state_of(&app);
    Arc::clone(&state.rpc)
        .call(method, params.unwrap_or_else(|| json!({})))
        .await
        .map_err(|err| err.to_string())
}

/// Same action as the tray's "Reload Config", so the window's button drives the
/// amber icon too instead of being a second, divergent implementation.
#[tauri::command]
async fn reload_config(app: AppHandle) -> Result<(), String> {
    let state = state_of(&app);
    reload_config_impl(&app, &state).await;
    Ok(())
}

#[tauri::command]
async fn export_provider(app: AppHandle, kind: String) -> Result<(), String> {
    run_export(&app, &kind).await;
    Ok(())
}

#[tauri::command]
fn open_dashboard(app: AppHandle) -> Result<(), String> {
    let state = state_of(&app);
    open_dashboard_impl(&app, &state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requested_stop_is_stopped() {
        // A stop we asked for is never a failure, whatever the exit looked like.
        assert_eq!(exit_status(true, None, Some(9)), ProxyStatus::Stopped);
        assert_eq!(exit_status(true, Some(0), None), ProxyStatus::Stopped);
    }

    #[test]
    fn clean_spontaneous_exit_is_stopped() {
        assert_eq!(exit_status(false, Some(0), None), ProxyStatus::Stopped);
    }

    #[test]
    fn unexpected_exit_is_failed() {
        match exit_status(false, Some(1), None) {
            ProxyStatus::Failed(message) => assert!(message.contains("Some(1)"), "{message}"),
            other => panic!("expected Failed, got {other:?}"),
        }
        // Killed by a signal: no exit code, so the signal must carry the reason.
        match exit_status(false, None, Some(9)) {
            ProxyStatus::Failed(message) => assert!(message.contains("Some(9)"), "{message}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn wake_jump_detection_covers_macos_windows_and_normal_ticks() {
        assert!(!is_wake_jump(
            Some(Duration::from_secs(5)),
            Duration::from_secs(5)
        ));
        assert!(!is_wake_jump(
            Some(Duration::from_secs(14)),
            Duration::from_secs(5)
        ));
        // macOS sleep/wake: wall clock jumps while monotonic stays ~5s
        assert!(is_wake_jump(
            Some(Duration::from_secs(60)),
            Duration::from_secs(5)
        ));
        // Windows sleep/wake: both wall clock and monotonic clock jump
        assert!(is_wake_jump(
            Some(Duration::from_secs(45)),
            Duration::from_secs(45)
        ));
        // NTP wall-clock rollback with normal tick: no false wake
        assert!(!is_wake_jump(None, Duration::from_secs(5)));
        // Wall-clock rollback with large monotonic jump: still detected
        assert!(is_wake_jump(None, Duration::from_secs(20)));
    }
}
