//! Skill use cases: install, rescan and per-skill environment edits.
//!
//! `/skill` and the skill panel do the same three writes; both go through the
//! functions here so a change to "what installing a skill also updates" has one
//! owner. Read-only views (list, show, the prompt block) stay in [`crate::skills`]
//! and are called directly by the front-ends.

use std::path::Path;

use crate::app::Services;

/// Install a skill from a `SKILL.md` URL or a local directory.
pub async fn install(
    services: &Services,
    source: &str,
    name: Option<&str>,
    scope: crate::skills::SkillScope,
) -> Result<String, String> {
    let source = source.trim();
    if source.starts_with("http://") || source.starts_with("https://") {
        crate::skills::install_from_url(&services.skills, source, name, scope).await
    } else {
        crate::skills::install_from_path(&services.skills, source, name, scope)
    }
}

/// Re-read the skill roots against this session's home directory.
///
/// Returns how many skills are visible afterwards, for the status line.
pub fn rescan(services: &Services, workspace: &Path, home: &Path) -> usize {
    match services.skills.lock() {
        Ok(mut registry) => {
            registry.rescan(workspace, home);
            registry.list().len()
        }
        Err(_) => 0,
    }
}

/// Store one `KEY=VALUE` environment pair for a skill.
///
/// `false` means the skill does not exist; the caller turns that into its own
/// message.
pub fn set_skill_env(services: &Services, name: &str, key: &str, value: &str) -> bool {
    services
        .skills
        .lock()
        .map(|mut registry| crate::skills::set_env(&mut registry, name, key, value))
        .unwrap_or(false)
}

/// Activate one skill for the next turn and return the body that joins the
/// conversation.
///
/// Failure messages are the ones [`crate::skills::SkillRegistry::activate`]
/// already produces ("未知技能" / "已被禁用"), so the front-ends keep their
/// wording; parsing them here is the single owner of that rule.
pub fn activate(services: &Services, name: &str, arguments: &str) -> Result<String, String> {
    let mut registry = services
        .skills
        .lock()
        .map_err(|_| "技能注册表不可用".to_string())?;
    let body = registry.activate(name, arguments);
    if body.contains("未知技能") || body.contains("已被禁用") {
        return Err(body);
    }
    Ok(body)
}

/// Clear the per-turn active skill state (`allowed-tools` lifetime).
pub fn clear_active(services: &Services) -> Result<(), String> {
    services
        .skills
        .lock()
        .map_err(|_| "技能注册表不可用".to_string())?
        .clear_active();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use crate::skills::{SkillRegistry, SkillScope};

    /// A temp workspace/home with an empty registry over it.
    fn fixture(tag: &str) -> (PathBuf, PathBuf, Services) {
        let base =
            std::env::temp_dir().join(format!("duckweed-skill-use-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        let home = base.join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        let registry =
            SkillRegistry::load_with_trust(&workspace, &home.join("skills.json"), &home, true);
        let mut services = Services::empty();
        services.skills = Arc::new(Mutex::new(registry));
        (workspace, home, services)
    }

    fn write_skill(dir: &std::path::Path, name: &str, description: &str) {
        std::fs::create_dir_all(dir).expect("skill dir");
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n正文"),
        )
        .expect("SKILL.md");
    }

    fn names(services: &Services) -> Vec<String> {
        services
            .skills
            .lock()
            .expect("lock")
            .list()
            .iter()
            .map(|skill| skill.name.clone())
            .collect()
    }

    #[tokio::test]
    async fn installs_a_local_skill_into_the_project() {
        let (workspace, _home, services) = fixture("install");
        let source = workspace.parent().expect("base").join("source");
        write_skill(&source, "demo", "演示技能");

        let message = install(
            &services,
            source.to_str().expect("path"),
            None,
            SkillScope::Project,
        )
        .await
        .expect("install");
        assert!(message.contains("demo"), "{message}");
        assert_eq!(names(&services), vec!["demo".to_string()]);
        assert!(workspace
            .join(".duckweed")
            .join("skills")
            .join("demo")
            .join("SKILL.md")
            .is_file());
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[tokio::test]
    async fn a_missing_source_is_reported() {
        let (workspace, _home, services) = fixture("missing");
        let error = install(&services, "/definitely/not/here", None, SkillScope::Project)
            .await
            .expect_err("missing source");
        assert!(!error.is_empty());
        assert!(names(&services).is_empty());
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn rescan_picks_up_skills_written_after_the_registry_loaded() {
        let (workspace, home, services) = fixture("rescan");
        let dir = workspace.join(".duckweed").join("skills").join("late");
        write_skill(&dir, "late", "后来才出现的技能");
        assert!(
            names(&services).is_empty(),
            "the registry loaded before it existed"
        );

        assert_eq!(rescan(&services, &workspace, &home), 1);
        assert_eq!(names(&services), vec!["late".to_string()]);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn set_skill_env_rewrites_the_frontmatter() {
        let (workspace, home, services) = fixture("env");
        let dir = workspace.join(".duckweed").join("skills").join("demo");
        write_skill(&dir, "demo", "演示技能");
        assert_eq!(
            rescan(&services, &workspace, &home),
            1,
            "the skill is visible"
        );

        assert!(
            set_skill_env(&services, "demo", "TOKEN", "abc"),
            "the skill exists"
        );
        let text = std::fs::read_to_string(dir.join("SKILL.md")).expect("read");
        assert!(text.contains("TOKEN"), "{text}");
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn activating_a_skill_returns_its_body_and_unknown_names_are_errors() {
        let (workspace, home, services) = fixture("activate");
        write_skill(
            &workspace.join(".duckweed").join("skills").join("demo"),
            "demo",
            "演示技能",
        );
        rescan(&services, &workspace, &home);

        let body = activate(&services, "demo", "看入口").expect("activate");
        assert!(body.contains("正文"), "{body}");
        clear_active(&services).expect("clear");

        let error = activate(&services, "nope", "").expect_err("unknown");
        assert!(error.contains("未知技能"), "{error}");
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn set_skill_env_reports_an_unknown_skill() {
        let (workspace, _home, services) = fixture("env-missing");
        assert!(!set_skill_env(&services, "nope", "TOKEN", "abc"));
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }
}
