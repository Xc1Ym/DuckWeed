//! Long-running processes the model can come back to: background shell
//! commands and interactive PTY sessions.
//!
//! Both survive a tool call, a failed run and the next user turn: the model
//! starts one, keeps working, then polls it. This mirrors the background-job
//! and interactive-exec tools of the other harnesses (Claude Code's
//! `BashOutput`/`KillShell`, Codex's `unified_exec`, DSH's `job_output`).
//!
//! Design notes:
//! - Output is accumulated in a bounded buffer with a byte cursor, so repeated
//!   reads return only new text. When the buffer overflows, the oldest bytes are
//!   dropped and the next read says so instead of pretending nothing was lost.
//! - A background command owns its process group; stopping a task kills the
//!   whole tree, not only the shell.
//! - Interactive sessions are backed by `script(1)`, which allocates a real
//!   pseudo-terminal. No extra crate is needed and the child sees a tty, which
//!   is what interactive tools (ssh, msfconsole, REPLs) require.
//! - Windows has no portable PTY without a new dependency, so `shell_*` reports
//!   that clearly instead of pretending to work; background commands do work.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;

use crate::tools::MAX_OUTPUT;

/// Applications allowed to run at the same time (both kinds together).
const MAX_ENTRIES: usize = 24;
/// Interactive sessions allowed at the same time.
const MAX_SHELLS: usize = 8;
/// Same limit, exposed for the tool description.
pub(crate) const MAX_SHELLS_TOOL: usize = MAX_SHELLS;
/// Bytes kept per entry before the oldest output is dropped.
const MAX_BUFFER_BYTES: usize = 512 * 1024;
/// Default wait when `task_output`/`shell_read` does not ask for one.
const DEFAULT_WAIT_SECS: u64 = 0;
/// Ceiling for one `wait_secs` request.
const MAX_WAIT_SECS: u64 = 120;
/// Longest text accepted by one `shell_send`.
const MAX_SEND_BYTES: usize = 64 * 1024;

/// How a process ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RunStatus {
    Running,
    Exited(Option<i32>),
    Killed,
    Failed(String),
}

impl RunStatus {
    pub(crate) fn done(&self) -> bool {
        !matches!(self, Self::Running)
    }

    fn label(&self) -> String {
        match self {
            Self::Running => "运行中".to_string(),
            Self::Exited(Some(code)) => format!("已退出（exit_code={code}）"),
            Self::Exited(None) => "已退出（无退出码）".to_string(),
            Self::Killed => "已终止".to_string(),
            Self::Failed(reason) => format!("启动失败：{reason}"),
        }
    }
}

/// Bounded text buffer shared by the reader tasks and the tool handlers.
#[derive(Default)]
struct Output {
    text: String,
    /// Bytes ever appended, used as the read cursor's unit.
    total: u64,
    /// Bytes dropped from the front because of the cap.
    dropped: u64,
}

impl Output {
    fn append(&mut self, bytes: &[u8]) {
        let chunk = String::from_utf8_lossy(bytes);
        self.text.push_str(&chunk);
        self.total += chunk.len() as u64;
        while self.text.len() > MAX_BUFFER_BYTES {
            let excess = self.text.len() - MAX_BUFFER_BYTES;
            let mut cut = excess;
            while cut < self.text.len() && !self.text.is_char_boundary(cut) {
                cut += 1;
            }
            self.text.drain(..cut);
            self.dropped += cut as u64;
        }
    }

    /// Text appended after `cursor`, plus how many bytes were lost before it.
    fn since(&self, cursor: u64) -> (String, u64) {
        let first_available = self.total - self.text.len() as u64;
        let start = cursor.max(first_available);
        let lost = start.saturating_sub(cursor);
        let offset = (start - first_available) as usize;
        (self.text[offset..].to_string(), lost)
    }
}

/// One background command.
struct TaskEntry {
    id: String,
    command: String,
    started: Instant,
    pid: Option<u32>,
    output: Arc<Mutex<Output>>,
    status: Arc<Mutex<RunStatus>>,
    notify: Arc<Notify>,
    cursor: u64,
}

/// One interactive terminal session.
struct ShellEntry {
    id: String,
    command: String,
    started: Instant,
    pid: Option<u32>,
    output: Arc<Mutex<Output>>,
    status: Arc<Mutex<RunStatus>>,
    notify: Arc<Notify>,
    stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    cursor: u64,
}

#[derive(Default)]
struct State {
    tasks: BTreeMap<String, TaskEntry>,
    shells: BTreeMap<String, ShellEntry>,
    next_task: u64,
    next_shell: u64,
}

/// Kind of a row in the `/tasks` panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskPanelKind {
    Task,
    Shell,
}

/// One row of the `/tasks` panel.
#[derive(Clone, Debug)]
pub struct TaskPanelRow {
    pub kind: TaskPanelKind,
    pub id: String,
    pub running: bool,
    pub label: String,
    pub hint: String,
}

/// All background processes of this session.
#[derive(Default)]
pub struct TaskManager {
    state: Mutex<State>,
}

impl std::fmt::Debug for TaskManager {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock();
        formatter
            .debug_struct("TaskManager")
            .field("tasks", &state.tasks.len())
            .field("shells", &state.shells.len())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl TaskManager {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Running entries (background commands plus interactive sessions).
    pub(crate) fn running(&self) -> (usize, usize) {
        let state = self.lock();
        let tasks = state
            .tasks
            .values()
            .filter(|entry| !lock(&entry.status).done())
            .count();
        let shells = state
            .shells
            .values()
            .filter(|entry| !lock(&entry.status).done())
            .count();
        (tasks, shells)
    }

    /// Start a shell command in the background and return its task id.
    pub(crate) async fn start_background(
        self: &Arc<Self>,
        command: &str,
        label: Option<&str>,
    ) -> Result<String, String> {
        let command = command.trim();
        if command.is_empty() {
            return Err("命令不能为空".to_string());
        }
        if let Some(reason) = crate::tools::guard::bash_catastrophic(command) {
            return Err(reason);
        }
        let id = {
            let mut state = self.lock();
            if state.tasks.len() + state.shells.len() >= MAX_ENTRIES {
                return Err(format!(
                    "同时运行的后台进程已达上限 {MAX_ENTRIES} 个，请先用 task_stop 结束不用的任务"
                ));
            }
            state.next_task += 1;
            format!("t{}", state.next_task)
        };
        let label = label.map(str::trim).filter(|text| !text.is_empty());
        let shown = match label {
            Some(label) => format!("[{}] {command}", crate::tools::clip_text(label, 60)),
            None => command.to_string(),
        };
        let output = Arc::new(Mutex::new(Output::default()));
        let status = Arc::new(Mutex::new(RunStatus::Running));
        let notify = Arc::new(Notify::new());

        let mut builder = tokio::process::Command::new("bash");
        builder
            .arg("-lc")
            .arg(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        builder.process_group(0);
        let mut child = builder
            .spawn()
            .map_err(|error| format!("后台命令启动失败：{error}"))?;
        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        spawn_reader(stdout, output.clone(), notify.clone());
        spawn_reader(stderr, output.clone(), notify.clone());
        spawn_waiter(child, status.clone(), notify.clone());

        self.lock().tasks.insert(
            id.clone(),
            TaskEntry {
                id: id.clone(),
                command: shown,
                started: Instant::now(),
                pid,
                output,
                status,
                notify,
                cursor: 0,
            },
        );
        Ok(id)
    }

    /// Read new output of a background task, optionally waiting first.
    pub(crate) async fn task_output(
        &self,
        id: &str,
        wait_secs: u64,
        max_chars: usize,
    ) -> Result<String, String> {
        let (output, status, notify, cursor, waited) = {
            let state = self.lock();
            let entry = state
                .tasks
                .get(id)
                .ok_or_else(|| missing_task(id, &state))?;
            (
                entry.output.clone(),
                entry.status.clone(),
                entry.notify.clone(),
                entry.cursor,
                entry.started.elapsed(),
            )
        };
        wait_for_change(&status, &notify, &output, cursor, wait_secs).await;
        let mut state = self.lock();
        let entry = state
            .tasks
            .get_mut(id)
            .ok_or_else(|| format!("后台任务 {id} 已不存在"))?;
        let (text, lost) = {
            let output = lock(&output);
            let (text, lost) = output.since(entry.cursor);
            entry.cursor = output.total;
            (text, lost)
        };
        let current = lock(&status).clone();
        let mut rendered = format!(
            "任务 {}（bash）· {} · 已运行 {:.1} 秒\n命令：{}\n",
            entry.id,
            current.label(),
            waited.as_secs_f64(),
            entry.command
        );
        if lost > 0 {
            rendered.push_str(&format!("（早期输出有 {lost} 字节因缓冲区上限被丢弃）\n"));
        }
        rendered.push_str("输出：\n");
        if text.trim().is_empty() {
            rendered.push_str("（暂无新输出）");
        } else {
            rendered.push_str(&crate::tools::clip_text(&strip_ansi(&text), max_chars));
        }
        Ok(rendered)
    }

    /// Rows for the `/tasks` panel: running and finished background tasks and
    /// PTY sessions, newest id last.
    pub fn panel_rows(&self) -> Vec<TaskPanelRow> {
        let state = self.lock();
        let mut rows = Vec::new();
        for entry in state.tasks.values() {
            let status = lock(&entry.status).clone();
            let output = lock(&entry.output);
            rows.push(TaskPanelRow {
                kind: TaskPanelKind::Task,
                id: entry.id.clone(),
                running: !status.done(),
                label: format!(
                    "{} · {} · {:.1} 秒 · 输出 {} 字节",
                    entry.id,
                    status.label(),
                    entry.started.elapsed().as_secs_f64(),
                    output.total
                ),
                hint: entry.command.clone(),
            });
        }
        for entry in state.shells.values() {
            let status = lock(&entry.status).clone();
            rows.push(TaskPanelRow {
                kind: TaskPanelKind::Shell,
                id: entry.id.clone(),
                running: !status.done(),
                label: format!(
                    "{} · {} · {:.1} 秒 · PTY",
                    entry.id,
                    status.label(),
                    entry.started.elapsed().as_secs_f64()
                ),
                hint: entry.command.clone(),
            });
        }
        rows
    }

    /// Stop a background task and everything it started.
    pub async fn task_stop(&self, id: &str) -> Result<String, String> {
        let (pid, status) = {
            let state = self.lock();
            let entry = state
                .tasks
                .get(id)
                .ok_or_else(|| missing_task(id, &state))?;
            (entry.pid, entry.status.clone())
        };
        if lock(&status).done() {
            return Ok(format!("后台任务 {id} 已经结束，无需终止。"));
        }
        kill_pid(pid).await;
        if let Ok(mut status) = status.lock() {
            if !status.done() {
                *status = RunStatus::Killed;
            }
        }
        Ok(format!("已终止后台任务 {id}（进程组一并结束）。"))
    }

    /// One line per background task.
    pub fn task_list(&self) -> String {
        let state = self.lock();
        if state.tasks.is_empty() {
            return "当前没有后台任务。用 bash 的 background=true 启动。".to_string();
        }
        let mut out = format!("后台任务 {} 个：\n", state.tasks.len());
        for entry in state.tasks.values() {
            let status = lock(&entry.status).clone();
            let output = lock(&entry.output);
            out.push_str(&format!(
                "{} · {} · {:.1} 秒 · 输出 {} 字节 · {}\n  {}\n",
                entry.id,
                status.label(),
                entry.started.elapsed().as_secs_f64(),
                output.total,
                if status.done() {
                    "可用 task_output 读取全部输出"
                } else {
                    "运行中，可用 task_output 轮询"
                },
                crate::tools::clip_text(&entry.command, 160)
            ));
        }
        out
    }

    /// Remove finished tasks, keeping running ones.
    pub fn clear_finished(&self) -> usize {
        let mut state = self.lock();
        let before = state.tasks.len();
        state.tasks.retain(|_, entry| !lock(&entry.status).done());
        before - state.tasks.len()
    }

    /// Start an interactive PTY session.
    pub(crate) async fn shell_open(
        self: &Arc<Self>,
        command: Option<&str>,
        name: Option<&str>,
    ) -> Result<(String, String), String> {
        if cfg!(windows) {
            return Err(
                "Windows 平台暂不支持交互式 PTY 会话；请用 pwsh 工具执行普通命令，或用 bash 的 background 参数跑后台任务。"
                    .to_string(),
            );
        }
        let id = {
            let mut state = self.lock();
            let shells = state
                .shells
                .values()
                .filter(|entry| !lock(&entry.status).done())
                .count();
            if shells >= MAX_SHELLS {
                return Err(format!(
                    "交互式会话已达上限 {MAX_SHELLS} 个，请先 shell_close 不用的会话"
                ));
            }
            if state.tasks.len() + state.shells.len() >= MAX_ENTRIES {
                return Err(format!(
                    "后台进程已达上限 {MAX_ENTRIES} 个，请先结束不用的任务或会话"
                ));
            }
            state.next_shell += 1;
            format!("s{}", state.next_shell)
        };
        let command_text = command.map(str::trim).filter(|text| !text.is_empty());
        let title = match (name, command_text) {
            (Some(name), _) => crate::tools::clip_text(name, 40),
            (None, Some(command)) => crate::tools::clip_text(command, 60),
            (None, None) => "交互式 shell".to_string(),
        };
        let (program, args) = pty_command(command_text)?;
        let output = Arc::new(Mutex::new(Output::default()));
        let status = Arc::new(Mutex::new(RunStatus::Running));
        let notify = Arc::new(Notify::new());
        let stdin_slot = Arc::new(tokio::sync::Mutex::new(None));

        let mut builder = tokio::process::Command::new(program);
        builder
            .args(&args)
            .env("TERM", "xterm-256color")
            .env("COLUMNS", "120")
            .env("LINES", "40")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        builder.process_group(0);
        let mut child = builder
            .spawn()
            .map_err(|error| format!("启动交互式会话失败：{error}"))?;
        let pid = child.id();
        if let Some(stdin) = child.stdin.take() {
            *stdin_slot.lock().await = Some(stdin);
        }
        spawn_reader(child.stdout.take(), output.clone(), notify.clone());
        spawn_reader(child.stderr.take(), output.clone(), notify.clone());
        spawn_waiter(child, status.clone(), notify.clone());

        self.lock().shells.insert(
            id.clone(),
            ShellEntry {
                id: id.clone(),
                command: title.clone(),
                started: Instant::now(),
                pid,
                output,
                status,
                notify,
                stdin: stdin_slot,
                cursor: 0,
            },
        );
        // Give the shell a moment to print its prompt so the first read is useful.
        tokio::time::sleep(Duration::from_millis(120)).await;
        Ok((
            id.clone(),
            format!(
                "已打开交互式会话 {}（{}）。用 shell_send 输入，shell_read 读取输出，shell_close 关闭。\n提示：会话是真实 PTY，可运行 ssh、msfconsole、python 等交互程序。",
                id, title
            ),
        ))
    }

    /// Write text to an interactive session's stdin.
    pub(crate) async fn shell_send(
        &self,
        id: &str,
        text: &str,
        enter: bool,
    ) -> Result<String, String> {
        if text.len() > MAX_SEND_BYTES {
            return Err(format!(
                "单次输入超过 {} 字节上限，请分多次发送",
                MAX_SEND_BYTES
            ));
        }
        let (stdin, status) = {
            let state = self.lock();
            let entry = state
                .shells
                .get(id)
                .ok_or_else(|| missing_shell(id, &state))?;
            (entry.stdin.clone(), entry.status.clone())
        };
        if lock(&status).done() {
            return Err(format!("会话 {id} 已经结束，无法发送输入。"));
        }
        let mut guard = stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(format!("会话 {id} 的标准输入已关闭。"));
        };
        let mut payload = text.as_bytes().to_vec();
        if enter {
            payload.push(b'\n');
        }
        stdin
            .write_all(&payload)
            .await
            .map_err(|error| format!("写入会话 {id} 失败：{error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("刷新会话 {id} 输入失败：{error}"))?;
        Ok(format!(
            "已向会话 {id} 发送 {} 字节{}。",
            payload.len(),
            if enter { "（含回车）" } else { "" }
        ))
    }

    /// Read new output of an interactive session.
    pub(crate) async fn shell_read(
        &self,
        id: &str,
        wait_secs: u64,
        max_chars: usize,
    ) -> Result<String, String> {
        let (output, status, notify, cursor, waited) = {
            let state = self.lock();
            let entry = state
                .shells
                .get(id)
                .ok_or_else(|| missing_shell(id, &state))?;
            (
                entry.output.clone(),
                entry.status.clone(),
                entry.notify.clone(),
                entry.cursor,
                entry.started.elapsed(),
            )
        };
        wait_for_change(&status, &notify, &output, cursor, wait_secs).await;
        let mut state = self.lock();
        let entry = state
            .shells
            .get_mut(id)
            .ok_or_else(|| format!("会话 {id} 已不存在"))?;
        let output = lock(&output);
        let (text, lost) = output.since(entry.cursor);
        entry.cursor = output.total;
        drop(output);
        let current = lock(&status).clone();
        let mut rendered = format!(
            "会话 {}（{}）· {} · 已运行 {:.1} 秒\n",
            entry.id,
            entry.command,
            current.label(),
            waited.as_secs_f64()
        );
        if lost > 0 {
            rendered.push_str(&format!("（早期输出有 {lost} 字节因缓冲区上限被丢弃）\n"));
        }
        rendered.push_str("输出：\n");
        let text = strip_ansi(&text);
        if text.trim().is_empty() {
            rendered.push_str("（暂无新输出）");
        } else {
            rendered.push_str(&crate::tools::clip_text(&text, max_chars));
        }
        Ok(rendered)
    }

    /// Close an interactive session and kill its process group.
    pub async fn shell_close(&self, id: &str) -> Result<String, String> {
        let (pid, status, stdin) = {
            let state = self.lock();
            let entry = state
                .shells
                .get(id)
                .ok_or_else(|| missing_shell(id, &state))?;
            (entry.pid, entry.status.clone(), entry.stdin.clone())
        };
        if !lock(&status).done() {
            kill_pid(pid).await;
        }
        if let Ok(mut status) = status.lock() {
            if !status.done() {
                *status = RunStatus::Killed;
            }
        }
        if let Some(mut stdin) = stdin.lock().await.take() {
            let _ = stdin.shutdown().await;
        }
        // Drop the entry: a closed session must disappear from `shell_list`
        // and stop counting against the entry limit. `shell_read` on it now
        // reports an unknown id, which matches "closed".
        self.lock().shells.remove(id);
        Ok(format!("已关闭交互式会话 {id}。"))
    }

    /// One line per interactive session.
    pub fn shell_list(&self) -> String {
        let state = self.lock();
        if state.shells.is_empty() {
            return "当前没有交互式会话。用 shell_open 打开。".to_string();
        }
        let mut out = format!("交互式会话 {} 个：\n", state.shells.len());
        for entry in state.shells.values() {
            let status = lock(&entry.status).clone();
            let output = lock(&entry.output);
            out.push_str(&format!(
                "{} · {} · {:.1} 秒 · 输出 {} 字节 · {}\n  {}\n",
                entry.id,
                status.label(),
                entry.started.elapsed().as_secs_f64(),
                output.total,
                if status.done() {
                    "已结束，可读取最后输出后 shell_close"
                } else {
                    "运行中"
                },
                entry.command
            ));
        }
        out
    }

    /// Kill every process this manager owns; used when the session exits.
    pub async fn shutdown_all(&self) {
        let (task_pids, shell_pids): (Vec<Option<u32>>, Vec<Option<u32>>) = {
            let state = self.lock();
            (
                state.tasks.values().map(|entry| entry.pid).collect(),
                state.shells.values().map(|entry| entry.pid).collect(),
            )
        };
        for pid in task_pids.into_iter().chain(shell_pids) {
            kill_pid(pid).await;
        }
    }
}

fn missing_task(id: &str, state: &State) -> String {
    if state.tasks.is_empty() {
        format!("没有后台任务 {id}（当前没有任务）")
    } else {
        let known: Vec<&str> = state.tasks.keys().map(String::as_str).collect();
        format!("没有后台任务 {id}；现有：{}", known.join("、"))
    }
}

fn missing_shell(id: &str, state: &State) -> String {
    if state.shells.is_empty() {
        format!("没有交互式会话 {id}（当前没有会话）")
    } else {
        let known: Vec<&str> = state.shells.keys().map(String::as_str).collect();
        format!("没有交互式会话 {id}；现有：{}", known.join("、"))
    }
}

/// Read one pipe into the shared buffer until it closes.
fn spawn_reader<R>(stream: Option<R>, output: Arc<Mutex<Output>>, notify: Arc<Notify>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let Some(mut stream) = stream else {
        return;
    };
    tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    lock(&output).append(&chunk[..read]);
                    notify.notify_waiters();
                }
                Err(_) => break,
            }
        }
        notify.notify_waiters();
    });
}

/// Wait for a child to exit and publish its status.
fn spawn_waiter(
    mut child: tokio::process::Child,
    status: Arc<Mutex<RunStatus>>,
    notify: Arc<Notify>,
) {
    tokio::spawn(async move {
        let result = child.wait().await;
        let final_status = match result {
            Ok(exit) => RunStatus::Exited(exit.code()),
            Err(error) => RunStatus::Failed(error.to_string()),
        };
        {
            let mut current = lock(&status);
            if !current.done() {
                *current = final_status;
            }
        }
        notify.notify_waiters();
    });
}

/// Wait until new output appears, the process ends, or the timeout expires.
///
/// Returning as soon as there is something to read (rather than at exit) is
/// what makes polling a long-running scan or an interactive session usable.
async fn wait_for_change(
    status: &Arc<Mutex<RunStatus>>,
    notify: &Arc<Notify>,
    output: &Arc<Mutex<Output>>,
    cursor: u64,
    wait_secs: u64,
) {
    let wait_secs = wait_secs.min(MAX_WAIT_SECS);
    if wait_secs == 0 || lock(status).done() || lock(output).total > cursor {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
    loop {
        if lock(status).done() || lock(output).total > cursor {
            return;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        let _ = tokio::time::timeout(remaining, notify.notified()).await;
    }
}

/// Kill a process and its group.
pub(crate) async fn kill_pid(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(unix)]
    {
        for program in ["/bin/kill", "kill"] {
            let killed = tokio::process::Command::new(program)
                .arg("-KILL")
                .arg("--")
                .arg(format!("-{pid}"))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .is_ok_and(|status| status.success());
            if killed {
                return;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
}

/// Build the `script(1)` command line that wraps a shell in a PTY.
#[cfg(unix)]
fn pty_command(command: Option<&str>) -> Result<(String, Vec<String>), String> {
    let script = if Path::new("/usr/bin/script").exists() {
        "/usr/bin/script"
    } else {
        "script"
    };
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "bash".to_string());
    if cfg!(target_os = "macos") {
        // BSD script: `script [-q] file [command ...]`.
        let mut args = vec!["-q".to_string(), "/dev/null".to_string()];
        match command {
            Some(command) => {
                args.push(shell);
                args.push("-lc".to_string());
                args.push(command.to_string());
            }
            None => {
                args.push(shell);
                args.push("-l".to_string());
            }
        }
        return Ok((script.to_string(), args));
    }
    // util-linux script: `script -q -c <command> /dev/null`.
    let inner = match command {
        Some(command) => command.to_string(),
        None => format!("{shell} -l"),
    };
    Ok((
        script.to_string(),
        vec![
            "-q".to_string(),
            "-c".to_string(),
            inner,
            "/dev/null".to_string(),
        ],
    ))
}

#[cfg(not(unix))]
fn pty_command(_command: Option<&str>) -> Result<(String, Vec<String>), String> {
    Err("当前平台不支持交互式 PTY 会话".to_string())
}

/// Remove ANSI escape sequences and carriage-return overwrites so the model
/// reads terminal text instead of control codes.
pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.next() {
                // CSI: consume until a final byte in 0x40..=0x7e.
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: consume until BEL or ST.
                Some(']') => {
                    while let Some(next) = chars.next() {
                        if next == '\u{7}' {
                            break;
                        }
                        if next == '\u{1b}' {
                            let _ = chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' => {
                // A bare CR redraws the line; drop it, keep the following text.
            }
            '\u{8}' => {
                out.pop();
            }
            ch if ch.is_control() && ch != '\n' && ch != '\t' => {}
            ch => out.push(ch),
        }
    }
    out
}

/// `bash` with `background: true`: start a detached command.
pub(crate) async fn tool_background(command: &str, manager: &Arc<TaskManager>) -> String {
    match manager.start_background(command, None).await {
        Ok(id) => format!(
            "已在后台启动任务 {id}。用 task_output 读取输出，task_stop 终止；任务在你继续其它工作或本轮结束后仍会运行。"
        ),
        Err(error) => format!("启动后台任务失败：{error}"),
    }
}

/// Tool handler: read new output of a background task.
pub(crate) async fn tool_task_output(args: &Value, manager: &Arc<TaskManager>) -> String {
    let id = string_arg(args, "task_id");
    if id.is_empty() {
        return "参数错误：缺少 task_id".to_string();
    }
    match manager
        .task_output(&id, wait_secs(args), output_limit(args))
        .await
    {
        Ok(text) => text,
        Err(error) => format!("读取后台任务失败：{error}"),
    }
}

/// Tool handler: stop a background task.
pub(crate) async fn tool_task_stop(args: &Value, manager: &Arc<TaskManager>) -> String {
    let id = string_arg(args, "task_id");
    if id.is_empty() {
        return "参数错误：缺少 task_id".to_string();
    }
    match manager.task_stop(&id).await {
        Ok(text) => text,
        Err(error) => format!("终止后台任务失败：{error}"),
    }
}

/// Tool handler: list background tasks.
pub(crate) fn tool_task_list(manager: &Arc<TaskManager>) -> String {
    manager.task_list()
}

/// Tool handler: open an interactive session.
pub(crate) async fn tool_shell_open(args: &Value, manager: &Arc<TaskManager>) -> String {
    let command = {
        let value = string_arg(args, "command");
        (!value.is_empty()).then_some(value)
    };
    let name = {
        let value = string_arg(args, "name");
        (!value.is_empty()).then_some(value)
    };
    match manager
        .shell_open(command.as_deref(), name.as_deref())
        .await
    {
        Ok((_id, message)) => message,
        Err(error) => format!("打开交互式会话失败：{error}"),
    }
}

/// Tool handler: send input to an interactive session.
pub(crate) async fn tool_shell_send(args: &Value, manager: &Arc<TaskManager>) -> String {
    let id = string_arg(args, "session_id");
    if id.is_empty() {
        return "参数错误：缺少 session_id".to_string();
    }
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
    let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(true);
    if text.is_empty() && !enter {
        return "参数错误：text 与 enter 至少要有一样".to_string();
    }
    match manager.shell_send(&id, text, enter).await {
        Ok(message) => message,
        Err(error) => format!("向交互式会话发送输入失败：{error}"),
    }
}

/// Tool handler: read new output of an interactive session.
pub(crate) async fn tool_shell_read(args: &Value, manager: &Arc<TaskManager>) -> String {
    let id = string_arg(args, "session_id");
    if id.is_empty() {
        return "参数错误：缺少 session_id".to_string();
    }
    match manager
        .shell_read(&id, wait_secs(args), output_limit(args))
        .await
    {
        Ok(text) => text,
        Err(error) => format!("读取交互式会话失败：{error}"),
    }
}

/// Tool handler: close an interactive session.
pub(crate) async fn tool_shell_close(args: &Value, manager: &Arc<TaskManager>) -> String {
    let id = string_arg(args, "session_id");
    if id.is_empty() {
        return "参数错误：缺少 session_id".to_string();
    }
    match manager.shell_close(&id).await {
        Ok(message) => message,
        Err(error) => format!("关闭交互式会话失败：{error}"),
    }
}

/// Tool handler: list interactive sessions.
pub(crate) fn tool_shell_list(manager: &Arc<TaskManager>) -> String {
    manager.shell_list()
}

/// One-line UI status: `(后台任务, 交互式会话)` running counts.
pub fn running_summary(manager: &Arc<TaskManager>) -> (usize, usize) {
    manager.running()
}

/// JSON argument helpers shared by the `task_*` and `shell_*` tool handlers.
pub(crate) fn string_arg(args: &Value, name: &str) -> String {
    args.get(name)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(crate) fn optional_u64(args: &Value, name: &str) -> Option<u64> {
    args.get(name).and_then(Value::as_u64)
}

/// Clamp one `max_chars` request into a sane range.
pub(crate) fn output_limit(args: &Value) -> usize {
    optional_u64(args, "max_chars")
        .map(|value| value.clamp(200, MAX_OUTPUT as u64) as usize)
        .unwrap_or(MAX_OUTPUT)
}

/// Default and cap for `wait_secs`.
pub(crate) fn wait_secs(args: &Value) -> u64 {
    optional_u64(args, "wait_secs")
        .unwrap_or(DEFAULT_WAIT_SECS)
        .min(MAX_WAIT_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn background_command_reports_output_and_status() {
        let manager = Arc::new(TaskManager::default());
        let id = manager
            .start_background("echo hello-task", None)
            .await
            .expect("start");
        let mut output = String::new();
        for _ in 0..50 {
            let chunk = manager.task_output(&id, 5, 4_000).await.expect("output");
            output.push_str(&chunk);
            if output.contains("已退出") {
                break;
            }
        }
        assert!(output.contains("已退出"), "{output}");
        assert!(output.contains("hello-task"), "{output}");
        assert!(output.contains("已退出"), "{output}");
        // A second read has nothing new to show.
        let again = manager.task_output(&id, 0, 4_000).await.expect("again");
        assert!(again.contains("暂无新输出"), "{again}");
    }

    #[tokio::test]
    async fn background_task_can_be_stopped() {
        let manager = Arc::new(TaskManager::default());
        let id = manager
            .start_background("sleep 30", None)
            .await
            .expect("start");
        assert!(!manager.task_list().contains("没有后台任务"));
        manager.task_stop(&id).await.expect("stop");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let list = manager.task_list();
        assert!(list.contains("已终止") || list.contains("已退出"), "{list}");
    }

    #[tokio::test]
    async fn output_cursor_returns_only_new_bytes() {
        let manager = Arc::new(TaskManager::default());
        let id = manager
            .start_background("printf 'first'; sleep 1; printf 'second'", None)
            .await
            .expect("start");
        let first = manager.task_output(&id, 5, 4_000).await.expect("first");
        assert!(body(&first).contains("first"), "{first}");
        assert!(!body(&first).contains("second"), "{first}");
        let second = manager.task_output(&id, 5, 4_000).await.expect("second");
        assert!(body(&second).contains("second"), "{second}");
        assert!(!body(&second).contains("first"), "{second}");
    }

    /// The part of a rendered read after the `输出：` header.
    fn body(rendered: &str) -> &str {
        rendered
            .split_once("输出：\n")
            .map(|(_, body)| body)
            .unwrap_or(rendered)
    }

    #[tokio::test]
    async fn unknown_task_names_the_known_ones() {
        let manager = Arc::new(TaskManager::default());
        let id = manager
            .start_background("sleep 5", None)
            .await
            .expect("start");
        let error = manager
            .task_output("nope", 0, 100)
            .await
            .expect_err("missing");
        assert!(error.contains("没有后台任务 nope"), "{error}");
        assert!(error.contains(&id), "{error}");
        manager.task_stop(&id).await.expect("cleanup");
    }

    #[tokio::test]
    async fn empty_command_is_rejected() {
        let manager = Arc::new(TaskManager::default());
        assert!(manager.start_background("   ", None).await.is_err());
        assert!(manager.start_background("reboot", None).await.is_err());
    }

    #[tokio::test]
    async fn interactive_shell_answers_input() {
        if cfg!(windows) || !script_available() {
            return;
        }
        let manager = Arc::new(TaskManager::default());
        let (id, opened) = manager.shell_open(None, Some("测试")).await.expect("open");
        assert!(opened.contains("已打开交互式会话"), "{opened}");
        let sent = manager
            .shell_send(&id, "echo pty-ok", true)
            .await
            .expect("send");
        assert!(sent.contains("已向会话"), "{sent}");
        let mut seen = String::new();
        for _ in 0..20 {
            let read = manager.shell_read(&id, 1, 4_000).await.expect("read");
            seen.push_str(&read);
            if seen.contains("pty-ok") {
                break;
            }
        }
        manager.shell_close(&id).await.expect("close");
        assert!(seen.contains("pty-ok"), "{seen}");
        assert!(!manager.shell_list().contains("测试"), "会话应已关闭");
    }

    #[tokio::test]
    async fn shell_commands_reject_unknown_ids() {
        let manager = Arc::new(TaskManager::default());
        assert!(manager.shell_send("s9", "x", true).await.is_err());
        assert!(manager.shell_read("s9", 0, 100).await.is_err());
        assert!(manager.shell_close("s9").await.is_err());
    }

    fn script_available() -> bool {
        std::process::Command::new("script")
            .arg("-q")
            .arg("/dev/null")
            .arg("true")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    #[test]
    fn ansi_sequences_are_stripped() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m text"), "red text");
        assert_eq!(strip_ansi("a\rb\r\nc"), "ab\nc");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}body"), "body");
        assert_eq!(strip_ansi("abc\u{8}\u{8}d"), "ad");
    }

    #[test]
    fn output_buffer_drops_old_bytes_and_reports_them() {
        let mut output = Output::default();
        output.append("a".repeat(MAX_BUFFER_BYTES).as_bytes());
        output.append(b"tail");
        let (text, lost) = output.since(0);
        assert!(lost > 0, "dropped bytes must be reported");
        assert!(text.ends_with("tail"), "{}", &text[text.len() - 10..]);
        assert!(output.total > MAX_BUFFER_BYTES as u64);
    }

    #[test]
    fn wait_and_limit_arguments_are_clamped() {
        assert_eq!(wait_secs(&json!({"wait_secs": 9999})), MAX_WAIT_SECS);
        assert_eq!(wait_secs(&json!({})), DEFAULT_WAIT_SECS);
        assert_eq!(output_limit(&json!({"max_chars": 1})), 200);
        assert_eq!(output_limit(&json!({})), MAX_OUTPUT);
    }
}
