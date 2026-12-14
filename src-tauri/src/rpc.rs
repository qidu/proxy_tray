//! JSON-RPC 2.0 client for the proxy's `--rpc` control channel.
//!
//! The Rust half of `model_proxy_v3/src/rpc.ts`: one JSON object per line out on
//! the child's stdin, responses and notifications back on its stdout. Requests
//! are correlated by a monotonically increasing integer `id`; a frame carrying
//! `method` and no `id` is a notification. See docs/design_tauri_tray.md §3.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tauri_plugin_shell::process::CommandChild;
use tokio::sync::{mpsc, oneshot};

/// JSON-RPC's reserved "internal error" code. Also used for transport failures,
/// which have no server-side code of their own.
const INTERNAL_ERROR: i64 = -32603;

/// Default bounded RPC timeout for control methods (`status.get`, `models.list`, `config.*`, etc.).
pub const RPC_DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
/// Bounded timeout for `model.test`, which performs a live upstream LLM call.
pub const RPC_MODEL_TEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Bounded timeout for graceful RPC `shutdown`.
pub const RPC_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// Bounded queue depth for the dedicated stdin writer thread.
const STDIN_WRITER_QUEUE_CAPACITY: usize = 32;

/// A JSON-RPC error: either one the proxy reported, or a transport failure.
#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}

/// Stateful line framer for NDJSON streams that may split or coalesce lines across chunks.
#[derive(Default)]
pub struct NdjsonFramer {
    buffer: String,
}

impl NdjsonFramer {
    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<String> {
        let chunk = String::from_utf8_lossy(bytes);
        self.buffer.push_str(&chunk);
        let mut lines = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let line = self.buffer[..pos].trim_end_matches('\r').to_string();
            self.buffer.drain(..=pos);
            if !line.trim().is_empty() {
                lines.push(line);
            }
        }
        // Tauri's shell plugin may deliver one complete line per CommandEvent::Stdout
        // chunk without a trailing newline. Flush when buffer holds a complete JSON object.
        let trimmed = self.buffer.trim();
        if !trimmed.is_empty() && serde_json::from_str::<Value>(trimmed).is_ok() {
            lines.push(trimmed.to_string());
            self.buffer.clear();
        }
        lines
    }

    pub fn flush_remaining(&mut self) -> Option<String> {
        let remaining = self.buffer.trim().to_string();
        self.buffer.clear();
        if remaining.is_empty() {
            None
        } else {
            Some(remaining)
        }
    }
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>;

enum WriterCmd {
    Write {
        payload: Vec<u8>,
        done: oneshot::Sender<Result<(), String>>,
    },
    Kill,
}

struct AttachedChild {
    pid: u32,
    tx: mpsc::Sender<WriterCmd>,
    dropped: Arc<AtomicBool>,
}

/// Force-terminate a hung child process by PID when its stdin writer thread is
/// blocked inside the OS kernel on a full pipe buffer (e.g. Windows 4 KB pipe).
#[cfg(unix)]
fn force_kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    unsafe {
        let _ = kill(pid as i32, SIGKILL);
    }
}

#[cfg(windows)]
fn force_kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    type Handle = *mut std::ffi::c_void;
    const PROCESS_TERMINATE: u32 = 0x0001;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn force_kill_pid(_pid: u32) {}

fn default_timeout_for_method(method: &str) -> Duration {
    match method {
        "model.test" => RPC_MODEL_TEST_TIMEOUT,
        "shutdown" => RPC_SHUTDOWN_TIMEOUT,
        _ => RPC_DEFAULT_TIMEOUT,
    }
}

/// The client side of the control channel, shared by the tray, the window
/// commands and the stdout reader.
///
/// Child `stdin` writes run on a dedicated OS writer thread so a wedged child
/// process with a full pipe buffer can never stall Tokio workers or deadlock
/// `kill()`, `is_attached()`, `proxy_status`, or quit.
#[derive(Default)]
pub struct RpcClient {
    attached: Mutex<Option<AttachedChild>>,
    attached_pid: AtomicU32,
    next_id: AtomicU64,
    pending: Mutex<Pending>,
}

impl RpcClient {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Take ownership of a freshly spawned child on a dedicated stdin writer thread.
    pub fn attach(&self, mut child: CommandChild) {
        let pid = child.pid();
        let (tx, mut rx) = mpsc::channel::<WriterCmd>(STDIN_WRITER_QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_writer = Arc::clone(&dropped);

        let _ = std::thread::Builder::new()
            .name("proxy-tray-stdin-writer".to_string())
            .spawn(move || {
                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        WriterCmd::Write { payload, done } => {
                            let res = child
                                .write(&payload)
                                .map_err(|err| format!("write to the proxy failed: {err}"));
                            let _ = done.send(res);
                        }
                        WriterCmd::Kill => {
                            if let Err(err) = child.kill() {
                                eprintln!("[tray] could not kill the proxy: {err}");
                            }
                            dropped_writer.store(true, Ordering::Release);
                            return;
                        }
                    }
                }
                // Channel closed: drop CommandChild to close stdin (triggers EOF shutdown).
                drop(child);
                dropped_writer.store(true, Ordering::Release);
            });

        let previous = {
            let mut guard = self.attached.lock().unwrap();
            let prev = guard.replace(AttachedChild { pid, tx, dropped });
            self.attached_pid.store(pid, Ordering::Release);
            prev
        };
        if let Some(old) = previous {
            let _ = old.tx.try_send(WriterCmd::Kill);
        }
    }

    pub fn is_attached(&self) -> bool {
        self.attached_pid.load(Ordering::Acquire) != 0
    }

    pub fn pid(&self) -> Option<u32> {
        let pid = self.attached_pid.load(Ordering::Acquire);
        if pid == 0 {
            None
        } else {
            Some(pid)
        }
    }

    /// Detach the child without killing it — used once it has already exited.
    pub fn detach(&self) -> bool {
        let prev_pid = self.attached_pid.swap(0, Ordering::AcqRel);
        let taken = self.attached.lock().unwrap().take();
        prev_pid != 0 || taken.is_some()
    }

    /// Kill the child. Returns false when there was none to kill.
    ///
    /// Falls back to an OS PID kill if the stdin writer thread is blocked in
    /// the kernel on a full pipe buffer.
    pub fn kill(&self) -> bool {
        let pid = self.attached_pid.swap(0, Ordering::AcqRel);
        let taken = self.attached.lock().unwrap().take();
        if let Some(handle) = taken {
            let _ = handle.tx.try_send(WriterCmd::Kill);
            drop(handle.tx);
            for _ in 0..10 {
                if handle.dropped.load(Ordering::Acquire) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !handle.dropped.load(Ordering::Acquire) && handle.pid != 0 {
                eprintln!(
                    "[tray] stdin writer was blocked during kill; force-killing pid {}",
                    handle.pid
                );
                force_kill_pid(handle.pid);
            }
            true
        } else if pid != 0 {
            force_kill_pid(pid);
            true
        } else {
            false
        }
    }

    /// Send one request and await its reply with a method-appropriate timeout.
    ///
    /// Takes `self: Arc<Self>` so callers get an owned, `'static` future — what
    /// `#[tauri::command] async fn` and `async_runtime::spawn` require.
    pub async fn call(
        self: Arc<Self>,
        method: impl Into<String>,
        params: Value,
    ) -> Result<Value, RpcError> {
        let method = method.into();
        let timeout = default_timeout_for_method(&method);
        self.call_with_timeout(method, params, timeout).await
    }

    /// Send one request and await both stdin write completion and reply within `timeout`.
    pub async fn call_with_timeout(
        self: Arc<Self>,
        method: impl Into<String>,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let method = method.into();
        let tx = {
            let guard = self.attached.lock().unwrap();
            guard.as_ref().map(|child| child.tx.clone())
        };
        let Some(tx) = tx else {
            return Err(RpcError::new(INTERNAL_ERROR, "the proxy is not running"));
        };

        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);

        let frame = json!({ "jsonrpc": "2.0", "method": method, "params": params, "id": id });
        let payload = format!("{frame}\n").into_bytes();
        let (write_tx, write_rx) = oneshot::channel();

        let call_fut = async {
            tx.send(WriterCmd::Write {
                payload,
                done: write_tx,
            })
            .await
            .map_err(|_| RpcError::new(INTERNAL_ERROR, "the proxy stdin channel closed"))?;

            match write_rx.await {
                Ok(Ok(())) => {}
                Ok(Err(msg)) => return Err(RpcError::new(INTERNAL_ERROR, msg)),
                Err(_) => {
                    return Err(RpcError::new(
                        INTERNAL_ERROR,
                        "the proxy writer exited before completing write",
                    ))
                }
            }

            match receiver.await {
                Ok(reply) => reply,
                // The sender is dropped without sending only when the child is gone
                // (`fail_pending`, or a detached child), so this is an exit.
                Err(_) => Err(RpcError::new(
                    INTERNAL_ERROR,
                    "the proxy exited before replying",
                )),
            }
        };

        match tokio::time::timeout(timeout, call_fut).await {
            Ok(outcome) => {
                if outcome.is_err() {
                    self.pending.lock().unwrap().remove(&id);
                }
                outcome
            }
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(RpcError::new(
                    INTERNAL_ERROR,
                    format!(
                        "RPC request '{method}' timed out after {}s",
                        timeout.as_secs()
                    ),
                ))
            }
        }
    }

    /// Feed one stdout line. A reply resolves its waiting `call`; a notification
    /// (a `method` with no `id`) is handed back to the caller to forward.
    ///
    /// Nothing is dropped silently: a frame matching no in-flight request is
    /// reported on stderr rather than discarded.
    pub fn handle_line(&self, line: &str) -> Option<Value> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }

        let message: Value = match serde_json::from_str(trimmed) {
            Ok(message) => message,
            Err(err) => {
                eprintln!("[proxy] unparseable stdout line ({err}): {trimmed}");
                return None;
            }
        };

        if message.get("method").is_some() && message.get("id").is_none() {
            return Some(message);
        }

        let Some(id) = message.get("id").and_then(Value::as_u64) else {
            // A parse error or invalid request is answered with `"id": null`
            // (doc §3), so there is no pending call to resolve — surface it.
            eprintln!("[proxy] unsolicited frame: {message}");
            return None;
        };

        let Some(sender) = self.pending.lock().unwrap().remove(&id) else {
            eprintln!("[proxy] reply for unknown request id {id}: {message}");
            return None;
        };

        let outcome = match message.get("error") {
            Some(error) => Err(RpcError::new(
                error
                    .get("code")
                    .and_then(Value::as_i64)
                    .unwrap_or(INTERNAL_ERROR),
                error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the proxy returned an error")
                    .to_string(),
            )),
            None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
        };
        let _ = sender.send(outcome);
        None
    }

    /// Fail every in-flight request: the child is gone, so no reply can arrive.
    pub fn fail_pending(&self, reason: &str) {
        let in_flight: Vec<_> = self.pending.lock().unwrap().drain().collect();
        for (_, sender) in in_flight {
            let _ = sender.send(Err(RpcError::new(INTERNAL_ERROR, reason)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ndjson_framer_handles_split_coalesced_and_unterminated_lines() {
        let mut framer = NdjsonFramer::default();
        assert!(framer.push_bytes(br#"{"jsonrpc":"2.0","id":1,"#).is_empty());
        let batch = framer.push_bytes(
            b"\"result\":{\"ok\":true}}\n{\"jsonrpc\":\"2.0\",\"method\":\"stats.tick\",\"params\":{}}\n",
        );
        assert_eq!(batch.len(), 2);

        // Single complete JSON line without trailing newline (Tauri shell chunk mode)
        let single = framer.push_bytes(br#"{"jsonrpc":"2.0","id":2,"result":{"ok":true}}"#);
        assert_eq!(single.len(), 1);
    }

    #[test]
    fn default_timeouts_match_method_roles() {
        assert_eq!(
            default_timeout_for_method("model.test"),
            RPC_MODEL_TEST_TIMEOUT
        );
        assert_eq!(default_timeout_for_method("shutdown"), RPC_SHUTDOWN_TIMEOUT);
        assert_eq!(
            default_timeout_for_method("status.get"),
            RPC_DEFAULT_TIMEOUT
        );
    }

    #[test]
    fn stalled_writer_times_out_and_kills_without_deadlock() {
        tauri::async_runtime::block_on(async {
            let client = RpcClient::new();
            let (tx, _rx_held_unread) = mpsc::channel::<WriterCmd>(1);
            let dropped = Arc::new(AtomicBool::new(true));
            {
                let mut guard = client.attached.lock().unwrap();
                *guard = Some(AttachedChild {
                    pid: 0,
                    tx,
                    dropped,
                });
                client.attached_pid.store(999_999, Ordering::Release);
            }
            assert!(client.is_attached());

            let err = Arc::clone(&client)
                .call_with_timeout("status.get", json!({}), Duration::from_millis(80))
                .await
                .expect_err("stalled writer must time out instead of hanging forever");
            assert!(err.message.contains("timed out"));

            let err2 = Arc::clone(&client)
                .call_with_timeout("status.get", json!({}), Duration::from_millis(80))
                .await
                .expect_err("full writer channel must time out cleanly");
            assert!(err2.message.contains("timed out"));

            assert!(client.kill());
            assert!(!client.is_attached());
            let err3 = Arc::clone(&client)
                .call_with_timeout("status.get", json!({}), Duration::from_millis(80))
                .await
                .expect_err("detached client should fail fast");
            assert!(err3.message.contains("not running"));
        });
    }
}
