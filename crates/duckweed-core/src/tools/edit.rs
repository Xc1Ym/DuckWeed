//! edit tool: exact string replacement in a file.

use std::path::Path;

use serde_json::Value;

/// Replace `old_string` with `new_string` in the target UTF-8 file.
///
/// Without `replace_all` the match must be unique; changing the first of
/// several matches silently would be surprising, so the caller has to provide
/// more context or opt into replacing all occurrences.
pub fn run(args: &Value) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return "参数错误：缺少 path".to_string();
    };
    let Some(old_string) = args.get("old_string").and_then(Value::as_str) else {
        return "参数错误：缺少 old_string".to_string();
    };
    let Some(new_string) = args.get("new_string").and_then(Value::as_str) else {
        return "参数错误：缺少 new_string".to_string();
    };
    if old_string.is_empty() {
        return "参数错误：old_string 不能为空字符串".to_string();
    }
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let target = Path::new(path);
    if target.is_dir() {
        return format!("编辑失败：{path} 是目录，不是文件");
    }
    let original = match std::fs::read_to_string(target) {
        Ok(original) => original,
        Err(error) => return format!("读取失败：{path}（{error}）"),
    };

    let count = original.matches(old_string).count();
    if count == 0 {
        return format!("未找到匹配：{path} 中不存在 old_string 指定的内容");
    }
    if count > 1 && !replace_all {
        return format!(
            "匹配到 {count} 处，未做修改：请提供更长的上下文使匹配唯一，或设置 replace_all=true 替换全部"
        );
    }

    let updated = if replace_all {
        original.replace(old_string, new_string)
    } else {
        original.replacen(old_string, new_string, 1)
    };
    let replaced = if replace_all { count } else { 1 };
    if let Err(error) = std::fs::write(target, updated) {
        return format!("写入失败：{path}（{error}）");
    }
    format!("已修改 {path}：替换 {replaced} 处")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::run;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "duckweed-edit-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn replaces_single_occurrence() {
        let dir = temp_dir("single");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, "hello world\nhello rust\n").expect("write temp file");

        let output = run(&json!({
            "path": path.to_string_lossy(),
            "old_string": "world",
            "new_string": "duckweed",
        }));

        assert!(output.contains("已修改"), "{output}");
        assert!(output.contains("替换 1 处"), "{output}");
        let updated = std::fs::read_to_string(&path).expect("read temp file");
        assert_eq!(updated, "hello duckweed\nhello rust\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_ambiguous_match_without_replace_all() {
        let dir = temp_dir("ambiguous");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, "hello\nhello\n").expect("write temp file");

        let output = run(&json!({
            "path": path.to_string_lossy(),
            "old_string": "hello",
            "new_string": "hi",
        }));

        assert!(output.contains("匹配到 2 处"), "{output}");
        assert!(output.contains("replace_all=true"), "{output}");
        let unchanged = std::fs::read_to_string(&path).expect("read temp file");
        assert_eq!(unchanged, "hello\nhello\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_all_replaces_every_occurrence() {
        let dir = temp_dir("all");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("note.txt");
        std::fs::write(&path, "a\nb\na\nb\na\n").expect("write temp file");

        let output = run(&json!({
            "path": path.to_string_lossy(),
            "old_string": "a",
            "new_string": "x",
            "replace_all": true,
        }));

        assert!(output.contains("替换 3 处"), "{output}");
        let updated = std::fs::read_to_string(&path).expect("read temp file");
        assert_eq!(updated, "x\nb\nx\nb\nx\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_missing_file() {
        let dir = temp_dir("missing");
        let path = dir.join("absent.txt");

        let output = run(&json!({
            "path": path.to_string_lossy(),
            "old_string": "a",
            "new_string": "b",
        }));

        assert!(output.contains("读取失败"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reports_missing_argument() {
        let output = run(&json!({"path": "note.txt"}));
        assert!(output.contains("参数错误"), "{output}");
    }
}
