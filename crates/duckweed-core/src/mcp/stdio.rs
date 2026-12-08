//! stdio transport: a child process speaking newline-delimited JSON-RPC.
//!
//! One reader task owns the child's stdout and resolves pending requests by
//! id, so several requests may be in flight. Notifications are consumed here;
//! `notifications/tools/list_changed` only raises a flag the hub polls, which
//! keeps the reader free of callbacks into the UI.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio as ProcessStdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};

use super::protocol::{self, Incoming, RpcError};

/// How much of the child's stderr is kept for error messages.
const STDERR_TAIL_CHARS: usize = 2_000;
/// Grace period between closing stdin and killing the process.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(300);

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>>>;

/// A running MCP server process.
pub(crate) struct StdioTransport {
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    pending: Pending,
    next_id: AtomicU64,
    child: Arc<AsyncMutex<Option<Child>>>,
    stderr_tail: Arc<Mutex<String>>,
    tools_changed: Arc<AtomicBool>,
}

impl StdioTransport {
    /// Start the server and its reader tasks.
    pub(crate) fn spawn(
        command: &str,
        args: &[String],
        env: &std::collections::BTreeMap<String, String>,
        cwd: Option<&str>,
        workspace: &Path,
    ) -> Result<Self, String> {
        let mut builder = Command::new(command);
        builder
            .args(args)
            .stdin(ProcessStdio::piped())
            .stdout(ProcessStdio::piped())
            .stderr(ProcessStdio::piped())
            .kill_on_drop(true);
        for (name, value) in env {
            builder.env(name, value);
        }
        // The server often needs to know which project it is serving.
        builder.env("DUCKWEED_WORKSPACE", workspace);
        match cwd {
            Some(dir) => builder.current_dir(dir),
            None => builder.current_dir(workspace),
        };
        // Own process group, so shutdown can take down `npx`/`uvx` wrappers
        // together with the server they spawned.
        #[cfg(unix)]
        builder.process_group(0);

        let mut child = builder
            .spawn()
            .map_err(|error| format!("启动 {command} 失败：{error}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "无法取得子进程的标准输入".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "无法取得子进程的标准输出".to_string())?;
        let stderr = child.stderr.take();

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let stdin = Arc::new(AsyncMutex::new(Some(stdin)));
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let tools_changed = Arc::new(AtomicBool::new(false));

        tokio::spawn(read_stdout(
            stdout,
            pending.clone(),
            stdin.clone(),
            tools_changed.clone(),
        ));
        if let Some(stderr) = stderr {
            tokio::spawn(read_stderr(stderr, stderr_tail.clone()));
        }

        Ok(Self {
            stdin,
            pending,
            next_id: AtomicU64::new(1),
            child: Arc::new(AsyncMutex::new(Some(child))),
            stderr_tail,
            tools_changed,
        })
    }

    /// Send one request and wait for its answer.
    pub(crate) async fn send(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, answer) = oneshot::channel();
        self.pending
            .lock()
            .map_err(|_| "stdio 请求表不可用".to_string())?
            .insert(id, reply);
        let line = serde_json::to_string(&protocol::request(id, method, params))
            .map_err(|error| format!("序列化请求失败：{error}"))?;
        if let Err(error) = self.write_line(&line).await {
            self.forget(id);
            return Err(error);
        }
        match tokio::time::timeout(timeout, answer).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(error.to_string()),
            // The reader task dropped the sender: the process is gone.
            Ok(Err(_)) => Err(format!("服务器进程已退出{}", self.stderr_note())),
            Err(_) => {
                self.forget(id);
                Err(format!(
                    "{method} 超时（{} 秒）{}",
                    timeout.as_secs(),
                    self.stderr_note()
                ))
            }
        }
    }

    /// Send a notification; nothing is awaited.
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let line = serde_json::to_string(&protocol::notification(method, params))
            .map_err(|error| format!("序列化通知失败：{error}"))?;
        self.write_line(&line).await
    }

    /// Whether the server announced a changed tool list since the last call.
    pub(crate) fn take_tools_changed(&self) -> bool {
        self.tools_changed.swap(false, Ordering::Relaxed)
    }

    /// Close stdin, give the server a moment, then kill its process group.
    pub(crate) async fn shutdown(&self) {
        {
            let mut stdin = self.stdin.lock().await;
            *stdin = None;
        }
        let mut guard = self.child.lock().await;
        let Some(mut child) = guard.take() else {
            return;
        };
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                _ => break,
            }
        }
        #[cfg(unix)]
        if let Some(pid) = child.id() {
            kill_process_group(pid).await;
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    async fn write_line(&self, line: &str) -> Result<(), String> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "stdio 连接已关闭".to_string())?;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| format!("写入子进程失败：{error}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|error| format!("写入子进程失败：{error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("刷新子进程输入失败：{error}"))
    }

    fn forget(&self, id: u64) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&id);
        }
    }

    /// Last lines the server wrote to stderr, for a failure message.
    fn stderr_note(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .map(|tail| tail.trim().to_string())
            .unwrap_or_default();
        if tail.is_empty() {
            String::new()
        } else {
            format!("；stderr：{tail}")
        }
    }
}

async fn read_stdout(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    stdin: Arc<AsyncMutex<Option<ChildStdin>>>,
    tools_changed: Arc<AtomicBool>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        // Servers sometimes log to stdout; anything that is not JSON is noise.
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match protocol::classify(&message) {
            Incoming::Response { id, outcome } => {
                let reply = pending.lock().ok().and_then(|mut map| map.remove(&id));
                if let Some(reply) = reply {
                    let _ = reply.send(outcome);
                }
            }
            Incoming::Notification { method } => {
                if method == "notifications/tools/list_changed" {
                    tools_changed.store(true, Ordering::Relaxed);
                }
            }
            Incoming::ServerRequest { id, method } => {
                // Decline politely: a server waiting for an answer must not hang.
                let answer = protocol::method_not_found(&id, &method);
                if let Ok(line) = serde_json::to_string(&answer) {
                    let mut guard = stdin.lock().await;
                    if let Some(stdin) = guard.as_mut() {
                        let _ = stdin.write_all(line.as_bytes()).await;
                        let _ = stdin.write_all(b"\n").await;
                        let _ = stdin.flush().await;
                    }
                }
            }
            Incoming::Other => {}
        }
    }
    // End of output: nothing will answer the requests still waiting.
    if let Ok(mut map) = pending.lock() {
        for (_, reply) in map.drain() {
            let _ = reply.send(Err(RpcError {
                code: -32_000,
                message: "服务器进程已退出".to_string(),
            }));
        }
    }
}

async fn read_stderr(stderr: tokio::process::ChildStderr, tail: Arc<Mutex<String>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(mut buffer) = tail.lock() else {
            continue;
        };
        buffer.push_str(&line);
        buffer.push('\n');
        let overflow = buffer.chars().count().saturating_sub(STDERR_TAIL_CHARS);
        if overflow > 0 {
            *buffer = buffer.chars().skip(overflow).collect();
        }
    }
}

/// Kill everything the server started, not just the process we spawned.
#[cfg(unix)]
async fn kill_process_group(pid: u32) {
    for program in ["/bin/kill", "kill"] {
        let killed = Command::new(program)
            .arg("-KILL")
            .arg("--")
            .arg(format!("-{pid}"))
            .stdout(ProcessStdio::null())
            .stderr(ProcessStdio::null())
            .status()
            .await
            .is_ok_and(|status| status.success());
        if killed {
            return;
        }
    }
}
