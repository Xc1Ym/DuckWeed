//! Command guards: hard refusals that no permission mode can override.
//!
//! Deleting files is blocked outright in both shells. The check is deliberately
//! token-based instead of a substring match, so `echo "rm later"` still runs
//! while `sudo rm -rf build`, `bash -c 'rm x'` or `Remove-Item -Recurse` do not.

/// Programs that delete files in a POSIX shell.
const BASH_DELETE_PROGRAMS: &[&str] = &["rm", "rmdir", "unlink", "shred", "srm", "truncate"];

/// Cmdlets and aliases that delete in PowerShell.
const PWSH_DELETE_PROGRAMS: &[&str] = &[
    "remove-item",
    "remove-itemproperty",
    "remove-variable",
    "clear-content",
    "ri",
    "rm",
    "del",
    "erase",
    "rd",
    "rmdir",
    "clc",
];

/// Wrappers that run the command that follows them.
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "command", "exec", "env", "time", "nice", "nohup", "stdbuf", "busybox",
    "ionice", "xargs", "timeout", "!", "{", "}",
];

/// Wrapper options that take a value, so `sudo -u root rm x` still finds `rm`.
const OPTIONS_WITH_VALUE: &[&str] = &[
    "-u",
    "--user",
    "-g",
    "--group",
    "-p",
    "--prompt",
    "-n",
    "--adjustment",
    "-c",
    "--class",
    "-s",
    "--signal",
    "-r",
    "--role",
    "-t",
    "--type",
];

/// Shells that can be asked to run another script inline.
const SHELLS: &[&str] = &[
    "bash",
    "sh",
    "zsh",
    "dash",
    "ksh",
    "pwsh",
    "powershell",
    "cmd",
];

/// Refusal message for a bash command that would delete something.
/// Refusal text used when a deletion was not approved by the user.
pub(crate) fn deletion_refusal(what: &str) -> String {
    refuse(&format!(
        "命令包含删除操作：{what}（需要用户手动批准才能执行）"
    ))
}

/// Catastrophic commands are refused in every mode, approval included.
pub(crate) fn bash_catastrophic(command: &str) -> Option<String> {
    let lower = command.to_lowercase();
    for pattern in ["mkfs", "shutdown", "reboot", ":(){"] {
        if lower.contains(pattern) {
            return Some(refuse(&format!("命令包含被禁止的操作：`{pattern}`")));
        }
    }
    None
}

/// What a bash command would delete, if anything. Used to force a manual
/// approval prompt instead of letting the model approve its own deletion.
pub(crate) fn bash_deletion(command: &str) -> Option<String> {
    let lower = command.to_lowercase();
    if let Some(program) = find_blast(&lower, BASH_DELETE_PROGRAMS, 0) {
        return Some(format!("`{program}`"));
    }
    if has_delete_flag(&lower) {
        return Some("删除选项（如 -delete）".to_string());
    }
    None
}

/// Full bash guard: catastrophic commands stay blocked; deletion is reported so
/// the permission layer can ask the user.
#[cfg(test)]
pub(crate) fn bash_block_reason(command: &str) -> Option<String> {
    if let Some(reason) = bash_catastrophic(command) {
        return Some(reason);
    }
    if let Some(what) = bash_deletion(command) {
        return Some(refuse(&format!("命令包含删除操作：{what}")));
    }
    None
}

/// Refusal message for a PowerShell command that would delete something.
/// What a PowerShell command would delete, if anything.
pub(crate) fn pwsh_deletion(command: &str) -> Option<String> {
    let lower = command.to_lowercase();
    if let Some(program) = find_blast(&lower, PWSH_DELETE_PROGRAMS, 0) {
        return Some(format!("`{program}`"));
    }
    if lower.contains("::delete(") || lower.contains("::delete (") {
        return Some(".NET 删除 API（::Delete）".to_string());
    }
    if has_delete_flag(&lower) {
        return Some("删除选项".to_string());
    }
    None
}

#[cfg(test)]
pub(crate) fn pwsh_block_reason(command: &str) -> Option<String> {
    pwsh_deletion(command).map(|what| refuse(&format!("命令包含删除操作：{what}")))
}

fn refuse(detail: &str) -> String {
    format!(
        "安全策略拒绝：{detail}。\n\
         本 Harness 硬性禁止任何删除文件/目录的操作，权限模式也无法放行。\n\
         如果确实需要清理文件，请把要清理的路径告诉用户，由用户手动处理；\
         不要尝试换一种写法绕过（不会被接受）。"
    )
}

/// Flags that turn a read-only tool into a deleting one (`find -delete`,
/// `git clean -fdx`, `robocopy /MIR` …).
fn has_delete_flag(lower: &str) -> bool {
    lower.contains(" -delete")
        || lower.contains(" --delete")
        || lower.contains(" -exec rm")
        || lower.contains(" -exec  rm")
        || lower.contains("git clean -")
        || lower.contains("/mir")
}

/// Find the first command word that deletes, following wrappers and inline
/// shells. `depth` bounds the recursion through `bash -c '…'`.
fn find_blast(script: &str, programs: &[&str], depth: usize) -> Option<String> {
    if depth > 3 {
        return None;
    }
    for (head, rest) in command_segments(script) {
        let Some(head) = head else {
            continue;
        };
        if programs.contains(&head.as_str()) {
            return Some(head);
        }
        // `cmd /c del x` and `bash -c 'rm x'` hide the real command one level in.
        if SHELLS.contains(&head.as_str()) {
            if let Some(nested) = inline_script(&rest) {
                if let Some(found) = find_blast(&nested, programs, depth + 1) {
                    return Some(found);
                }
            }
            continue;
        }
        // External tools invoked through cmd.exe: check the payload words too.
        if head == "cmd" || head == "cmd.exe" {
            if let Some(found) = rest
                .split_whitespace()
                .map(strip_quotes)
                .find(|word| programs.contains(&word.as_str()))
            {
                return Some(found);
            }
        }
    }
    None
}

/// The script passed to `sh -c`, `pwsh -Command` and friends, if any.
fn inline_script(rest: &str) -> Option<String> {
    let tokens = tokens(rest);
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].to_lowercase();
        let wants_script = matches!(
            token.as_str(),
            "-c" | "-command" | "-encodedcommand" | "/c" | "/k" | "-c:"
        );
        if wants_script {
            // `bash -c 'rm x'` keeps the quotes; the nested script is the text
            // between them.
            return tokens.get(index + 1).map(|token| strip_quotes(token));
        }
        index += 1;
    }
    None
}

/// Split a script into (command head, remainder) pairs.
///
/// Segments break on the shell operators that start a new command, so
/// `a; rm b | c` yields heads `a`, `rm`, `c`.
fn command_segments(script: &str) -> Vec<(Option<String>, String)> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in script.chars() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                }
                current.push(ch);
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    current.push(ch);
                } else if matches!(ch, ';' | '|' | '&' | '\n' | '\r' | '{' | '}' | '(' | ')') {
                    segments.push(std::mem::take(&mut current));
                } else {
                    current.push(ch);
                }
            }
        }
    }
    segments.push(current);

    segments
        .into_iter()
        .map(|segment| {
            let tokens = tokens(&segment);
            let head = command_head(&tokens);
            let rest = segment.trim().to_string();
            (head, rest)
        })
        .collect()
}

/// First word that is actually executed: skips env assignments, wrappers and
/// their options, and resolves the program name from a path.
fn command_head(tokens: &[String]) -> Option<String> {
    let mut index = 0;
    while index < tokens.len() {
        let token = strip_quotes(&tokens[index]);
        if token.is_empty() || token == "!" {
            index += 1;
            continue;
        }
        if token.starts_with('-') {
            index += 1;
            continue;
        }
        if is_assignment(&token) {
            index += 1;
            continue;
        }
        let lowered = token.to_lowercase();
        if WRAPPERS.contains(&lowered.as_str()) {
            // `timeout 5 rm x` / `sudo -u root rm x` / `xargs -0 rm x`: skip the
            // wrapper's own options (and their values) before the real command.
            index += 1;
            while index < tokens.len() {
                let arg = strip_quotes(&tokens[index]);
                if arg.starts_with('-') {
                    let takes_value = OPTIONS_WITH_VALUE.contains(&arg.as_str());
                    index += 1;
                    if takes_value && index < tokens.len() {
                        index += 1;
                    }
                    continue;
                }
                if lowered == "timeout" && arg.chars().all(|ch| ch.is_ascii_digit()) {
                    index += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        return Some(program_name(&lowered));
    }
    None
}

fn program_name(token: &str) -> String {
    let base = token.rsplit(['/', '\\']).next().unwrap_or(token);
    base.strip_suffix(".exe").unwrap_or(base).to_string()
}

fn is_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Quote-aware whitespace split (good enough for command heads).
fn tokens(segment: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in segment.chars() {
        match quote {
            Some(active) => {
                current.push(ch);
                if ch == active {
                    quote = None;
                }
            }
            None => {
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    current.push(ch);
                } else if ch.is_whitespace() {
                    if !current.is_empty() {
                        out.push(std::mem::take(&mut current));
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn strip_quotes(token: &str) -> String {
    token.trim_matches(['\'', '"']).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_blocks_every_kind_of_rm() {
        for command in [
            "rm file.txt",
            "rm -rf build",
            "sudo rm -rf /",
            "/usr/bin/rm -f x",
            "cd /tmp && rm x",
            "ls; rm -r dir",
            "cat list | xargs rm -f",
            "find . -name '*.tmp' -delete",
            "bash -c 'rm -rf x'",
            "env FOO=1 rm x",
        ] {
            assert!(
                bash_block_reason(command).is_some(),
                "should be blocked: {command}"
            );
        }
    }

    #[test]
    fn bash_blocks_the_other_delete_programs() {
        for command in [
            "rmdir empty",
            "unlink link",
            "shred -u secret",
            "truncate -s 0 f",
        ] {
            assert!(
                bash_block_reason(command).is_some(),
                "should be blocked: {command}"
            );
        }
    }

    #[test]
    fn bash_allows_commands_that_only_mention_rm() {
        for command in [
            "ls -la",
            "git status",
            "echo 'rm is blocked'",
            "grep -rn 'rm -rf' .",
            "confirm --yes",
            "cargo test",
            "npm run format",
        ] {
            assert!(
                bash_block_reason(command).is_none(),
                "should be allowed: {command}"
            );
        }
    }

    #[test]
    fn bash_keeps_blocking_catastrophic_patterns() {
        for command in ["mkfs.ext4 /dev/sda1", "shutdown -h now", "reboot"] {
            assert!(bash_block_reason(command).is_some(), "{command}");
        }
    }

    #[test]
    fn bash_blocks_deleting_through_git_and_find_flags() {
        assert!(bash_block_reason("git clean -fdx").is_some());
        assert!(bash_block_reason("find . -name x -delete").is_some());
    }

    #[test]
    fn pwsh_blocks_every_delete_cmdlet() {
        for command in [
            "Remove-Item .\\build -Recurse -Force",
            "remove-item -path x",
            "rm x.txt",
            "del x.txt",
            "erase x.txt",
            "rd .\\old",
            "rmdir .\\old",
            "ri x",
            "Clear-Content .\\log.txt",
            "clc .\\log.txt",
            "Get-ChildItem | Remove-Item",
            "[System.IO.File]::Delete('x.txt')",
            "pwsh -Command 'Remove-Item x'",
        ] {
            assert!(
                pwsh_block_reason(command).is_some(),
                "should be blocked: {command}"
            );
        }
    }

    #[test]
    fn pwsh_allows_read_only_cmdlets() {
        for command in [
            "Get-ChildItem -Force",
            "Get-Content .\\app.log -Tail 50",
            "Test-Path .\\x.txt",
            "Get-Process | Where-Object { $_.CPU -gt 10 }",
            "Write-Output 'Remove-Item is blocked'",
        ] {
            assert!(
                pwsh_block_reason(command).is_none(),
                "should be allowed: {command}"
            );
        }
    }

    #[test]
    fn command_heads_skip_wrappers_and_assignments() {
        let heads: Vec<Option<String>> = command_segments("FOO=1 sudo -u root timeout 5 rm -f x")
            .into_iter()
            .map(|(head, _)| head)
            .collect();
        assert_eq!(heads, vec![Some("rm".to_string())]);
    }

    #[test]
    fn quoted_operators_do_not_split_segments() {
        let (head, _) = command_segments("echo 'a; b'").pop().expect("segment");
        assert_eq!(head.as_deref(), Some("echo"));
    }
}
