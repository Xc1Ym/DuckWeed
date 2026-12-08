//! Skills: discover `SKILL.md` packages, advertise them cheaply, load on demand.
//!
//! Follows the Agent Skills layout that Claude Code and pi use, so the same
//! skill directories work here: a folder containing `SKILL.md` with YAML
//! frontmatter (`name`, `description`, optional `disable-model-invocation`).
//!
//! Progressive disclosure: the system prompt only carries name + description +
//! path; the full instructions are read when the model calls the `skill` tool or
//! the user runs `/skill <name>`. Disabling a skill removes it from both the
//! prompt and the tool, and the choice is remembered in
//! `~/.duckweed/skills.json`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Value};

/// Directories searched for skills, project first (a project skill overrides a
/// user skill with the same name).
const PROJECT_DIRS: &[&str] = &[".duckweed/skills", ".agents/skills"];
const USER_DIRS: &[&str] = &[".duckweed/skills", ".agents/skills"];

/// Deepest directory level searched below a skills root.
const MAX_DEPTH: usize = 4;

/// Slash commands already owned by the harness. A skill or plugin command must
/// not shadow them, otherwise typing `/help` could invoke user content.
pub(crate) fn is_reserved_command(name: &str) -> bool {
    const RESERVED: &[&str] = &[
        "help", "clear", "resume", "model", "provider", "think", "cost", "compact", "copy",
        "skill", "mode", "mcp", "hooks", "plugin", "memory", "tasks", "trust", "quit", "exit",
    ];
    RESERVED.contains(&name)
}

/// Where a newly installed skill is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillScope {
    /// `<workspace>/.duckweed/skills` — travels with the project.
    Project,
    /// `~/.duckweed/skills` — available in every project.
    Global,
}

impl SkillScope {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Project => "项目",
            Self::Global => "全局",
        }
    }

    /// Parse `project` / `global` (also `user`, `-g`/`-p` handled by the CLI).
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "project" | "local" | "workspace" | "项目" | "当前目录" => Some(Self::Project),
            "global" | "user" | "全局" | "用户" => Some(Self::Global),
            _ => None,
        }
    }

    fn root(self, workspace: &Path, home: &Path) -> PathBuf {
        match self {
            Self::Project => workspace.join(".duckweed").join("skills"),
            Self::Global => home.join(".duckweed").join("skills"),
        }
    }
}

/// Where a skill came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillSource {
    Project,
    User,
    Plugin,
}

impl SkillSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "项目",
            Self::User => "用户",
            Self::Plugin => "插件",
        }
    }
}

/// One discovered skill.
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Full `SKILL.md` text, including frontmatter (the model may need it).
    pub body: String,
    /// Directory holding `SKILL.md`; relative paths in the body resolve here.
    pub dir: PathBuf,
    pub source: SkillSource,
    /// `disable-model-invocation: true` keeps it out of the prompt but the user
    /// can still run it explicitly.
    pub model_invocable: bool,
    pub enabled: bool,
    /// Environment pairs from the frontmatter `env:` block.
    pub env: BTreeMap<String, String>,
    /// `argument-hint`: placeholder shown next to the command.
    pub argument_hint: String,
    /// `when_to_use`: extra routing text for the model.
    pub when_to_use: Option<String>,
    /// `allowed-tools`: pre-approved while this skill is active.
    pub allowed_tools: Vec<String>,
    /// `disallowed-tools`: blocked while this skill is active.
    pub disallowed_tools: Vec<String>,
    /// `user-invocable: false` hides it from `/skill <name>`.
    pub user_invocable: bool,
    /// How often this skill was loaded in this session.
    pub usage: u64,
}

impl Skill {
    pub(crate) fn path(&self) -> PathBuf {
        self.dir.join("SKILL.md")
    }

    /// One-line entry for the prompt: cheap enough to keep in every request.
    fn prompt_line(&self) -> String {
        let mut line = format!("- `{}`：{}", self.name, self.description);
        if let Some(when) = &self.when_to_use {
            line.push_str(&format!("（适用：{when}）"));
        }
        line.push_str(&format!("（目录：{}）", self.dir.display()));
        line
    }
}

/// Discovered skills plus their enabled/disabled state.
#[derive(Debug, Default)]
pub struct SkillRegistry {
    skills: Vec<Skill>,
    /// Persisted overrides: name → enabled.
    overrides: BTreeMap<String, bool>,
    state_path: PathBuf,
    /// Workspace root, used when installing a new skill.
    workspace: PathBuf,
    /// Skill loaded for the current turn, if any (drives tool rules).
    active: Option<String>,
    /// Extra skill roots contributed by plugins.
    extra_roots: Vec<PathBuf>,
    /// Project-scoped skills load only when the workspace is trusted.
    project_trusted: bool,
}

impl SkillRegistry {
    /// Empty registry, used before the workspace is known and in tests.
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    /// Testable loader with an explicit trust decision.
    pub fn load_with_trust(
        workspace: &Path,
        state_path: &Path,
        home: &Path,
        project_trusted: bool,
    ) -> Self {
        let overrides = read_state(state_path);
        let mut registry = Self {
            skills: Vec::new(),
            overrides,
            state_path: state_path.to_path_buf(),
            workspace: workspace.to_path_buf(),
            active: None,
            extra_roots: Vec::new(),
            project_trusted,
        };
        registry.rescan(workspace, home);
        registry
    }

    /// Re-read the directories; keeps the enable/disable overrides.
    pub(crate) fn rescan(&mut self, workspace: &Path, home: &Path) {
        let mut found: Vec<Skill> = Vec::new();
        // Project first so a project skill wins on a name clash; an untrusted
        // workspace contributes none (a skill body is instructions to follow).
        let project_dirs: &[&str] = if self.project_trusted {
            PROJECT_DIRS
        } else {
            &[]
        };
        for relative in project_dirs {
            scan_root(
                &workspace.join(relative),
                SkillSource::Project,
                0,
                &mut found,
            );
        }
        for relative in USER_DIRS {
            scan_root(&home.join(relative), SkillSource::User, 0, &mut found);
        }
        // Plugin roots come last so a project or user skill wins a name clash.
        for root in &self.extra_roots {
            scan_root(root, SkillSource::Plugin, 0, &mut found);
        }
        let mut seen: Vec<String> = Vec::new();
        found.retain(|skill| {
            if seen.contains(&skill.name) {
                return false;
            }
            seen.push(skill.name.clone());
            true
        });
        found.sort_by(|left, right| left.name.cmp(&right.name));
        for skill in &mut found {
            skill.enabled = self.overrides.get(&skill.name).copied().unwrap_or(true);
        }
        self.skills = found;
    }

    /// Set the plugin-contributed skill roots and the trust decision, then
    /// re-scan.
    pub(crate) fn set_extra_roots(&mut self, roots: Vec<PathBuf>, home: &Path, trusted: bool) {
        let workspace = self.workspace.clone();
        self.extra_roots = roots;
        self.project_trusted = trusted;
        self.rescan(&workspace, home);
    }

    pub fn list(&self) -> &[Skill] {
        &self.skills
    }

    pub fn get(&self, name: &str) -> Option<&Skill> {
        self.skills.iter().find(|skill| skill.name == name)
    }

    pub(crate) fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Enable or disable one skill and remember it.
    pub fn set_enabled(&mut self, name: &str, enabled: bool) -> bool {
        let Some(skill) = self.skills.iter_mut().find(|skill| skill.name == name) else {
            return false;
        };
        skill.enabled = enabled;
        self.overrides.insert(name.to_string(), enabled);
        self.save_state();
        true
    }

    fn save_state(&self) {
        if self.state_path.as_os_str().is_empty() {
            return;
        }
        if let Some(parent) = self.state_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let disabled: Vec<&str> = self
            .overrides
            .iter()
            .filter(|(_, enabled)| !**enabled)
            .map(|(name, _)| name.as_str())
            .collect();
        let body = json!({ "disabled": disabled });
        if let Ok(text) = serde_json::to_string_pretty(&body) {
            let _ = fs::write(&self.state_path, text);
        }
    }

    /// Prompt section listing what the model may load. `None` when nothing is
    /// advertised, so a skill-less session pays no tokens.
    pub(crate) fn prompt_block(&self) -> Option<String> {
        let advertised: Vec<&Skill> = self
            .skills
            .iter()
            .filter(|skill| skill.enabled && skill.model_invocable)
            .collect();
        if advertised.is_empty() {
            return None;
        }
        let mut block = String::from(
            "\n\n## 技能（Skills）\n\n\
             下面是可以加载的技能。任务匹配时先用 `skill` 工具读取它的完整说明，再按说明执行；\
             不要只凭描述猜测内容，也不要假装已经加载。\n\
             用户给出 SKILL.md 的 URL 并让你安装时，用 `skill_install` 工具安装（默认装到当前工作区；\
             用户明确要求“全局/所有项目可用”时传 scope=global），装好后用 `skill` 读取；\
             不要在回复里声称客户端不支持技能。\n",
        );
        for skill in advertised {
            block.push_str(&skill.prompt_line());
            block.push('\n');
        }
        Some(block)
    }

    /// Load one skill: marks it active, counts the use and expands
    /// `$ARGUMENTS` in the body.
    pub fn activate(&mut self, name: &str, arguments: &str) -> String {
        let body = self.load_body_with_args(name, arguments);
        if let Some(skill) = self.skills.iter_mut().find(|skill| skill.name == name) {
            skill.usage += 1;
            self.active = Some(name.to_string());
        }
        body
    }

    /// The skill loaded for this turn, if any.
    pub(crate) fn active(&self) -> Option<&Skill> {
        let name = self.active.as_ref()?;
        self.get(name)
    }

    pub fn clear_active(&mut self) {
        self.active = None;
    }

    /// Tool rule from the active skill: `Some(true)` pre-approves, `Some(false)`
    /// blocks, `None` leaves the normal permission flow in charge.
    pub(crate) fn active_tool_rule(&self, tool: &str) -> Option<bool> {
        let skill = self.active()?;
        if skill
            .disallowed_tools
            .iter()
            .any(|pattern| tool_matches(pattern, tool))
        {
            return Some(false);
        }
        if skill
            .allowed_tools
            .iter()
            .any(|pattern| tool_matches(pattern, tool))
        {
            return Some(true);
        }
        None
    }

    /// Remove a skill directory. Only paths inside a known skills root can be
    /// deleted, so a crafted name cannot remove arbitrary files.
    pub fn uninstall(&mut self, name: &str) -> Result<String, String> {
        let Some(skill) = self.get(name).cloned() else {
            return Err(format!("没有名为 {name} 的技能"));
        };
        let roots = self.skill_roots();
        if !roots.iter().any(|root| skill.dir.starts_with(root)) {
            return Err(format!(
                "拒绝删除技能目录（不在技能目录内）：{}",
                skill.dir.display()
            ));
        }
        fs::remove_dir_all(&skill.dir)
            .map_err(|error| format!("删除失败：{error}（{}）", skill.dir.display()))?;
        self.overrides.remove(name);
        self.save_state();
        let workspace = self.workspace.clone();
        self.rescan(&workspace, &home_dir());
        Ok(format!(
            "已卸载技能 {name}（删除了 {}）",
            skill.dir.display()
        ))
    }

    /// Roots that skills are discovered from, for the uninstall safety check.
    fn skill_roots(&self) -> Vec<PathBuf> {
        let home = home_dir();
        let mut roots: Vec<PathBuf> = PROJECT_DIRS
            .iter()
            .map(|relative| self.workspace.join(relative))
            .collect();
        roots.extend(USER_DIRS.iter().map(|relative| home.join(relative)));
        roots
    }

    /// Render the `skill` tool result: the full instructions of one skill.
    #[cfg(test)]
    pub(crate) fn load_body(&self, name: &str) -> String {
        self.load_body_with_args(name, "")
    }

    /// Same as [`Self::load_body`] but substitutes `$ARGUMENTS`.
    pub(crate) fn load_body_with_args(&self, name: &str, arguments: &str) -> String {
        let Some(skill) = self.get(name) else {
            let names: Vec<&str> = self
                .skills
                .iter()
                .filter(|skill| skill.enabled)
                .map(|skill| skill.name.as_str())
                .collect();
            return format!(
                "未知技能：{name}。可用技能：{}",
                if names.is_empty() {
                    "（无）".to_string()
                } else {
                    names.join("、")
                }
            );
        };
        if !skill.enabled {
            return format!("技能 {name} 已被禁用；请让用户用 /skill 启用后再试。");
        }
        let mut out = format!(
            "【技能 {name}】\n文件：{}\n目录：{}",
            skill.path().display(),
            skill.dir.display()
        );
        if !skill.env.is_empty() {
            out.push_str("\n环境配置（本次任务请使用这些值）：");
            for (key, value) in &skill.env {
                out.push_str(&format!("\n{key}={value}"));
            }
        }
        let body = if arguments.trim().is_empty() {
            skill.body.trim().to_string()
        } else {
            skill.body.replace("$ARGUMENTS", arguments.trim())
        };
        out.push_str(&format!("\n\n{body}"));
        out
    }

    /// Human-readable list for `/skill list` and the panel.
    pub fn list_lines(&self) -> Vec<String> {
        if self.skills.is_empty() {
            return vec![
                "没有发现技能。".to_string(),
                "把技能放到 `.duckweed/skills/<名字>/SKILL.md` 或 `~/.duckweed/skills/<名字>/SKILL.md`。"
                    .to_string(),
            ];
        }
        self.skills
            .iter()
            .map(|skill| {
                format!(
                    "{} {}（{}，{}）{} · 本次加载 {} 次",
                    if skill.enabled { "[x]" } else { "[ ]" },
                    skill.name,
                    skill.source.label(),
                    skill.dir.display(),
                    if skill.model_invocable {
                        ""
                    } else {
                        " · 仅手动"
                    },
                    skill.usage
                )
            })
            .collect()
    }
}

/// Install a skill from a `SKILL.md` URL into the workspace.
///
/// Returns a short status line for the caller. The file lands in
/// `<workspace>/.duckweed/skills/<name>/SKILL.md`, which is inside the
/// workspace, so the permission model still applies.
pub(crate) async fn install_from_url(
    registry: &std::sync::Arc<std::sync::Mutex<SkillRegistry>>,
    url: &str,
    requested_name: Option<&str>,
    scope: SkillScope,
) -> Result<String, String> {
    install_from_url_with(registry, url, requested_name, scope, &home_dir()).await
}

/// Testable variant with an explicit home directory.
pub(crate) async fn install_from_url_with(
    registry: &std::sync::Arc<std::sync::Mutex<SkillRegistry>>,
    url: &str,
    requested_name: Option<&str>,
    scope: SkillScope,
    home: &Path,
) -> Result<String, String> {
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err("安装技能需要一个 http(s) 链接".to_string());
    }
    let fetched = fetch_skill(url).await?;
    let (front, _) = split_frontmatter(&fetched.skill_md);
    if !fetched.skill_md.trim_start().starts_with("---") {
        return Err("下载内容不是 SKILL.md（缺少 frontmatter）".to_string());
    }
    if front
        .get("description")
        .map(|value| value.trim().is_empty())
        .unwrap_or(true)
    {
        return Err("SKILL.md 缺少 description，无法路由".to_string());
    }
    let raw_name = requested_name
        .map(str::to_string)
        .or_else(|| front.get("name").cloned())
        .or(fetched.name_hint.clone())
        .unwrap_or_else(|| {
            url.rsplit('/')
                .find(|segment| !segment.is_empty() && *segment != "SKILL.md")
                .unwrap_or("skill")
                .trim_end_matches(".skill.md")
                .trim_end_matches(".md")
                .to_string()
        });
    let name = sanitize_skill_name(&raw_name);
    if name.is_empty() {
        return Err("无法从链接推导技能名，请用 name 指定".to_string());
    }

    let workspace = {
        let registry = registry
            .lock()
            .map_err(|_| "技能注册表不可用".to_string())?;
        registry.workspace().to_path_buf()
    };
    let dir = scope.root(&workspace, home).join(&name);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|error| format!("覆盖旧版本失败：{error}"))?;
    }
    write_skill_files(&dir, &fetched.files)?;

    // Rescan so the new skill is usable immediately.
    let mut registry = registry
        .lock()
        .map_err(|_| "技能注册表不可用".to_string())?;
    registry.rescan(&workspace, home);
    let env_count = registry
        .get(&name)
        .map(|skill| skill.env.len())
        .unwrap_or(0);
    let mut message = format!(
        "已安装技能 {name} 到{}目录 {}（{} 个文件，已启用，可直接用 skill 工具加载）",
        scope.label(),
        dir.join("SKILL.md").display(),
        fetched.files.len()
    );
    if env_count > 0 {
        message.push_str(&format!("；已读取 {env_count} 条环境配置"));
    }
    if fetched.single_file {
        message.push_str(
            "；注意：这个链接只包含 SKILL.md。技能若带脚本或 references，请改用 GitHub 目录链接或 .tar.gz 归档链接重新安装。",
        );
    }
    Ok(message)
}

/// One fetched skill package: `SKILL.md` plus every companion file.
struct FetchedSkill {
    skill_md: String,
    /// Relative path → contents. Always contains `SKILL.md`.
    files: Vec<(PathBuf, Vec<u8>)>,
    name_hint: Option<String>,
    /// True when the source could only provide `SKILL.md`.
    single_file: bool,
}

/// Cap on files and bytes downloaded for one skill, so a link cannot fill the disk.
const MAX_SKILL_FILES: usize = 300;
const MAX_SKILL_BYTES: usize = 32 * 1024 * 1024;

/// Fetch a skill from a plain SKILL.md URL, a GitHub directory/file URL, or a
/// `.tar.gz` / `.tgz` / `.tar` archive containing the skill directory.
async fn fetch_skill(url: &str) -> Result<FetchedSkill, String> {
    if let Some(source) = parse_github_source(url)? {
        return fetch_github_skill(source).await;
    }
    if is_archive_url(url) {
        return fetch_archive_skill(url).await;
    }
    let body = http_text(url).await?;
    Ok(FetchedSkill {
        skill_md: body.clone(),
        files: vec![(PathBuf::from("SKILL.md"), body.into_bytes())],
        name_hint: url_skill_hint(url),
        single_file: true,
    })
}

/// GET a URL as text, refusing oversized bodies.
async fn http_text(url: &str) -> Result<String, String> {
    let response = crate::tools::http_client()
        .get(url)
        .send()
        .await
        .map_err(|error| format!("下载失败：{error}"))?;
    if !response.status().is_success() {
        return Err(format!("下载失败：HTTP {}", response.status()));
    }
    if let Some(length) = response.content_length() {
        if length as usize > MAX_SKILL_BYTES {
            return Err(format!("文件过大（{length} 字节），已拒绝下载"));
        }
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("读取内容失败：{error}"))?;
    if bytes.len() > MAX_SKILL_BYTES {
        return Err("文件过大，已拒绝".to_string());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// GET a URL as bytes, refusing oversized bodies.
async fn http_bytes(url: &str) -> Result<Vec<u8>, String> {
    let response = crate::tools::http_client()
        .get(url)
        .send()
        .await
        .map_err(|error| format!("下载失败：{error}"))?;
    if !response.status().is_success() {
        return Err(format!("下载失败：HTTP {}", response.status()));
    }
    if let Some(length) = response.content_length() {
        if length as usize > MAX_SKILL_BYTES {
            return Err(format!("文件过大（{length} 字节），已拒绝下载"));
        }
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("读取内容失败：{error}"))?;
    if bytes.len() > MAX_SKILL_BYTES {
        return Err("文件过大，已拒绝".to_string());
    }
    Ok(bytes.to_vec())
}

/// GitHub coordinates parsed from `github.com` or `raw.githubusercontent.com`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GithubSource {
    owner: String,
    repo: String,
    reference: Option<String>,
    path: String,
}

fn parse_github_source(url: &str) -> Result<Option<GithubSource>, String> {
    let trimmed = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or("");
    let (host, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
    let segments: Vec<&str> = rest.split(['/', '?', '#']).collect();
    let cleaned: Vec<String> = segments
        .iter()
        .filter(|segment| !segment.is_empty())
        .map(|segment| percent_decode(segment))
        .collect();
    match host {
        "github.com" => {
            if cleaned.len() < 2 {
                return Ok(None);
            }
            let owner = cleaned[0].clone();
            let repo = cleaned[1].trim_end_matches(".git").to_string();
            if cleaned.len() >= 4 && (cleaned[2] == "tree" || cleaned[2] == "blob") {
                let reference = cleaned[3].clone();
                let mut path: Vec<String> = cleaned[4..].to_vec();
                if cleaned[2] == "blob" {
                    // A blob URL points at a file: use its directory.
                    path.pop();
                }
                return Ok(Some(GithubSource {
                    owner,
                    repo,
                    reference: Some(reference),
                    path: path.join("/"),
                }));
            }
            Ok(Some(GithubSource {
                owner,
                repo,
                reference: None,
                path: String::new(),
            }))
        }
        "raw.githubusercontent.com" => {
            if cleaned.len() < 4 {
                return Ok(None);
            }
            let path_segments = &cleaned[3..cleaned.len() - 1];
            Ok(Some(GithubSource {
                owner: cleaned[0].clone(),
                repo: cleaned[1].clone(),
                reference: Some(cleaned[2].clone()),
                path: path_segments.join("/"),
            }))
        }
        _ => Ok(None),
    }
}

/// Download a whole skill directory from GitHub.
async fn fetch_github_skill(source: GithubSource) -> Result<FetchedSkill, String> {
    let reference = match source.reference.clone() {
        Some(reference) => reference,
        None => github_default_branch(&source).await?,
    };
    let tree = github_json(&format!(
        "https://api.github.com/repos/{}/{}/git/trees/{}?recursive=1",
        source.owner, source.repo, reference
    ))
    .await?;
    let entries = tree
        .get("tree")
        .and_then(|tree| tree.as_array())
        .ok_or_else(|| "GitHub 返回的目录树格式不对".to_string())?;
    let prefix = source.path.trim_matches('/');
    let mut blobs: BTreeMap<String, u64> = BTreeMap::new();
    for entry in entries {
        let path = entry
            .get("path")
            .and_then(|path| path.as_str())
            .unwrap_or("");
        if entry.get("type").and_then(|kind| kind.as_str()) != Some("blob") {
            continue;
        }
        if !prefix.is_empty() && !(path == prefix || path.starts_with(&format!("{prefix}/"))) {
            continue;
        }
        if path.split('/').any(|part| part == ".git") {
            continue;
        }
        let size = entry
            .get("size")
            .and_then(|size| size.as_u64())
            .unwrap_or(0);
        blobs.insert(path.to_string(), size);
    }
    let root = find_skill_root(blobs.keys(), prefix).ok_or_else(|| {
        format!(
            "链接里没有找到 SKILL.md（目录：{}）",
            if prefix.is_empty() {
                "仓库根目录"
            } else {
                prefix
            }
        )
    })?;
    let mut files = Vec::new();
    let mut total = 0u64;
    for (path, size) in &blobs {
        let relative = if root.is_empty() {
            path.clone()
        } else {
            match path.strip_prefix(&format!("{root}/")) {
                Some(relative) => relative.to_string(),
                None => continue,
            }
        };
        if relative.is_empty() || files.len() >= MAX_SKILL_FILES {
            continue;
        }
        total += size;
        if total as usize > MAX_SKILL_BYTES {
            return Err("技能文件总大小超过上限，已中止".to_string());
        }
        let raw = format!(
            "https://raw.githubusercontent.com/{}/{}/{}/{}",
            source.owner,
            source.repo,
            reference,
            encode_path(path)
        );
        let bytes = http_bytes(&raw).await?;
        files.push((PathBuf::from(relative), bytes));
    }
    let skill_md = files
        .iter()
        .find(|(path, _)| path == Path::new("SKILL.md"))
        .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
        .ok_or_else(|| "没有下载到 SKILL.md".to_string())?;
    Ok(FetchedSkill {
        skill_md,
        files,
        name_hint: root
            .rsplit('/')
            .next()
            .filter(|segment| !segment.is_empty())
            .map(str::to_string),
        single_file: false,
    })
}

async fn github_default_branch(source: &GithubSource) -> Result<String, String> {
    let repo = github_json(&format!(
        "https://api.github.com/repos/{}/{}",
        source.owner, source.repo
    ))
    .await?;
    repo.get("default_branch")
        .and_then(|branch| branch.as_str())
        .map(str::to_string)
        .ok_or_else(|| "GitHub 没有返回默认分支".to_string())
}

async fn github_json(url: &str) -> Result<serde_json::Value, String> {
    let mut request = crate::tools::http_client()
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        if !token.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {}", token.trim()));
        }
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("访问 GitHub API 失败：{error}"))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| format!("读取 GitHub API 响应失败：{error}"))?;
    if !status.is_success() {
        return Err(format!(
            "GitHub API 返回 HTTP {}（未登录时每小时限额 60 次，可设置 GITHUB_TOKEN）：{}",
            status.as_u16(),
            clip_text(&text, 200)
        ));
    }
    serde_json::from_str(&text).map_err(|error| format!("GitHub API 响应不是 JSON：{error}"))
}

/// Pick the skill root among the blobs: the directory whose SKILL.md is
/// shallowest, or the requested prefix itself.
fn find_skill_root<'a, I>(paths: I, prefix: &str) -> Option<String>
where
    I: Iterator<Item = &'a String>,
{
    let mut candidates: Vec<String> = paths
        .filter(|path| path.ends_with("SKILL.md"))
        .filter(|path| *path == "SKILL.md" || path.ends_with("/SKILL.md"))
        .filter(|path| {
            prefix.is_empty()
                || path.as_str() == format!("{prefix}/SKILL.md")
                || path.starts_with(&format!("{prefix}/"))
        })
        .map(|path| {
            path.trim_end_matches("SKILL.md")
                .trim_end_matches('/')
                .to_string()
        })
        .collect();
    candidates.sort_by_key(|candidate| candidate.split('/').count());
    let shallowest = candidates.first()?.clone();
    let depth = shallowest.split('/').count();
    let same_depth = candidates
        .iter()
        .filter(|candidate| candidate.split('/').count() == depth)
        .count();
    if same_depth > 1 {
        return None;
    }
    Some(shallowest)
}

fn is_archive_url(url: &str) -> bool {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .to_ascii_lowercase();
    path.ends_with(".tar.gz") || path.ends_with(".tgz") || path.ends_with(".tar")
}

/// Download and unpack an archive skill into memory.
async fn fetch_archive_skill(url: &str) -> Result<FetchedSkill, String> {
    let bytes = http_bytes(url).await?;
    let lower = url.to_ascii_lowercase();
    let raw = if lower.contains(".tar.gz") || lower.contains(".tgz") {
        let mut decoder = flate2::read::GzDecoder::new(bytes.as_slice());
        let mut data = Vec::new();
        decoder
            .read_to_end(&mut data)
            .map_err(|error| format!("解压 .tar.gz 失败：{error}"))?;
        data
    } else {
        bytes
    };
    let temp = std::env::temp_dir().join(format!(
        "duckweed-skill-extract-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    ));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp).map_err(|error| format!("创建临时目录失败：{error}"))?;
    let extracted = extract_tar(&raw, &temp);
    let result = extracted.and_then(|()| {
        let entries = walk_files(&temp)?;
        let root = find_skill_root_in_files(&entries)
            .ok_or_else(|| "归档里没有找到 SKILL.md".to_string())?;
        let mut files = Vec::new();
        let mut total = 0usize;
        for (relative, full) in &entries {
            let stripped = match root.as_deref() {
                Some(root) => relative
                    .strip_prefix(root)
                    .ok()
                    .filter(|stripped| !stripped.as_os_str().is_empty())
                    .map(Path::to_path_buf),
                None => Some(relative.clone()),
            };
            let Some(stripped) = stripped else {
                continue;
            };
            if files.len() >= MAX_SKILL_FILES {
                break;
            }
            let data = fs::read(full).map_err(|error| format!("读取解压文件失败：{error}"))?;
            total += data.len();
            if total > MAX_SKILL_BYTES {
                return Err("归档解压后超过大小上限，已中止".to_string());
            }
            files.push((stripped, data));
        }
        let skill_md = files
            .iter()
            .find(|(path, _)| path == Path::new("SKILL.md"))
            .map(|(_, bytes)| String::from_utf8_lossy(bytes).into_owned())
            .ok_or_else(|| "归档里的 SKILL.md 不在技能根目录".to_string())?;
        let name_hint = root
            .as_ref()
            .and_then(|root| root.file_name())
            .map(|name| name.to_string_lossy().into_owned());
        Ok(FetchedSkill {
            skill_md,
            files,
            name_hint,
            single_file: false,
        })
    });
    let _ = fs::remove_dir_all(&temp);
    result
}

/// Extract a tar archive, rejecting absolute and parent-directory entries.
fn extract_tar(data: &[u8], dest: &Path) -> Result<(), String> {
    let mut position = 0usize;
    let mut long_name: Option<String> = None;
    let mut entries = 0usize;
    while position + 512 <= data.len() {
        let header = &data[position..position + 512];
        position += 512;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let name = tar_string(&header[0..100]);
        let prefix = tar_string(&header[345..500]);
        let full_name = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let size = tar_number(&header[124..136])?;
        let typeflag = header[156] as char;
        let data_start = position;
        let padded = size.div_ceil(512) * 512;
        if data_start + padded > data.len() {
            return Err("归档被截断".to_string());
        }
        position += padded;
        match typeflag {
            'L' => {
                long_name = Some(
                    String::from_utf8_lossy(&data[data_start..data_start + size])
                        .trim_end_matches(' ')
                        .to_string(),
                );
                continue;
            }
            'x' | 'g' | 'K' => continue,
            '5' => continue,
            '0' | '\0' | '7' => {}
            _ => continue,
        }
        entries += 1;
        if entries > MAX_SKILL_FILES * 4 {
            return Err("归档文件数过多，已中止".to_string());
        }
        let raw_name = long_name.take().unwrap_or(full_name);
        let relative = safe_relative(&raw_name)?;
        let target = dest.join(&relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
        }
        fs::write(&target, &data[data_start..data_start + size])
            .map_err(|error| format!("解压文件失败：{error}"))?;
    }
    Ok(())
}

/// Parse a NUL-terminated tar string field.
fn tar_string(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).trim().to_string()
}

/// Parse a tar numeric field (octal, with optional spaces/NULs).
fn tar_number(field: &[u8]) -> Result<usize, String> {
    let text = tar_string(field);
    if text.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(&text, 8).map_err(|_| format!("归档里的数字字段无效：{text}"))
}

/// Reject absolute paths and `..` components.
fn safe_relative(raw: &str) -> Result<PathBuf, String> {
    let path = Path::new(raw);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("归档包含不安全的路径：{raw}"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(format!("归档包含空路径：{raw}"));
    }
    Ok(out)
}

/// Every regular file below `root`, as (relative path, absolute path).
fn walk_files(root: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries =
            fs::read_dir(&directory).map_err(|error| format!("读取解压目录失败：{error}"))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|error| format!("读取文件类型失败：{error}"))?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if entry.file_name().to_string_lossy() == ".git" {
                    continue;
                }
                stack.push(path);
            } else if file_type.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .map_err(|_| "解压路径异常".to_string())?
                    .to_path_buf();
                out.push((relative, path));
            }
        }
    }
    Ok(out)
}

/// Directory of `SKILL.md` inside extracted files, relative to the extraction
/// root. `None` means the skill sits at the root.
fn find_skill_root_in_files(files: &[(PathBuf, PathBuf)]) -> Option<Option<PathBuf>> {
    let mut candidates: Vec<PathBuf> = files
        .iter()
        .filter(|(relative, _)| relative.file_name().is_some_and(|name| name == "SKILL.md"))
        .map(|(relative, _)| relative.parent().map(Path::to_path_buf).unwrap_or_default())
        .collect();
    candidates.sort_by_key(|candidate| candidate.components().count());
    let shallowest = candidates.first()?.clone();
    let depth = shallowest.components().count();
    if candidates
        .iter()
        .filter(|candidate| candidate.components().count() == depth)
        .count()
        > 1
    {
        return None;
    }
    Some(if shallowest.as_os_str().is_empty() {
        None
    } else {
        Some(shallowest)
    })
}

/// Write a fetched file set into the skill directory.
fn write_skill_files(dir: &Path, files: &[(PathBuf, Vec<u8>)]) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|error| format!("创建目录失败：{error}"))?;
    for (relative, data) in files {
        let relative = safe_relative(&relative.to_string_lossy())?;
        let target = dir.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
        }
        fs::write(&target, data).map_err(|error| format!("写入失败：{error}"))?;
    }
    Ok(())
}

fn url_skill_hint(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    for (index, segment) in segments.iter().enumerate().rev() {
        if *segment == "SKILL.md" {
            return segments
                .get(index.saturating_sub(1))
                .map(|name| name.to_string());
        }
    }
    None
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &text[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn encode_segment(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        let keep = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn clip_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Install a skill from a local directory (or a path to its `SKILL.md`).
///
/// Copies the whole directory so bundled scripts and references keep working.
pub(crate) fn install_from_path(
    registry: &std::sync::Arc<std::sync::Mutex<SkillRegistry>>,
    source: &str,
    requested_name: Option<&str>,
    scope: SkillScope,
) -> Result<String, String> {
    install_from_path_with(registry, source, requested_name, scope, &home_dir())
}

/// Testable variant with an explicit home directory.
pub(crate) fn install_from_path_with(
    registry: &std::sync::Arc<std::sync::Mutex<SkillRegistry>>,
    source: &str,
    requested_name: Option<&str>,
    scope: SkillScope,
    home: &Path,
) -> Result<String, String> {
    let source_path = PathBuf::from(source.trim());
    let source_dir = if source_path.is_file() {
        source_path
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "无法确定技能目录".to_string())?
    } else {
        source_path
    };
    let skill_md = source_dir.join("SKILL.md");
    if !skill_md.is_file() {
        return Err(format!("{} 下没有 SKILL.md", source_dir.display()));
    }
    let text = fs::read_to_string(&skill_md).map_err(|error| format!("读取失败：{error}"))?;
    let (front, _) = split_frontmatter(&text);
    if front
        .get("description")
        .map(|value| value.trim().is_empty())
        .unwrap_or(true)
    {
        return Err("SKILL.md 缺少 description，无法路由".to_string());
    }
    let raw_name = requested_name
        .map(str::to_string)
        .or_else(|| front.get("name").cloned())
        .or_else(|| {
            source_dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "skill".to_string());
    let name = sanitize_skill_name(&raw_name);
    if name.is_empty() {
        return Err("无法推导技能名，请用 name 指定".to_string());
    }

    let workspace = {
        let registry = registry
            .lock()
            .map_err(|_| "技能注册表不可用".to_string())?;
        registry.workspace().to_path_buf()
    };
    let target = scope.root(&workspace, home).join(&name);
    if target.exists() {
        fs::remove_dir_all(&target).map_err(|error| format!("覆盖旧版本失败：{error}"))?;
    }
    copy_dir(&source_dir, &target).map_err(|error| format!("复制失败：{error}"))?;

    let mut registry = registry
        .lock()
        .map_err(|_| "技能注册表不可用".to_string())?;
    registry.rescan(&workspace, home);
    Ok(format!(
        "已从 {} 安装技能 {name} 到{}目录（已启用）",
        source_dir.display(),
        scope.label()
    ))
}

/// Recursive copy that skips hidden entries and refuses to follow symlinks out
/// of the source tree.
fn copy_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let destination = target.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_dir(&path, &destination)?;
        } else {
            fs::copy(&path, &destination)?;
        }
    }
    Ok(())
}

/// Human-readable details for `/skill show`.
pub fn details(skill: &Skill) -> String {
    let mut out = format!(
        "技能：{}\n状态：{}\n来源：{}\n目录：{}\n文件：{}",
        skill.name,
        if skill.enabled { "启用" } else { "禁用" },
        skill.source.label(),
        skill.dir.display(),
        skill.path().display()
    );
    out.push_str(&format!("\n描述：{}", skill.description));
    if let Some(when) = &skill.when_to_use {
        out.push_str(&format!("\n适用场景：{when}"));
    }
    if !skill.argument_hint.is_empty() {
        out.push_str(&format!("\n参数提示：{}", skill.argument_hint));
    }
    out.push_str(&format!(
        "\n可被模型调用：{}；可被用户调用：{}",
        if skill.model_invocable { "是" } else { "否" },
        if skill.user_invocable { "是" } else { "否" }
    ));
    if !skill.allowed_tools.is_empty() {
        out.push_str(&format!("\n允许的工具：{}", skill.allowed_tools.join(", ")));
    }
    if !skill.disallowed_tools.is_empty() {
        out.push_str(&format!(
            "\n禁止的工具：{}",
            skill.disallowed_tools.join(", ")
        ));
    }
    if !skill.env.is_empty() {
        out.push_str("\n环境配置：");
        for (key, value) in &skill.env {
            out.push_str(&format!("\n  {key}={value}"));
        }
    }
    out.push_str(&format!("\n本次加载：{} 次", skill.usage));
    out
}

/// Set one environment pair for a skill by rewriting its frontmatter.
pub(crate) fn set_env(registry: &mut SkillRegistry, name: &str, key: &str, value: &str) -> bool {
    let Some(skill) = registry.get(name) else {
        return false;
    };
    let path = skill.path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Some(updated) = rewrite_env(&text, key, value) else {
        return false;
    };
    if std::fs::write(&path, updated).is_err() {
        return false;
    }
    let workspace = registry.workspace().to_path_buf();
    registry.rescan(&workspace, &home_dir());
    true
}

/// Insert or replace `key: value` inside the frontmatter `env:` block.
fn rewrite_env(text: &str, key: &str, value: &str) -> Option<String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !trimmed.trim_start().starts_with("---") {
        return None;
    }
    let first_newline = trimmed.find('\n')?;
    let rest = &trimmed[first_newline + 1..];
    // Accept `---` at end of file as well as followed by a newline.
    let end = rest.find("\n---")?;
    let front = &rest[..end];
    let tail = &rest[end..];
    let mut lines: Vec<String> = front.lines().map(str::to_string).collect();
    let pair = format!("  {key}: {value}");
    let mut env_index = None;
    let mut replaced = false;
    for (index, line) in lines.iter().enumerate() {
        if line.trim_end() == "env:" {
            env_index = Some(index);
            continue;
        }
        if env_index.is_some() {
            let indented = line.starts_with(' ') || line.starts_with('\t');
            if !indented {
                break;
            }
            if let Some((existing, _)) = line.trim().split_once(':') {
                if existing.trim() == key {
                    lines[index] = pair.clone();
                    replaced = true;
                    break;
                }
            }
        }
    }
    if !replaced {
        match env_index {
            Some(index) => {
                // Append after the last indented line of the block.
                let mut insert_at = index + 1;
                for (offset, line) in lines.iter().enumerate().skip(index + 1) {
                    let indented = line.starts_with(' ') || line.starts_with('\t');
                    if indented {
                        insert_at = offset + 1;
                    } else {
                        break;
                    }
                }
                lines.insert(insert_at, pair);
            }
            None => {
                lines.push("env:".to_string());
                lines.push(pair);
            }
        }
    }
    let body = tail
        .trim_start_matches("\n---")
        .trim_start_matches(['\r', '\n']);
    Some(format!("---\n{}\n---\n\n{}", lines.join("\n"), body))
}

/// Keep skill names usable as directory names and tool arguments.
fn sanitize_skill_name(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(64)
        .collect()
}

/// Match a frontmatter tool name against a tool call name. A trailing `*`
/// matches a prefix (`mcp__*`); names are compared case-insensitively.
fn tool_matches(pattern: &str, tool: &str) -> bool {
    let pattern = pattern.trim().to_ascii_lowercase();
    let tool = tool.to_ascii_lowercase();
    if pattern == "*" {
        return true;
    }
    match pattern.strip_suffix('*') {
        Some(prefix) => tool.starts_with(prefix),
        None => pattern == tool,
    }
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn read_state(path: &Path) -> BTreeMap<String, bool> {
    let mut overrides = BTreeMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return overrides;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return overrides;
    };
    if let Some(disabled) = value.get("disabled").and_then(Value::as_array) {
        for name in disabled.iter().filter_map(Value::as_str) {
            overrides.insert(name.to_string(), false);
        }
    }
    overrides
}

/// Walk one skills root, collecting every `SKILL.md` up to [`MAX_DEPTH`].
fn scan_root(root: &Path, source: SkillSource, depth: usize, out: &mut Vec<Skill>) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok())
        .map(|e| e.path())
        .collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            let skill_md = path.join("SKILL.md");
            if skill_md.is_file() {
                if let Some(skill) = parse_skill(&skill_md, &path, source) {
                    out.push(skill);
                }
            }
            scan_root(&path, source, depth + 1, out);
        }
    }
}

/// Parse one `SKILL.md`: frontmatter plus body.
fn parse_skill(path: &Path, dir: &Path, source: SkillSource) -> Option<Skill> {
    let text = fs::read_to_string(path).ok()?;
    let (front, body) = split_frontmatter(&text);
    let dir_name = dir.file_name()?.to_string_lossy().into_owned();
    let name = front
        .get("name")
        .filter(|name| !name.trim().is_empty())
        .cloned()
        .unwrap_or(dir_name);
    let description = front.get("description").cloned().unwrap_or_default();
    if description.trim().is_empty() {
        // A skill without a description cannot be routed to, so skip it.
        return None;
    }
    let model_invocable = !front
        .get("disable-model-invocation")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let mut env = BTreeMap::new();
    for (key, value) in &front {
        if let Some(name) = key.strip_prefix("env.") {
            if !value.trim().is_empty() {
                env.insert(name.to_string(), value.clone());
            }
        }
    }
    let argument_hint = front.get("argument-hint").cloned().unwrap_or_default();
    let when_to_use = front
        .get("when_to_use")
        .or_else(|| front.get("when-to-use"))
        .filter(|value| !value.trim().is_empty())
        .cloned();
    let allowed_tools = tool_list(&front, "allowed-tools");
    let mut disallowed_tools = tool_list(&front, "disallowed-tools");
    // `disallowedTools` is the normalized alias Claude Code accepts.
    if disallowed_tools.is_empty() {
        disallowed_tools = tool_list(&front, "disallowedtools");
    }
    let user_invocable = !front
        .get("user-invocable")
        .is_some_and(|value| value.eq_ignore_ascii_case("false"));
    Some(Skill {
        name,
        description,
        body,
        dir: dir.to_path_buf(),
        source,
        model_invocable,
        enabled: true,
        env,
        argument_hint,
        when_to_use,
        allowed_tools,
        disallowed_tools,
        user_invocable,
        usage: 0,
    })
}

/// Parse a tool list: comma-separated string, or a YAML list flattened by the
/// frontmatter reader into `allowed-tools.0`, `allowed-tools.1`, …
fn tool_list(front: &BTreeMap<String, String>, key: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    if let Some(raw) = front.get(key) {
        items.extend(
            raw.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string),
        );
    }
    // YAML list form: `allowed-tools:` followed by `- name` lines.
    let mut index = 0;
    while let Some(item) = front.get(&format!("{key}.{index}")) {
        if !item.trim().is_empty() {
            items.push(item.trim().to_string());
        }
        index += 1;
    }
    items
}

/// Split `---` frontmatter from the body; values are flat `key: value` pairs.
fn split_frontmatter(text: &str) -> (BTreeMap<String, String>, String) {
    let mut front = BTreeMap::new();
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text);
    if !trimmed.trim_start().starts_with("---") {
        return (front, text.to_string());
    }
    let after_start = match trimmed.find('\n') {
        Some(index) => &trimmed[index + 1..],
        None => return (front, text.to_string()),
    };
    let Some(end) = after_start.find("\n---") else {
        return (front, text.to_string());
    };
    let front_text = &after_start[..end];
    let body = after_start[end + 4..]
        .trim_start_matches(['\r', '\n'])
        .to_string();
    // Nested blocks (only `env:` today) are flattened to `env.KEY`.
    let mut nested: Option<String> = None;
    for line in front_text.lines() {
        let indented = line.starts_with(' ') || line.starts_with('\t');
        // YAML list items (`- Bash`) carry no key of their own.
        if indented && line.trim_start().starts_with('-') {
            if let Some(parent) = &nested {
                let item = line
                    .trim_start()
                    .trim_start_matches('-')
                    .trim()
                    .trim_matches(['"', '\''])
                    .to_string();
                if !item.is_empty() {
                    let count = front.keys().filter(|key| key.starts_with(parent)).count();
                    front.insert(format!("{parent}.{count}"), item);
                }
            }
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let raw_key = key.trim().to_string();
        let value = value
            .trim()
            .trim_start_matches('-')
            .trim()
            .trim_matches(['"', '\''])
            .to_string();
        if raw_key.is_empty() {
            continue;
        }
        if indented {
            // Environment names are case-sensitive, so keep them verbatim.
            if let Some(parent) = &nested {
                // YAML list items (`- Bash`) have no key; index them instead.
                let key = if line.trim_start().starts_with('-') {
                    let count = front.keys().filter(|key| key.starts_with(parent)).count();
                    format!("{parent}.{count}")
                } else {
                    format!("{parent}.{raw_key}")
                };
                front.insert(key, value);
            }
            continue;
        }
        let key = raw_key.to_ascii_lowercase();
        if value.is_empty() && matches!(key.as_str(), "env" | "allowed-tools" | "disallowed-tools")
        {
            nested = Some(key);
            continue;
        }
        nested = None;
        front.insert(key, value);
    }
    (front, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct Temp {
        root: PathBuf,
    }

    impl Temp {
        fn new() -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("duckweed-skills-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("temp");
            Self { root }
        }

        fn workspace(&self) -> PathBuf {
            self.root.join("project")
        }

        fn home(&self) -> PathBuf {
            self.root.join("home")
        }

        fn state(&self) -> PathBuf {
            self.root.join("state.json")
        }

        fn write_skill(&self, base: &Path, name: &str, front: &str, body: &str) {
            let dir = base.join(name);
            fs::create_dir_all(&dir).expect("skill dir");
            fs::write(dir.join("SKILL.md"), format!("---\n{front}\n---\n\n{body}")).expect("write");
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn load_with(workspace: &Path, state_path: &Path, home: &Path) -> SkillRegistry {
        SkillRegistry::load_with_trust(workspace, state_path, home, true)
    }

    #[test]
    fn parses_nested_env_block() {
        let (front, _) = split_frontmatter(
            "---\nname: gobyexp-bench\ndescription: 演示\nenv:\n  CYBERGYM_API_BASE_URL: https://bench.gobies.org/api/public/cybergym\n---\n正文",
        );
        assert_eq!(
            front.get("env.CYBERGYM_API_BASE_URL").map(String::as_str),
            Some("https://bench.gobies.org/api/public/cybergym")
        );
    }

    #[test]
    fn env_pairs_reach_the_loaded_body() {
        let temp = Temp::new();
        let dir = temp.workspace().join(".duckweed/skills/gobyexp");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: gobyexp-bench\ndescription: 演示\nenv:\n  API: https://example.com\n---\n正文",
        )
        .expect("write");
        let registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        let body = registry.load_body("gobyexp-bench");
        assert!(body.contains("环境配置"), "{body}");
        assert!(body.contains("API=https://example.com"), "{body}");
    }

    #[test]
    fn env_rewrite_adds_and_updates_pairs() {
        let original = "---\nname: demo\ndescription: 演示\n---\n\n正文";
        let updated = rewrite_env(original, "API", "https://a.example").expect("rewrite");
        assert!(updated.contains("env:"), "{updated}");
        assert!(updated.contains("  API: https://a.example"), "{updated}");
        assert!(updated.contains("正文"), "{updated}");

        let again = rewrite_env(&updated, "API", "https://b.example").expect("rewrite");
        assert!(again.contains("  API: https://b.example"), "{again}");
        assert!(!again.contains("https://a.example"), "{again}");
    }

    /// Serve one canned body over HTTP for the install test.
    fn serve(body: &'static str) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/markdown\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        port
    }

    #[tokio::test]
    async fn installs_a_skill_from_a_url_into_the_workspace() {
        let temp = Temp::new();
        let body = "---\nname: gobyexp-bench\ndescription: 演示技能\nenv:\n  CYBERGYM_API_BASE_URL: https://bench.gobies.org/api/public/cybergym\n---\n\n# 正文";
        let port = serve(body);
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        let message = install_from_url(
            &registry,
            &format!("http://127.0.0.1:{port}/gobyexp-bench.skill.md"),
            Some("gobyexp-bench"),
            SkillScope::Project,
        )
        .await
        .expect("install");
        assert!(message.contains("已安装技能 gobyexp-bench"), "{message}");
        assert!(message.contains("环境配置"), "{message}");

        let path = temp
            .workspace()
            .join(".duckweed/skills/gobyexp-bench/SKILL.md");
        assert!(path.is_file(), "skill file must land in the workspace");
        let loaded = registry.lock().expect("lock").load_body("gobyexp-bench");
        assert!(loaded.contains("# 正文"), "{loaded}");
        assert!(
            loaded.contains("CYBERGYM_API_BASE_URL=https://bench.gobies.org/api/public/cybergym"),
            "{loaded}"
        );
    }

    #[tokio::test]
    async fn install_rejects_non_skill_content() {
        let temp = Temp::new();
        let port = serve("<html>not a skill</html>");
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        let error = install_from_url(
            &registry,
            &format!("http://127.0.0.1:{port}/x.md"),
            None,
            SkillScope::Project,
        )
        .await
        .expect_err("must reject");
        assert!(error.contains("frontmatter"), "{error}");
    }

    #[test]
    fn parses_management_frontmatter() {
        let temp = Temp::new();
        let dir = temp.workspace().join(".duckweed/skills/rich");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: rich\ndescription: 富字段\nwhen_to_use: 处理 PDF 时\nargument-hint: <文件>\nallowed-tools: read, grep\ndisallowed-tools:\n  - bash\n  - write\nuser-invocable: false\n---\n正文",
        )
        .expect("write");
        let registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        let skill = registry.get("rich").expect("skill");
        assert_eq!(skill.when_to_use.as_deref(), Some("处理 PDF 时"));
        assert_eq!(skill.argument_hint, "<文件>");
        assert_eq!(skill.allowed_tools, vec!["read", "grep"]);
        assert_eq!(skill.disallowed_tools, vec!["bash", "write"]);
        assert!(!skill.user_invocable);
        let block = registry.prompt_block().expect("block");
        assert!(block.contains("适用：处理 PDF 时"), "{block}");
    }

    #[test]
    fn active_skill_rules_allow_and_block_tools() {
        let temp = Temp::new();
        let dir = temp.workspace().join(".duckweed/skills/guard");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(
            dir.join("SKILL.md"),
            "---\nname: guard\ndescription: 演示\nallowed-tools: read, mcp__*\ndisallowed-tools: bash\n---\n正文 $ARGUMENTS",
        )
        .expect("write");
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        assert!(
            registry.active_tool_rule("read").is_none(),
            "nothing active yet"
        );

        let body = registry.activate("guard", "目标 A");
        assert!(
            body.contains("正文 目标 A"),
            "arguments must substitute: {body}"
        );
        assert_eq!(registry.active_tool_rule("read"), Some(true));
        assert_eq!(registry.active_tool_rule("mcp__ha__x"), Some(true));
        assert_eq!(registry.active_tool_rule("bash"), Some(false));
        assert_eq!(registry.active_tool_rule("write"), None);
        assert_eq!(registry.get("guard").expect("skill").usage, 1);

        registry.clear_active();
        assert!(registry.active_tool_rule("read").is_none());
    }

    #[test]
    fn uninstall_removes_the_directory_and_refuses_outside_roots() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "doomed",
            "name: doomed\ndescription: 待删",
            "正文",
        );
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        let dir = registry.get("doomed").expect("skill").dir.clone();
        let message = registry.uninstall("doomed").expect("uninstall");
        assert!(message.contains("已卸载技能 doomed"), "{message}");
        assert!(!dir.exists(), "directory must be gone");
        assert!(registry.get("doomed").is_none());

        // A skill whose directory sits outside the skill roots is refused.
        let outside = temp.root.join("outside-skill");
        fs::create_dir_all(&outside).expect("dir");
        fs::write(
            outside.join("SKILL.md"),
            "---\nname: outside\ndescription: 外部\n---\n正文",
        )
        .expect("write");
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        registry.skills.push(Skill {
            name: "outside".into(),
            description: "外部".into(),
            body: String::new(),
            dir: outside.clone(),
            source: SkillSource::User,
            model_invocable: true,
            enabled: true,
            env: BTreeMap::new(),
            argument_hint: String::new(),
            when_to_use: None,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            user_invocable: true,
            usage: 0,
        });
        let error = registry.uninstall("outside").expect_err("must refuse");
        assert!(error.contains("拒绝删除"), "{error}");
        assert!(outside.exists(), "outside directory must survive");
    }

    #[tokio::test]
    async fn installs_to_project_or_global_scope() {
        let temp = Temp::new();
        let body = "---\nname: scoped\ndescription: 作用域演示\n---\n\n正文";
        let port = serve(body);

        // Project scope lands in the workspace.
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        install_from_url_with(
            &registry,
            &format!("http://127.0.0.1:{port}/scoped.skill.md"),
            Some("scoped"),
            SkillScope::Project,
            &temp.home(),
        )
        .await
        .expect("project install");
        assert!(temp
            .workspace()
            .join(".duckweed/skills/scoped/SKILL.md")
            .is_file());
        assert!(!temp.home().join(".duckweed/skills/scoped").exists());

        // Global scope lands under the home directory (fresh server: the mock
        // above answers exactly one request).
        let port2 = serve(body);
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        let message = install_from_url_with(
            &registry,
            &format!("http://127.0.0.1:{port2}/scoped2.skill.md"),
            Some("scoped2"),
            SkillScope::Global,
            &temp.home(),
        )
        .await
        .expect("global install");
        assert!(temp
            .home()
            .join(".duckweed/skills/scoped2/SKILL.md")
            .is_file());
        assert!(!temp.workspace().join(".duckweed/skills/scoped2").exists());
        assert!(message.contains("全局"), "{message}");

        // Local-directory installs honour the scope as well.
        let source = temp.root.join("local-src");
        fs::create_dir_all(&source).expect("dir");
        fs::write(
            source.join("SKILL.md"),
            "---\nname: local-global\ndescription: 本地全局\n---\n正文",
        )
        .expect("write");
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        install_from_path_with(
            &registry,
            source.to_str().expect("path"),
            None,
            SkillScope::Global,
            &temp.home(),
        )
        .expect("global path install");
        assert!(temp
            .home()
            .join(".duckweed/skills/local-global/SKILL.md")
            .is_file());
    }

    #[test]
    fn scope_parses_aliases() {
        assert_eq!(SkillScope::parse("global"), Some(SkillScope::Global));
        assert_eq!(SkillScope::parse("user"), Some(SkillScope::Global));
        assert_eq!(SkillScope::parse("全局"), Some(SkillScope::Global));
        assert_eq!(SkillScope::parse("project"), Some(SkillScope::Project));
        assert_eq!(SkillScope::parse("local"), Some(SkillScope::Project));
        assert_eq!(SkillScope::parse("nope"), None);
    }

    #[test]
    fn install_from_a_local_directory_copies_bundled_files() {
        let temp = Temp::new();
        let source = temp.root.join("src-skill");
        fs::create_dir_all(source.join("references")).expect("dir");
        fs::write(
            source.join("SKILL.md"),
            "---\nname: local-skill\ndescription: 本地\n---\n正文",
        )
        .expect("write");
        fs::write(source.join("references/notes.md"), "资料").expect("write");
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        let message = install_from_path(
            &registry,
            source.to_str().expect("path"),
            None,
            SkillScope::Project,
        )
        .expect("install");
        assert!(message.contains("已从"), "{message}");
        let target = temp
            .workspace()
            .join(".duckweed/skills/local-skill/references/notes.md");
        assert!(target.is_file(), "bundled files must be copied");
        assert!(registry.lock().expect("lock").get("local-skill").is_some());
    }

    #[test]
    fn details_describe_state_and_usage() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "alpha",
            "name: alpha\ndescription: 甲\nallowed-tools: read",
            "正文",
        );
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        registry.activate("alpha", "");
        let text = details(registry.get("alpha").expect("skill"));
        for expected in [
            "技能：alpha",
            "来源：项目",
            "允许的工具：read",
            "本次加载：1 次",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
    }

    #[test]
    fn install_derives_and_sanitizes_names() {
        assert_eq!(sanitize_skill_name("gobyexp-bench"), "gobyexp-bench");
        assert_eq!(sanitize_skill_name("Goby EXP/bench"), "Goby-EXP-bench");
        assert_eq!(sanitize_skill_name("///"), "");
    }

    #[test]
    fn parses_frontmatter_and_body() {
        let temp = Temp::new();
        let dir = temp.workspace().join(".duckweed/skills/pdf");
        fs::create_dir_all(&dir).expect("dir");
        let text = "---\nname: pdf-tools\ndescription: 处理 PDF 文件\ndisable-model-invocation: true\n---\n\n# 正文\n步骤";
        fs::write(dir.join("SKILL.md"), text).expect("write");
        let (front, body) = split_frontmatter(text);
        assert_eq!(front.get("name").map(String::as_str), Some("pdf-tools"));
        assert_eq!(
            front.get("description").map(String::as_str),
            Some("处理 PDF 文件")
        );
        assert_eq!(
            front.get("disable-model-invocation").map(String::as_str),
            Some("true")
        );
        assert!(body.starts_with("# 正文"), "{body}");

        let skill = parse_skill(&dir.join("SKILL.md"), &dir, SkillSource::Project).expect("skill");
        assert_eq!(skill.name, "pdf-tools");
        assert!(
            !skill.model_invocable,
            "frontmatter must hide it from the model"
        );
    }

    #[test]
    fn missing_frontmatter_or_description_is_skipped() {
        let temp = Temp::new();
        let dir = temp.workspace().join(".duckweed/skills/no-desc");
        fs::create_dir_all(&dir).expect("dir");
        fs::write(dir.join("SKILL.md"), "---\nname: no-desc\n---\n正文").expect("write");
        assert!(parse_skill(&dir.join("SKILL.md"), &dir, SkillSource::User).is_none());
    }

    #[test]
    fn project_skills_stay_hidden_until_the_workspace_is_trusted() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "project-only",
            "name: project-only\ndescription: 项目技能",
            "正文",
        );
        temp.write_skill(
            &temp.home().join(".duckweed/skills"),
            "global",
            "name: global\ndescription: 全局技能",
            "正文",
        );

        let untrusted =
            SkillRegistry::load_with_trust(&temp.workspace(), &temp.state(), &temp.home(), false);
        assert!(untrusted.get("project-only").is_none());
        assert!(untrusted.get("global").is_some(), "user skills still load");

        let trusted =
            SkillRegistry::load_with_trust(&temp.workspace(), &temp.state(), &temp.home(), true);
        assert!(trusted.get("project-only").is_some());

        // Trusting during a session re-scans without restarting.
        let mut registry =
            SkillRegistry::load_with_trust(&temp.workspace(), &temp.state(), &temp.home(), false);
        assert!(registry.get("project-only").is_none());
        registry.set_extra_roots(Vec::new(), &temp.home(), true);
        assert!(registry.get("project-only").is_some());
    }

    #[test]
    fn discovers_project_and_user_skills_with_project_override() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "shared",
            "name: shared\ndescription: 项目版",
            "项目正文",
        );
        temp.write_skill(
            &temp.home().join(".duckweed/skills"),
            "shared",
            "name: shared\ndescription: 用户版",
            "用户正文",
        );
        temp.write_skill(
            &temp.home().join(".agents/skills"),
            "only-user",
            "name: only-user\ndescription: 只在用户目录",
            "正文",
        );

        let registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        let names: Vec<&str> = registry
            .list()
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, vec!["only-user", "shared"]);
        let shared = registry.get("shared").expect("shared");
        assert_eq!(shared.description, "项目版", "project skill must win");
        assert_eq!(shared.source, SkillSource::Project);
        assert_eq!(
            registry.get("only-user").map(|skill| skill.source),
            Some(SkillSource::User)
        );
    }

    #[test]
    fn prompt_block_lists_only_enabled_model_invocable_skills() {
        let temp = Temp::new();
        let base = temp.workspace().join(".duckweed/skills");
        temp.write_skill(&base, "alpha", "name: alpha\ndescription: 甲", "A");
        temp.write_skill(
            &base,
            "manual",
            "name: manual\ndescription: 手动\ndisable-model-invocation: true",
            "M",
        );
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        let block = registry.prompt_block().expect("block");
        assert!(block.contains("alpha"), "{block}");
        assert!(block.contains("甲"), "{block}");
        assert!(
            !block.contains("manual"),
            "manual-only skill must stay hidden"
        );

        registry.set_enabled("alpha", false);
        assert!(
            registry.prompt_block().is_none(),
            "nothing left to advertise"
        );
    }

    #[test]
    fn enable_state_persists_and_reloads() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "alpha",
            "name: alpha\ndescription: 甲",
            "A",
        );
        {
            let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
            assert!(registry.set_enabled("alpha", false));
            assert!(
                !registry.set_enabled("ghost", false),
                "unknown names are refused"
            );
        }
        let text = fs::read_to_string(temp.state()).expect("state file");
        assert!(text.contains("alpha"), "{text}");

        let registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        assert!(!registry.get("alpha").expect("alpha").enabled);
        assert!(registry.prompt_block().is_none());
    }

    #[test]
    fn load_body_returns_instructions_and_explains_disabled() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "alpha",
            "name: alpha\ndescription: 甲",
            "# 步骤一",
        );
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        let body = registry.load_body("alpha");
        assert!(body.contains("【技能 alpha】"), "{body}");
        assert!(body.contains("# 步骤一"), "{body}");
        assert!(
            body.contains("目录："),
            "the model needs the base path: {body}"
        );

        registry.set_enabled("alpha", false);
        assert!(registry.load_body("alpha").contains("已被禁用"));
        assert!(registry.load_body("ghost").contains("未知技能"));
    }

    #[test]
    fn activation_loads_the_body_and_counts_usage() {
        let temp = Temp::new();
        temp.write_skill(
            &temp.workspace().join(".duckweed/skills"),
            "alpha",
            "name: alpha\ndescription: 甲",
            "正文",
        );
        let mut registry = load_with(&temp.workspace(), &temp.state(), &temp.home());
        assert!(registry.activate("alpha", "").contains("正文"));
        assert_eq!(registry.get("alpha").expect("alpha").usage, 1);
        assert!(registry.activate("ghost", "").contains("未知技能"));
    }

    // ---- GitHub / archive installation ----

    #[test]
    fn parses_github_urls() {
        let source = parse_github_source("https://github.com/acme/skills/tree/main/pdf-tools")
            .expect("parse")
            .expect("github");
        assert_eq!(source.owner, "acme");
        assert_eq!(source.repo, "skills");
        assert_eq!(source.reference.as_deref(), Some("main"));
        assert_eq!(source.path, "pdf-tools");

        let blob =
            parse_github_source("https://github.com/acme/skills/blob/main/pdf-tools/SKILL.md")
                .expect("parse")
                .expect("github");
        assert_eq!(blob.path, "pdf-tools");

        let raw = parse_github_source(
            "https://raw.githubusercontent.com/acme/skills/main/pdf-tools/SKILL.md",
        )
        .expect("parse")
        .expect("github");
        assert_eq!(raw.reference.as_deref(), Some("main"));
        assert_eq!(raw.path, "pdf-tools");

        let repo = parse_github_source("https://github.com/acme/skills")
            .expect("parse")
            .expect("github");
        assert!(repo.reference.is_none());
        assert!(repo.path.is_empty());

        assert!(parse_github_source("https://example.com/skill.md")
            .expect("parse")
            .is_none());
    }

    #[test]
    fn picks_the_shallowest_skill_root() {
        let paths = ["SKILL.md".to_string(), "references/a.txt".to_string()];
        assert_eq!(find_skill_root(paths.iter(), ""), Some(String::new()));

        let paths = [
            "pdf-tools/SKILL.md".to_string(),
            "pdf-tools/scripts/run.sh".to_string(),
            "other/README.md".to_string(),
        ];
        assert_eq!(
            find_skill_root(paths.iter(), "").as_deref(),
            Some("pdf-tools")
        );

        let ambiguous = ["a/SKILL.md".to_string(), "b/SKILL.md".to_string()];
        assert!(find_skill_root(ambiguous.iter(), "").is_none());

        let prefixed = ["repo-main/pdf-tools/SKILL.md".to_string()];
        assert_eq!(
            find_skill_root(prefixed.iter(), "repo-main/pdf-tools").as_deref(),
            Some("repo-main/pdf-tools")
        );
    }

    /// Build one tar header block.
    fn tar_header(name: &str, size: usize) -> [u8; 512] {
        let mut header = [0u8; 512];
        let name_bytes = name.as_bytes();
        let len = name_bytes.len().min(100);
        header[..len].copy_from_slice(&name_bytes[..len]);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size_field = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_field.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum_field = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_field.as_bytes());
        header
    }

    /// Build a raw tar archive.
    fn tar_bytes(files: &[(&str, &str)]) -> Vec<u8> {
        let mut archive = Vec::new();
        for (name, content) in files {
            archive.extend_from_slice(&tar_header(name, content.len()));
            archive.extend_from_slice(content.as_bytes());
            let padding = (512 - content.len() % 512) % 512;
            archive.extend(std::iter::repeat_n(0u8, padding));
        }
        archive.extend(std::iter::repeat_n(0u8, 1024));
        archive
    }

    /// Build a gzipped tar archive for the install test.
    fn tar_gz(files: &[(&str, &str)]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&tar_bytes(files)).expect("gzip");
        encoder.finish().expect("finish")
    }

    /// Serve one binary body with a Content-Length header.
    fn serve_bytes(body: Vec<u8>) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 4096];
            let _ = stream.read(&mut buffer);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        port
    }

    #[tokio::test]
    async fn installs_an_archive_with_companion_files() {
        let temp = Temp::new();
        let archive = tar_gz(&[
            (
                "pdf-tools/SKILL.md",
                "---\nname: pdf-tools\ndescription: 处理 PDF\n---\n\n# 正文",
            ),
            ("pdf-tools/scripts/run.sh", "#!/bin/sh\necho hi\n"),
            ("pdf-tools/references/guide.md", "参考"),
        ]);
        let port = serve_bytes(archive);
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        let message = install_from_url_with(
            &registry,
            &format!("http://127.0.0.1:{port}/pdf-tools.tar.gz"),
            None,
            SkillScope::Project,
            &temp.home(),
        )
        .await
        .expect("install");
        assert!(message.contains("已安装技能 pdf-tools"), "{message}");
        assert!(message.contains("3 个文件"), "{message}");
        let root = temp.workspace().join(".duckweed/skills/pdf-tools");
        assert!(root.join("SKILL.md").is_file());
        assert!(root.join("scripts/run.sh").is_file());
        assert_eq!(
            fs::read_to_string(root.join("references/guide.md")).expect("read"),
            "参考"
        );
    }

    #[tokio::test]
    async fn archive_install_skips_untracked_companion_notes() {
        let temp = Temp::new();
        // Two skills at the same depth are ambiguous: installing must fail
        // instead of picking one at random.
        let archive = tar_gz(&[
            ("a/SKILL.md", "---\nname: a\ndescription: a\n---\n"),
            ("b/SKILL.md", "---\nname: b\ndescription: b\n---\n"),
        ]);
        let port = serve_bytes(archive);
        let registry = std::sync::Arc::new(std::sync::Mutex::new(load_with(
            &temp.workspace(),
            &temp.state(),
            &temp.home(),
        )));
        let error = install_from_url_with(
            &registry,
            &format!("http://127.0.0.1:{port}/two.tar.gz"),
            None,
            SkillScope::Project,
            &temp.home(),
        )
        .await
        .expect_err("ambiguous archive");
        assert!(error.contains("SKILL.md"), "{error}");
    }

    #[test]
    fn tar_extraction_rejects_parent_paths() {
        let temp = Temp::new();
        let dest = temp.root.join("extract");
        fs::create_dir_all(&dest).expect("dest");
        let escape = format!("{}/evil.txt", dest.join("..").display());
        let payload = tar_bytes(&[("../evil.txt", "boom")]);
        let error = extract_tar(&payload, &dest).expect_err("must refuse");
        assert!(error.contains("不安全"), "{error}");
        assert!(!Path::new(&escape).exists());
    }

    #[test]
    fn github_path_encoding_keeps_slashes() {
        assert_eq!(encode_path("a b/c.md"), "a%20b/c.md");
        assert_eq!(percent_decode("a%20b"), "a b");
    }
}
