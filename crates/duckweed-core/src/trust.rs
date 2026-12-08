//! Project trust: whether project-scoped executable configuration may load.
//!
//! A working directory can carry configuration that starts processes (MCP
//! servers), runs shell commands (hooks), loads plugins or injects skill
//! instructions. An agent that opens an arbitrary repository must not load that
//! content silently, so project scopes are only read after the user trusts the
//! directory — the same rule Pi and Claude Code apply.
//!
//! The decision is recorded per canonical workspace path together with a digest
//! of the protected files. Editing any of them invalidates the decision, so a
//! trusted repository cannot quietly add a server, hook or skill later. A
//! declined directory is remembered too (the tool keeps working, just without
//! the project-scoped resources), and `/trust forget` clears the decision.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Version of the on-disk trust file.
const VERSION: u64 = 1;
/// Files whose content participates in the trust digest.
const PROTECTED_FILES: &[&str] = &[".duckweed/mcp.json", ".duckweed/hooks.json"];
/// Project skill roots; only `SKILL.md` files participate in the digest.
const SKILL_ROOTS: &[&str] = &[".duckweed/skills", ".agents/skills"];
/// Deepest directory level searched under a skill root.
const MAX_SKILL_DEPTH: usize = 4;

/// One saved decision for a workspace, keyed to the digest it was made for.
#[derive(Clone, Debug)]
struct StoredDecision {
    digest: String,
    trusted: bool,
}

/// What a trust decision covers for one workspace.
#[derive(Clone, Debug)]
pub struct ProjectTrust {
    workspace: PathBuf,
    digest: String,
    trusted: bool,
    declined: bool,
    /// Whether a decision for the current digest exists (trusted or declined).
    decided: bool,
    /// Project-scoped resources that would load if trusted.
    resources: Vec<String>,
}

impl ProjectTrust {
    /// Decide from saved state; never fails (an unreadable store is untrusted).
    pub fn evaluate(workspace: &Path, home: &Path) -> Self {
        let workspace = canonical(workspace);
        let resources = protected_resources(&workspace);
        let digest = digest_of(&workspace);
        if resources.is_empty() {
            return Self {
                workspace,
                digest,
                trusted: true,
                declined: false,
                decided: true,
                resources,
            };
        }
        let saved = read_store(&store_path(home));
        let decision = saved
            .get(&workspace.to_string_lossy().to_string())
            .filter(|entry| entry.digest == digest);
        Self {
            workspace,
            digest,
            trusted: decision.is_some_and(|entry| entry.trusted),
            declined: decision.is_some_and(|entry| !entry.trusted),
            decided: decision.is_some(),
            resources,
        }
    }

    /// An untrusted decision for an empty workspace.
    ///
    /// Used by the empty service set (tests, `--plain`), where nothing is
    /// loaded from disk at all.
    pub(crate) fn untrusted() -> Self {
        Self {
            workspace: PathBuf::new(),
            digest: String::new(),
            trusted: false,
            declined: false,
            decided: true,
            resources: Vec::new(),
        }
    }

    pub fn trusted(&self) -> bool {
        self.trusted
    }

    /// Whether the workspace carries anything trust-gated.
    pub fn needs_trust(&self) -> bool {
        !self.resources.is_empty()
    }

    /// Whether startup should ask for a decision.
    ///
    /// A workspace without project-scoped resources never prompts, and a
    /// decision recorded for the current digest is not asked again. Editing a
    /// protected file changes the digest and re-opens the question.
    pub fn needs_prompt(&self) -> bool {
        self.needs_trust() && !self.decided
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn resources(&self) -> &[String] {
        &self.resources
    }

    /// Chinese status block for `/trust`.
    pub fn status(&self) -> String {
        let state = if self.trusted {
            "已信任"
        } else if self.declined {
            "未信任（已选择不加载）"
        } else {
            "未信任"
        };
        let mut out = format!("项目信任：{state}\n工作区：{}", self.workspace.display());
        if self.resources.is_empty() {
            out.push_str("\n该项目没有需要信任的项目级资源（MCP 服务器 / Hooks / 插件 / 技能）。");
            return out;
        }
        out.push_str("\n需要信任的项目级资源：");
        for resource in &self.resources {
            out.push_str(&format!("\n  - {resource}"));
        }
        out.push_str("\n未信任时这些资源不会加载，其他功能正常。");
        if self.trusted {
            out.push_str("\n项目配置改动后需要重新确认；`/trust forget` 撤销信任。");
        } else if self.declined {
            out.push_str(
                "\n你此前选择了不加载。需要启用时执行 `/trust` 两次（第二次为确认），\
                 之后重启会话或继续使用即可。",
            );
        } else {
            out.push_str(
                "\n启动时会询问是否信任本项目；也可以执行 `/trust` 两次（第二次为确认）立即启用。",
            );
        }
        out
    }
}

/// Save a positive trust decision for the workspace.
pub fn trust(workspace: &Path, home: &Path) -> Result<ProjectTrust, String> {
    let mut trust = ProjectTrust::evaluate(workspace, home);
    if trust.resources.is_empty() {
        return Ok(trust);
    }
    let mut store = read_store(&store_path(home));
    store.insert(
        trust.workspace.to_string_lossy().to_string(),
        StoredDecision {
            digest: trust.digest.clone(),
            trusted: true,
        },
    );
    write_store(&store_path(home), &store)?;
    trust.trusted = true;
    trust.declined = false;
    trust.decided = true;
    Ok(trust)
}

/// Remember that the user chose not to load the project-scoped resources.
///
/// The directory keeps working; only the gated content stays out. Remembering
/// the answer avoids asking on every launch, and the digest makes a later edit
/// to the protected files ask again.
pub fn decline(workspace: &Path, home: &Path) -> Result<ProjectTrust, String> {
    let mut trust = ProjectTrust::evaluate(workspace, home);
    if trust.resources.is_empty() {
        return Ok(trust);
    }
    let mut store = read_store(&store_path(home));
    store.insert(
        trust.workspace.to_string_lossy().to_string(),
        StoredDecision {
            digest: trust.digest.clone(),
            trusted: false,
        },
    );
    write_store(&store_path(home), &store)?;
    trust.trusted = false;
    trust.declined = true;
    trust.decided = true;
    Ok(trust)
}

/// Revoke the trust decision for the workspace.
pub(crate) fn forget(workspace: &Path, home: &Path) -> Result<ProjectTrust, String> {
    let mut trust = ProjectTrust::evaluate(workspace, home);
    let mut store = read_store(&store_path(home));
    store.remove(&trust.workspace.to_string_lossy().to_string());
    write_store(&store_path(home), &store)?;
    trust.trusted = trust.resources.is_empty();
    trust.declined = false;
    trust.decided = trust.resources.is_empty();
    Ok(trust)
}

fn store_path(home: &Path) -> PathBuf {
    home.join(".duckweed").join("trusted_projects.json")
}

fn canonical(workspace: &Path) -> PathBuf {
    std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf())
}

/// Project files whose content participates in the trust digest.
fn protected_files(workspace: &Path) -> Vec<String> {
    let mut files: Vec<String> = PROTECTED_FILES
        .iter()
        .filter(|relative| workspace.join(relative).is_file())
        .map(|relative| (*relative).to_string())
        .collect();
    files.extend(plugin_manifests(workspace));
    files.extend(skill_files(workspace));
    files.sort();
    files
}

/// Human-readable list of what would load after trusting.
fn protected_resources(workspace: &Path) -> Vec<String> {
    let mut resources: Vec<String> = PROTECTED_FILES
        .iter()
        .filter(|relative| workspace.join(relative).is_file())
        .map(|relative| (*relative).to_string())
        .collect();
    resources.extend(plugin_manifests(workspace));
    let skill_files = skill_files(workspace);
    for root in SKILL_ROOTS {
        let prefix = format!("{root}/");
        if skill_files.iter().any(|file| file.starts_with(&prefix)) {
            resources.push(prefix);
        }
    }
    resources
}

fn plugin_manifests(workspace: &Path) -> Vec<String> {
    let plugins = workspace.join(".duckweed").join("plugins");
    let Ok(entries) = std::fs::read_dir(&plugins) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().join("plugin.json").is_file())
        .filter(|entry| entry.path().is_dir())
        .map(|entry| {
            format!(
                ".duckweed/plugins/{}/plugin.json",
                entry.file_name().to_string_lossy()
            )
        })
        .collect();
    names.sort();
    names
}

/// `SKILL.md` files under the project skill roots, relative to the workspace.
fn skill_files(workspace: &Path) -> Vec<String> {
    let mut files = Vec::new();
    for root in SKILL_ROOTS {
        collect_skill_files(&workspace.join(root), root, 0, &mut files);
    }
    files.sort();
    files
}

fn collect_skill_files(dir: &Path, relative: &str, depth: usize, files: &mut Vec<String>) {
    if depth > MAX_SKILL_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        // Symlinks are skipped: following them could leave the workspace or
        // loop, and a skill is expected to live inside the project.
        if kind.is_file() {
            if entry.file_name() == "SKILL.md" {
                files.push(format!(
                    "{relative}/{}",
                    entry.file_name().to_string_lossy()
                ));
            }
        } else if kind.is_dir() {
            collect_skill_files(
                &entry.path(),
                &format!("{relative}/{}", entry.file_name().to_string_lossy()),
                depth + 1,
                files,
            );
        }
    }
}

/// Stable digest over the protected files, so edits invalidate trust.
fn digest_of(workspace: &Path) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for resource in protected_files(workspace) {
        feed(resource.as_bytes());
        feed(b"\0");
        let path = workspace.join(&resource);
        if let Ok(text) = std::fs::read(&path) {
            feed(&text);
        }
        feed(b"\0");
    }
    format!("{hash:016x}")
}

fn read_store(path: &Path) -> BTreeMap<String, StoredDecision> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Default::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Default::default();
    };
    value
        .get("projects")
        .and_then(serde_json::Value::as_object)
        .map(|projects| {
            projects
                .iter()
                .filter_map(|(path, entry)| {
                    // Older files stored the digest as a plain string (a
                    // positive decision); objects carry both fields.
                    if let Some(digest) = entry.as_str() {
                        return Some((
                            path.clone(),
                            StoredDecision {
                                digest: digest.to_string(),
                                trusted: true,
                            },
                        ));
                    }
                    // A declined decision uses a different key so an older
                    // binary cannot mistake it for a positive one.
                    if let Some(digest) = entry.get("digest").and_then(serde_json::Value::as_str) {
                        let trusted = entry
                            .get("trusted")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(true);
                        return Some((
                            path.clone(),
                            StoredDecision {
                                digest: digest.to_string(),
                                trusted,
                            },
                        ));
                    }
                    let digest = entry
                        .get("declined_digest")
                        .and_then(serde_json::Value::as_str)?;
                    Some((
                        path.clone(),
                        StoredDecision {
                            digest: digest.to_string(),
                            trusted: false,
                        },
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn write_store(path: &Path, projects: &BTreeMap<String, StoredDecision>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("创建信任配置目录失败：{error}"))?;
    }
    let map: serde_json::Map<String, serde_json::Value> = projects
        .iter()
        .map(|(path, decision)| {
            let entry = if decision.trusted {
                serde_json::json!({
                    "digest": decision.digest,
                    "trusted": true,
                    "updated_at": crate::session::now_secs(),
                })
            } else {
                serde_json::json!({
                    "declined_digest": decision.digest,
                    "trusted": false,
                    "updated_at": crate::session::now_secs(),
                })
            };
            (path.clone(), entry)
        })
        .collect();
    let document = serde_json::json!({ "version": VERSION, "projects": map });
    let text = serde_json::to_string_pretty(&document)
        .map_err(|error| format!("序列化信任配置失败：{error}"))?;
    std::fs::write(path, text).map_err(|error| format!("写入信任配置失败：{error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "duckweed-trust-{}-{name}-{}",
            std::process::id(),
            crate::session::now_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn skill(workspace: &Path, name: &str, body: &str) {
        let dir = workspace.join(".duckweed").join("skills").join(name);
        std::fs::create_dir_all(&dir).expect("skill dir");
        std::fs::write(dir.join("SKILL.md"), body).expect("skill");
    }

    #[test]
    fn workspace_without_protected_resources_is_trusted() {
        let workspace = temp_dir("empty");
        let home = temp_dir("empty-home");
        let trust = ProjectTrust::evaluate(&workspace, &home);
        assert!(trust.trusted());
        assert!(!trust.needs_trust());
        assert!(!trust.needs_prompt());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn project_resources_start_undecided_and_can_be_trusted() {
        let workspace = temp_dir("ws");
        let home = temp_dir("home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("dirs");
        std::fs::write(workspace.join(".duckweed/mcp.json"), "{\"mcpServers\":{}}").expect("mcp");
        let trust = ProjectTrust::evaluate(&workspace, &home);
        assert!(!trust.trusted());
        assert!(trust.needs_trust());
        assert!(trust.needs_prompt(), "a new workspace asks once");
        assert!(trust.status().contains("未信任"));

        let trusted = trust_workspace(&workspace, &home);
        assert!(trusted.trusted());
        assert!(!trusted.needs_prompt());
        // A second evaluation reads the saved decision.
        let saved = ProjectTrust::evaluate(&workspace, &home);
        assert!(saved.trusted());
        assert!(!saved.needs_prompt());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn declining_is_remembered_and_does_not_prompt_again() {
        let workspace = temp_dir("decline");
        let home = temp_dir("decline-home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("dirs");
        std::fs::write(workspace.join(".duckweed/hooks.json"), "{}").expect("hooks");
        assert!(ProjectTrust::evaluate(&workspace, &home).needs_prompt());

        let declined = decline(&workspace, &home).expect("decline");
        assert!(!declined.trusted());
        assert!(declined.declined);
        assert!(!declined.needs_prompt());

        let saved = ProjectTrust::evaluate(&workspace, &home);
        assert!(saved.declined);
        assert!(!saved.trusted());
        assert!(!saved.needs_prompt());
        assert!(saved.status().contains("已选择不加载"));
        let raw = std::fs::read_to_string(store_path(&home)).expect("store");
        assert!(raw.contains("declined_digest"), "{raw}");
        assert!(
            !raw.contains("\"digest\""),
            "an older binary must not read a decline as trust: {raw}"
        );
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn editing_a_protected_file_requires_trust_again() {
        let workspace = temp_dir("edit");
        let home = temp_dir("edit-home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("dirs");
        std::fs::write(workspace.join(".duckweed/hooks.json"), "{\"hooks\":{}}").expect("hooks");
        assert!(trust_workspace(&workspace, &home).trusted());
        std::fs::write(
            workspace.join(".duckweed/hooks.json"),
            "{\"hooks\":{\"PreToolUse\":[]}}",
        )
        .expect("hooks");
        let trust = ProjectTrust::evaluate(&workspace, &home);
        assert!(!trust.trusted());
        assert!(trust.needs_prompt(), "an edited file asks again");
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn project_skills_are_protected() {
        let workspace = temp_dir("skills");
        let home = temp_dir("skills-home");
        skill(&workspace, "deploy", "---\nname: deploy\n---\nrun it");
        let trust = ProjectTrust::evaluate(&workspace, &home);
        assert!(trust.needs_prompt());
        assert!(trust.resources().iter().any(|r| r == ".duckweed/skills/"));
        assert!(trust.status().contains("skills"));

        assert!(trust_workspace(&workspace, &home).trusted());
        skill(
            &workspace,
            "deploy",
            "---\nname: deploy\n---\nrun something else",
        );
        let edited = ProjectTrust::evaluate(&workspace, &home);
        assert!(!edited.trusted());
        assert!(edited.needs_prompt());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn forgetting_revokes_trust_and_reopens_the_prompt() {
        let workspace = temp_dir("forget");
        let home = temp_dir("forget-home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("dirs");
        std::fs::write(workspace.join(".duckweed/mcp.json"), "{}").expect("mcp");
        assert!(trust_workspace(&workspace, &home).trusted());
        let trust = forget(&workspace, &home).expect("forget");
        assert!(!trust.trusted());
        let saved = ProjectTrust::evaluate(&workspace, &home);
        assert!(!saved.trusted());
        assert!(saved.needs_prompt());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn plugin_manifests_are_protected() {
        let workspace = temp_dir("plugin");
        let home = temp_dir("plugin-home");
        let plugin = workspace.join(".duckweed").join("plugins").join("kit");
        std::fs::create_dir_all(&plugin).expect("dirs");
        std::fs::write(plugin.join("plugin.json"), "{\"name\":\"kit\"}").expect("manifest");
        let trust = ProjectTrust::evaluate(&workspace, &home);
        assert!(!trust.trusted());
        assert!(trust.status().contains("plugin.json"), "{}", trust.status());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_old_string_store_format_still_reads_as_trusted() {
        let workspace = temp_dir("legacy");
        let home = temp_dir("legacy-home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("dirs");
        std::fs::write(workspace.join(".duckweed/mcp.json"), "{}").expect("mcp");
        let digest = digest_of(&canonical(&workspace));
        let path = store_path(&home);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "projects": { canonical(&workspace).to_string_lossy(): digest }
            })
            .to_string(),
        )
        .expect("store");
        assert!(ProjectTrust::evaluate(&workspace, &home).trusted());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn trust_workspace(workspace: &Path, home: &Path) -> ProjectTrust {
        trust(workspace, home).expect("trust")
    }
}
