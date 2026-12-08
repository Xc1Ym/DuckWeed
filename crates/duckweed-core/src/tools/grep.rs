//! grep tool: content search across files.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use super::truncate;

const DEFAULT_MAX_RESULTS: usize = 100;
const MAX_RESULTS_LIMIT: usize = 1000;
/// Long lines are clipped so one minified file cannot flood the output.
const LINE_PREVIEW_CHARS: usize = 300;
/// Very large files are skipped: they are rarely source and would dominate a scan.
const MAX_FILE_BYTES: usize = 8 * 1024 * 1024;
/// Version-control internals and build output are never worth scanning; the
/// caller can still search them by passing that directory as `path` directly.
const SKIPPED_DIRS: [&str; 2] = [".git", "target"];

/// Search `pattern` (a Rust `regex`) line by line under `path`.
///
/// The `include` filter is a case-sensitive substring match against the path
/// shown in the output (relative to the search root), which also covers
/// file-name suffix filters such as `.rs`. Binary, non-UTF-8, unreadable and
/// symlinked files are skipped silently so a scan never aborts halfway.
pub fn run(args: &Value) -> String {
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return "参数错误：缺少 pattern".to_string();
    };
    let regex = match Regex::new(pattern) {
        Ok(regex) => regex,
        Err(error) => return format!("正则表达式无效：{error}"),
    };
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let include = args
        .get("include")
        .and_then(Value::as_str)
        .filter(|include| !include.is_empty());
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_RESULTS_LIMIT);

    let root = Path::new(path);
    let metadata = match fs::metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => return format!("搜索失败：无法访问 {path}（{error}）"),
    };
    let files = if metadata.is_file() {
        vec![root.to_path_buf()]
    } else if metadata.is_dir() {
        collect_files(root)
    } else {
        return format!("搜索失败：{path} 不是普通文件或目录");
    };

    let mut matches: Vec<String> = Vec::new();
    let mut hit_limit = false;
    'files: for file in files {
        let shown = display_path(root, &file);
        if let Some(include) = include {
            if !shown.contains(include) {
                continue;
            }
        }
        let Ok(bytes) = fs::read(&file) else {
            continue;
        };
        if bytes.len() > MAX_FILE_BYTES || is_binary(&bytes) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            matches.push(format!("{shown}:{}: {}", index + 1, clip(line)));
            if matches.len() >= max_results {
                hit_limit = true;
                break 'files;
            }
        }
    }

    if matches.is_empty() {
        return "无匹配".to_string();
    }
    let mut result = matches.join("\n");
    if hit_limit {
        result.push_str(&format!("\n（已达 max_results={max_results} 上限）"));
    }
    truncate(&result)
}

/// Collect regular files under `root` without following symlinks.
fn collect_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            // Permission errors only skip the affected directory.
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        paths.sort();
        for path in paths {
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            // Skipping symlinks avoids loops and keeps the scan inside the root.
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                let skipped = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| SKIPPED_DIRS.contains(&name));
                if !skipped {
                    pending.push(path);
                }
            } else if metadata.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// Path shown in results: relative to the search root, or the given path when
/// the root itself is a single file.
fn display_path(root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file);
    let shown = if relative.as_os_str().is_empty() {
        file
    } else {
        relative
    };
    shown.to_string_lossy().replace('\\', "/")
}

/// Treat a NUL byte near the start as a binary-file marker.
fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8192)].contains(&0)
}

/// Keep one result line short while staying on char boundaries.
fn clip(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    if line.chars().count() <= LINE_PREVIEW_CHARS {
        return line.to_string();
    }
    let mut clipped: String = line.chars().take(LINE_PREVIEW_CHARS).collect();
    clipped.push('…');
    clipped
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::run;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "duckweed-grep-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn finds_matches_recursively() {
        let dir = temp_dir("recursive");
        std::fs::create_dir_all(dir.join("sub")).expect("create temp dir");
        std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").expect("write a.txt");
        std::fs::write(dir.join("sub").join("b.txt"), "gamma\nneedle alpha\n")
            .expect("write b.txt");

        let output = run(&json!({
            "pattern": "alpha",
            "path": dir.to_string_lossy(),
        }));

        assert!(output.contains("a.txt:1: alpha"), "{output}");
        assert!(output.contains("sub/b.txt:2: needle alpha"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn respects_include_filter() {
        let dir = temp_dir("include");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("lib.rs"), "needle\n").expect("write lib.rs");
        std::fs::write(dir.join("notes.md"), "needle\n").expect("write notes.md");

        let output = run(&json!({
            "pattern": "needle",
            "path": dir.to_string_lossy(),
            "include": ".rs",
        }));

        assert!(output.contains("lib.rs:1: needle"), "{output}");
        assert!(!output.contains("notes.md"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn respects_max_results() {
        let dir = temp_dir("limit");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("hits.txt"), "hit 0\nhit 1\nhit 2\nhit 3\n")
            .expect("write hits.txt");

        let output = run(&json!({
            "pattern": "hit",
            "path": dir.to_string_lossy(),
            "max_results": 2,
        }));

        assert_eq!(
            output.lines().filter(|line| line.contains(": hit")).count(),
            2,
            "{output}"
        );
        assert!(output.contains("max_results=2"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_no_match() {
        let dir = temp_dir("none");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("note.txt"), "hello\n").expect("write note.txt");

        let output = run(&json!({
            "pattern": "definitely-not-present",
            "path": dir.to_string_lossy(),
        }));

        assert_eq!(output, "无匹配");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_regex() {
        let output = run(&json!({"pattern": "("}));
        assert!(output.contains("正则表达式无效"), "{output}");
    }

    #[test]
    fn searches_single_file() {
        let dir = temp_dir("single");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, "first\nneedle here\n").expect("write note.txt");

        let output = run(&json!({
            "pattern": "needle",
            "path": path.to_string_lossy(),
        }));

        assert!(output.contains("note.txt:2: needle here"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
