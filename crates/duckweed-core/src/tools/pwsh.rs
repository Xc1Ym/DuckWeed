//! Windows-only `pwsh` tool: PowerShell 7 with curated output and guards.
//!
//! The tool exists so a Windows session can drive PowerShell without the model
//! guessing at `cmd.exe` quirks. It refuses to run unless PowerShell 7 is the
//! binary being invoked: PowerShell 5.1 (`powershell.exe`) and other majors
//! behave differently enough that silently running them would be misleading.
//!
//! Execution follows what Claude Code and pi do for the same problem:
//! - the command travels over stdin (`Invoke-Expression ($input -join LF)`), so
//!   argv length limits and quoting never mangle it;
//! - a wrapper forces UTF-8 console output and normalises the exit code, since
//!   `-Command` reports the last statement's success rather than the command's;
//! - the binary is resolved from PATH and then from the stock install folders,
//!   because "PowerShell 7 installed but not on PATH" is the common case.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::sync::OnceCell;

use super::{format_output, guard, resolve_timeout, truncate, BashLimits};

/// PowerShell major version this tool is written for.
const SUPPORTED_MAJOR: u32 = 7;

/// The pwsh binary is only usable on Windows; other platforms get a refusal.
const AVAILABLE: bool = cfg!(windows);

/// Suppress the console window a GUI process would otherwise flash on Windows.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Fixed install locations to try when `pwsh.exe` is not on PATH.
///
/// The order mirrors what the stock installer creates: stable release first,
/// then a preview build.
const STOCK_PATHS: &[&str] = &[r"PowerShell\7\pwsh.exe", r"PowerShell\7-preview\pwsh.exe"];

/// Reads the command from stdin and reports a meaningful exit code.
///
/// `-Command` returns the success of the last statement, so a failing cmdlet
/// would look like exit 0; `$LASTEXITCODE` only tracks native programs. The
/// wrapper covers both: catch → 1, native exit code propagated, `$?` false → 1.
const WRAPPER: &str = concat!(
    r"if ($ExecutionContext.SessionState.LanguageMode -eq 'FullLanguage') { try { ",
    r"[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new() } catch {} }; ",
    r"$LASTEXITCODE = 0; $ok = $false; ",
    r"try { Invoke-Expression (@($input) -join [char]10); $ok = $? } ",
    r"catch { Write-Error $_; exit 1 }; ",
    r"if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; ",
    r"if (-not $ok) { exit 1 }; exit 0"
);

/// Version probe outcome, cached for the life of the process.
#[derive(Clone, Debug)]
struct PwshVersion {
    major: u32,
    text: String,
}

/// Resolved executable plus how it was found, used in error messages.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PwshBinary {
    path: PathBuf,
    source: &'static str,
}

static BINARY: OnceCell<Result<PwshBinary, String>> = OnceCell::const_new();
static VERSION: OnceCell<Result<PwshVersion, String>> = OnceCell::const_new();

/// Whether the tool should be advertised to the model.
pub(crate) fn available() -> bool {
    AVAILABLE
}

/// Execute one PowerShell 7 command.
pub(crate) async fn run(args: &Value, allow_deletion: bool, limits: BashLimits) -> String {
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return "参数错误：缺少 command".to_string();
    };
    let command = command.trim();
    if command.is_empty() {
        return "参数错误：command 不能为空".to_string();
    }
    if !allow_deletion {
        if let Some(what) = guard::pwsh_deletion(command) {
            return guard::deletion_refusal(&what);
        }
    }
    if !AVAILABLE {
        return "pwsh 工具只在 Windows 上可用；当前系统请改用 bash。".to_string();
    }

    // Stop early (and tell the user through the model) when the installed
    // PowerShell is not the version this tool supports.
    let binary = match binary().await {
        Ok(binary) => binary,
        Err(error) => {
            return format!(
                "【请暂停并告知用户】{error}\n\
                 请停止当前操作，把这一情况告诉用户；用户安装 PowerShell {SUPPORTED_MAJOR} 后再继续。\n\
                 不要改用 powershell.exe 或 cmd.exe 绕过这一限制。"
            );
        }
    };
    match version(&binary.path).await {
        Ok(found) if found.major == SUPPORTED_MAJOR => {}
        Ok(found) => {
            return format!(
                "【请暂停并告知用户】检测到 PowerShell 版本为 {}（{}），而 pwsh 工具只支持 PowerShell {}。\n\
                 不同大版本的语法和模块行为差异很大，继续执行会给出误导性结果。\n\
                 请停止当前操作，把这句原文告诉用户：「当前 PowerShell 版本 {major} 不受支持，\
                 请安装 PowerShell {SUPPORTED_MAJOR}（https://aka.ms/powershell-release?tag=stable）后再继续」。\n\
                 不要改用 powershell.exe 或 cmd.exe 绕过这一限制。",
                found.text,
                binary.path.display(),
                SUPPORTED_MAJOR,
                major = found.major
            );
        }
        Err(error) => {
            return format!(
                "【请暂停并告知用户】无法确认 PowerShell {SUPPORTED_MAJOR} 的版本：{error}\n\
                 请停止当前操作，并把这一情况告诉用户。\n\
                 不要改用 powershell.exe 或 cmd.exe 绕过这一限制。"
            );
        }
    }

    let (timeout_secs, capped) =
        resolve_timeout(args.get("timeout_secs").and_then(Value::as_u64), limits);
    let mut builder = Command::new(&binary.path);
    builder
        .arg("-NoLogo")
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-Command")
        .arg(WRAPPER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    builder.creation_flags(CREATE_NO_WINDOW);
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(error) => return format!("pwsh 启动失败：{error}"),
    };
    // The command itself goes over stdin; closing the pipe starts execution.
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt as _;
        if let Err(error) = stdin.write_all(command.as_bytes()).await {
            return format!("向 pwsh 写入命令失败：{error}");
        }
        let _ = stdin.shutdown().await;
    }
    let pid = child.id();
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    let sleep = tokio::time::sleep(Duration::from_secs(timeout_secs));
    tokio::pin!(sleep);
    let finished = tokio::select! {
        result = &mut wait => Some(result),
        _ = &mut sleep => None,
    };
    match finished {
        Some(Ok(output)) => format_output(&output),
        Some(Err(error)) => format!("pwsh 执行失败：{error}"),
        None => {
            kill_tree(pid).await;
            let mut message = format!("命令超时：已超过 {timeout_secs} 秒，进程已终止。");
            if let Some(note) = capped {
                message.push_str(&note);
            }
            message.push_str(&format!(
                "若该命令确实需要更长时间，请提高 timeout_secs（当前上限 {} 秒）后重试。",
                limits.max_secs
            ));
            truncate(&message)
        }
    }
}

/// Locate `pwsh.exe` once: PATH first, then the stock install folders.
async fn binary() -> Result<PwshBinary, String> {
    BINARY
        .get_or_init(|| async {
            if !cfg!(windows) {
                return Err("pwsh 工具只在 Windows 上可用".to_string());
            }
            let on_path = find_on_path().await;
            choose_binary(on_path, &stock_candidates(), |path| path.is_file()).ok_or_else(|| {
                "没有找到 PowerShell 7（pwsh.exe）：PATH 与默认安装目录里都没有。".to_string()
            })
        })
        .await
        .clone()
}

/// `where pwsh.exe` — the Windows equivalent of `which`.
/// `where pwsh.exe` — the Windows equivalent of `which`.
async fn find_on_path() -> Option<PathBuf> {
    let mut command = Command::new("where");
    command
        .arg("pwsh.exe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let output = command.output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(PathBuf::from)
}

/// Stock install locations under `%ProgramFiles%`.
fn stock_candidates() -> Vec<PathBuf> {
    let Ok(program_files) = std::env::var("ProgramFiles") else {
        return Vec::new();
    };
    let root = PathBuf::from(program_files);
    STOCK_PATHS.iter().map(|suffix| root.join(suffix)).collect()
}

/// Pick the first usable candidate, preferring the one found on PATH.
///
/// Pure so the order can be tested without a Windows box.
fn choose_binary<F>(
    on_path: Option<PathBuf>,
    candidates: &[PathBuf],
    exists: F,
) -> Option<PwshBinary>
where
    F: Fn(&Path) -> bool,
{
    if let Some(path) = on_path.filter(|path| exists(path)) {
        return Some(PwshBinary {
            path,
            source: "PATH",
        });
    }
    candidates
        .iter()
        .find(|path| exists(path))
        .map(|path| PwshBinary {
            path: path.clone(),
            source: "默认安装目录",
        })
}

/// Parse `7.4.6` (also tolerates a `PowerShell 7.4.6` prefix).
fn parse_version(text: &str) -> Option<PwshVersion> {
    let token = text
        .split_whitespace()
        .find(|word| word.chars().next().is_some_and(|ch| ch.is_ascii_digit()))?;
    let major = token.split('.').next()?.parse::<u32>().ok()?;
    Some(PwshVersion {
        major,
        text: token.trim().to_string(),
    })
}

/// Probe `$PSVersionTable.PSVersion` once and remember the answer.
async fn version(binary: &Path) -> Result<PwshVersion, String> {
    VERSION
        .get_or_init(|| async {
            let mut builder = Command::new(binary);
            builder
                .arg("-NoLogo")
                .arg("-NoProfile")
                .arg("-NonInteractive")
                .arg("-Command")
                .arg("$PSVersionTable.PSVersion.ToString()")
                .stdin(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            builder.creation_flags(CREATE_NO_WINDOW);
            let output = builder.output();
            let output = match tokio::time::timeout(Duration::from_secs(15), output).await {
                Ok(Ok(output)) => output,
                Ok(Err(error)) => return Err(format!("无法执行 pwsh：{error}")),
                Err(_) => return Err("pwsh 版本探测超时".to_string()),
            };
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !output.status.success() {
                let detail = if stderr.trim().is_empty() {
                    stdout.trim().to_string()
                } else {
                    stderr.trim().to_string()
                };
                return Err(format!("pwsh 返回非零退出码：{detail}"));
            }
            let text = stdout.trim().to_string();
            parse_version(&text).ok_or_else(|| format!("无法解析 PowerShell 版本：{text}"))
        })
        .await
        .clone()
}

/// Terminate pwsh and everything it started.
async fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(windows)]
    {
        // `taskkill /T` reaches child processes such as spawned build tools.
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .await;
    }
    #[cfg(not(windows))]
    let _ = pid;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_powershell_versions() {
        assert_eq!(parse_version("7.4.6").map(|v| v.major), Some(7));
        assert_eq!(
            parse_version("PowerShell 7.5.0\n").map(|v| v.text),
            Some("7.5.0".to_string())
        );
        assert_eq!(parse_version("5.1.19041.4291").map(|v| v.major), Some(5));
        assert_eq!(parse_version("6.2.0").map(|v| v.major), Some(6));
        assert!(parse_version("").is_none());
        assert!(parse_version("not a version").is_none());
    }

    #[test]
    fn tool_is_advertised_only_on_windows() {
        assert_eq!(available(), cfg!(windows));
    }

    #[test]
    fn resolves_path_then_stock_install_locations() {
        let stock = vec![
            PathBuf::from(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            PathBuf::from(r"C:\Program Files\PowerShell\7-preview\pwsh.exe"),
        ];
        let path_bin = PathBuf::from(r"C:\tools\pwsh.exe");

        // PATH wins when it is usable.
        let chosen = choose_binary(Some(path_bin.clone()), &stock, |_| true).expect("binary");
        assert_eq!(chosen.path, path_bin);
        assert_eq!(chosen.source, "PATH");

        // A broken PATH entry falls back to the stock folders.
        let chosen = choose_binary(Some(path_bin.clone()), &stock, |path| {
            path != path_bin.as_path()
        })
        .expect("binary");
        assert_eq!(chosen.path, stock[0]);
        assert_eq!(chosen.source, "默认安装目录");

        // Nothing anywhere.
        assert!(choose_binary(None, &stock, |_| false).is_none());
    }

    #[test]
    fn wrapper_normalises_utf8_and_exit_codes() {
        for expected in [
            "[Console]::OutputEncoding",
            "Invoke-Expression",
            "[char]10",
            "exit $LASTEXITCODE",
            "catch { Write-Error $_; exit 1 }",
        ] {
            assert!(WRAPPER.contains(expected), "wrapper missing {expected}");
        }
        // The shell reads the command from stdin, not argv.
        assert!(WRAPPER.contains("$input"));
    }

    #[tokio::test]
    async fn refuses_on_non_windows_platforms() {
        if cfg!(windows) {
            return;
        }
        let output = run(
            &serde_json::json!({ "command": "Get-ChildItem" }),
            false,
            BashLimits::defaults(),
        )
        .await;
        assert!(output.contains("只在 Windows 上可用"), "{output}");
    }

    #[tokio::test]
    async fn refuses_delete_commands_before_probing_the_platform() {
        // The guard runs first, so this answer is stable on every platform.
        let output = run(
            &serde_json::json!({ "command": "Remove-Item .\\build -Recurse" }),
            false,
            BashLimits::defaults(),
        )
        .await;
        assert!(output.contains("禁止"), "{output}");
    }

    #[tokio::test]
    async fn reports_missing_command_argument() {
        let output = run(&serde_json::json!({}), false, BashLimits::defaults()).await;
        assert!(output.contains("缺少 command"), "{output}");

        let output = run(
            &serde_json::json!({ "command": "  " }),
            false,
            BashLimits::defaults(),
        )
        .await;
        assert!(output.contains("不能为空"), "{output}");
    }
}
