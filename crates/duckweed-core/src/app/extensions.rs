//! Extension-configuration use cases: the one place that knows what a plugin
//! change has to re-read.
//!
//! Enabling, disabling, installing or removing a plugin moves more than the
//! registry: it changes the hook groups the plugin contributes, the skill roots
//! it adds, and the MCP servers it declares. The MCP hub keeps its own copy of
//! the contributed servers in `plugin_servers` — it is refreshed only by
//! `McpHub::reload`, never by `refresh` or the change polling — so a caller
//! that reloads the registry and forgets the hub leaves the session half
//! configured.
//!
//! That is exactly what the panels used to do: `/plugin enable|disable` went
//! through the command handler and re-synced MCP, while the panel's toggle and
//! uninstall did not. Every mutation therefore goes through one of the
//! functions below, all of which end in [`resync`]; front-ends only render the
//! returned line.

use std::path::Path;

use serde_json::Value;

use crate::app::Services;
use crate::config_file::StoredConfig;
use crate::mcp::McpScope;
use crate::tools::websearch::SearchSettings;

/// Re-read the plugin-fed services.
///
/// The order matters and is the reason this lives here instead of in a
/// front-end: the hook groups and skill roots come from the *new* plugin set.
/// Model-client rebuilds stay with the caller, because only it knows the
/// model, thinking level and system override.
pub fn refresh_surfaces(services: &Services, workspace: &Path, home: &Path) {
    let trusted = services.trust.get().trusted();
    crate::plugins::reload(&services.plugins, workspace, home, trusted);
    let plugins = services.plugins.get();
    let hooks = crate::hooks::Hooks::load(workspace, home, trusted, plugins.hook_groups());
    services.hooks.set(hooks);
    if let Ok(mut skills) = services.skills.lock() {
        skills.set_extra_roots(plugins.skill_roots(), home, trusted);
    }
}

/// Reconnect the MCP hub against the current plugin-contributed servers.
///
/// Async because connecting is; the hub owns the connections, so this only
/// hands over the new server set.
pub async fn sync_servers(services: &Services) {
    let servers = services.plugins.get().mcp_servers();
    services.mcp.reload(servers).await;
}

/// Re-read every surface a plugin or trust change feeds, including MCP.
pub async fn resync(services: &Services, workspace: &Path, home: &Path) {
    refresh_surfaces(services, workspace, home);
    sync_servers(services).await;
}

/// Enable or disable one plugin.
pub async fn set_plugin_enabled(
    services: &Services,
    workspace: &Path,
    home: &Path,
    name: &str,
    enabled: bool,
) -> Result<String, String> {
    crate::plugins::set_enabled_in(&services.plugins, name, enabled)?;
    resync(services, workspace, home).await;
    Ok(format!(
        "插件 {name} 已{}",
        if enabled { "启用" } else { "禁用" }
    ))
}

/// Remove one user-scope plugin and its files.
pub async fn remove_plugin(
    services: &Services,
    workspace: &Path,
    home: &Path,
    name: &str,
) -> Result<String, String> {
    crate::plugins::remove_from(&services.plugins, name)?;
    resync(services, workspace, home).await;
    Ok(format!("已删除插件 {name}"))
}

/// Install a plugin from a local directory or a git URL.
pub async fn install_plugin(
    services: &Services,
    workspace: &Path,
    home: &Path,
    source: &str,
    name: Option<&str>,
) -> Result<String, String> {
    let message = crate::plugins::install_from_source(source, name, home).await?;
    resync(services, workspace, home).await;
    Ok(message)
}

/// Re-read the plugin roots after the user edited them by hand.
pub async fn reload_plugins(
    services: &Services,
    workspace: &Path,
    home: &Path,
) -> Result<String, String> {
    resync(services, workspace, home).await;
    Ok("已重新加载插件、Hooks、技能与 MCP 配置".to_string())
}

/// Enable or disable one skill; returns the line both front-ends show.
///
/// The panels and `/skill enable|disable` used to reach into the registry
/// themselves, so the message and the failure case could drift; the use case
/// owns both now. Rebuilding the client stays with the caller (only it knows
/// the model and system override).
pub fn set_skill_enabled(services: &Services, name: &str, enabled: bool) -> Result<String, String> {
    let mut registry = services
        .skills
        .lock()
        .map_err(|_| "技能注册表不可用".to_string())?;
    if !registry.set_enabled(name, enabled) {
        return Err(format!("没有名为 {name} 的技能"));
    }
    Ok(format!(
        "技能 {name} 已{}",
        if enabled { "启用" } else { "禁用" }
    ))
}

/// Uninstall one skill and its files.
pub fn uninstall_skill(services: &Services, name: &str) -> Result<String, String> {
    services
        .skills
        .lock()
        .map_err(|_| "技能注册表不可用".to_string())?
        .uninstall(name)
}

/// Add one MCP server to its scope file and connect it.
pub async fn add_mcp_server(
    services: &Services,
    scope: McpScope,
    name: &str,
    entry: Value,
) -> Result<String, String> {
    services.mcp.add(scope, name, entry).await
}

/// Remove one MCP server from its scope file and disconnect it.
pub async fn remove_mcp_server(services: &Services, name: &str) -> Result<String, String> {
    services.mcp.remove(name).await
}

/// Enable or disable one MCP server; an enabled server reconnects.
pub async fn set_mcp_server_enabled(
    services: &Services,
    name: &str,
    enabled: bool,
) -> Result<String, String> {
    services.mcp.set_enabled(name, enabled).await
}

/// Reconnect one MCP server and report how many tools it exposes.
///
/// The command and the panel show different lines around the same action; both
/// build their sentence from the returned count instead of each calling the hub.
pub async fn reconnect_mcp_server(services: &Services, name: &str) -> Result<usize, String> {
    services.mcp.connect(name).await?;
    Ok(services
        .mcp
        .view(name)
        .map(|view| view.tools.len())
        .unwrap_or(0))
}

/// Reconnect every configured MCP server.
pub async fn reconnect_all_mcp(services: &Services) {
    services.mcp.connect_all().await;
}

/// Apply a web-search settings change in the session and persist it.
///
/// The order is the reason this lives here: the running tools must see the new
/// settings even when writing `config.json` fails (`Ok`/`Err` reports the
/// failure after the in-session change). `change` and the artifacts of the
/// caller's model configuration are passed in because only the session knows
/// its client; `persist` is a callback so a front-end can keep the write policy
/// (the TUI skips real writes under `cfg(test)`, the web front-end may use a
/// different store).
///
/// Contract: with `base = None` the change is **session-only** — the memory is
/// updated and the error says so. The persisted value is always the complete
/// current settings (`SearchSettings`), not only this call's fields, so the next
/// call that has a `base` saves session-only changes too. This matches the
/// pre-hardening TUI behaviour and the user's mental model of "current
/// settings".
pub fn update_search_settings<F, P>(
    services: &Services,
    base: Option<StoredConfig>,
    change: F,
    persist: P,
) -> Result<(), String>
where
    F: FnOnce(&mut SearchSettings),
    P: FnOnce(&StoredConfig) -> Result<(), String>,
{
    // Clone, mutate and publish under the slot's lock: two callers updating
    // different fields cannot read the same old value and overwrite each other.
    services.search.update(|settings| change(settings));
    let Some(base) = base else {
        return Err("尚未连接模型，搜索配置暂时只在本次会话生效".to_string());
    };
    // The persistence lock orders file writes; re-reading the settings after
    // taking it makes the last write carry the latest in-memory value even when
    // the callers reached this point out of order. It is held across `persist`
    // (the callback must not call back into this function) but never across the
    // search slot's lock.
    let guard = services
        .search_persist
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let stored = base.with_search(services.search.get().to_stored());
    let result = persist(&stored).map_err(|error| format!("写入 config.json 失败：{error}"));
    drop(guard);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use crate::mcp::McpHub;
    use crate::plugins::PluginRegistry;

    /// A workspace and home where `home` carries one user-scope plugin that
    /// declares an MCP server.
    fn fixture(tag: &str) -> (PathBuf, PathBuf) {
        let base =
            std::env::temp_dir().join(format!("duckweed-extensions-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        let home = base.join("home");
        let plugin = home.join(".duckweed").join("plugins").join("demo");
        std::fs::create_dir_all(&plugin).expect("plugin dir");
        std::fs::write(
            plugin.join("plugin.json"),
            serde_json::json!({
                "name": "demo",
                "mcpServers": { "demo-srv": { "command": "true" } }
            })
            .to_string(),
        )
        .expect("manifest");
        (workspace, home)
    }

    /// Services whose plugin registry and MCP hub both know about `demo-srv`.
    fn services_with_plugin(workspace: &Path, home: &Path) -> Services {
        let mut services = Services::empty();
        let plugins = PluginRegistry::load(workspace, home, false);
        services.mcp = std::sync::Arc::new(McpHub::load_with(
            workspace,
            home,
            false,
            plugins.mcp_servers(),
        ));
        services.plugins = crate::app::services::Slot::new(plugins);
        services
    }

    fn server_names(services: &Services) -> Vec<String> {
        services
            .mcp
            .views()
            .into_iter()
            .map(|view| view.name)
            .collect()
    }

    #[test]
    fn the_fixture_starts_with_the_plugin_server() {
        let (workspace, home) = fixture("baseline");
        let services = services_with_plugin(&workspace, &home);
        assert_eq!(server_names(&services), vec!["demo-srv".to_string()]);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[tokio::test]
    async fn disabling_a_plugin_drops_its_mcp_servers() {
        let (workspace, home) = fixture("disable");
        let services = services_with_plugin(&workspace, &home);
        assert_eq!(server_names(&services), vec!["demo-srv".to_string()]);

        let message = set_plugin_enabled(&services, &workspace, &home, "demo", false)
            .await
            .expect("disable");
        assert!(message.contains("已禁用"), "{message}");
        assert!(
            server_names(&services).is_empty(),
            "the hub must forget the servers of a disabled plugin: {:?}",
            server_names(&services)
        );
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[tokio::test]
    async fn removing_a_plugin_drops_its_mcp_servers() {
        let (workspace, home) = fixture("remove");
        let services = services_with_plugin(&workspace, &home);

        let message = remove_plugin(&services, &workspace, &home, "demo")
            .await
            .expect("remove");
        assert!(message.contains("已删除"), "{message}");
        assert!(
            server_names(&services).is_empty(),
            "the hub must forget the servers of a removed plugin: {:?}",
            server_names(&services)
        );
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[tokio::test]
    async fn a_reload_keeps_the_plugin_servers() {
        let (workspace, home) = fixture("reload");
        let services = services_with_plugin(&workspace, &home);

        reload_plugins(&services, &workspace, &home)
            .await
            .expect("reload");
        assert_eq!(
            server_names(&services),
            vec!["demo-srv".to_string()],
            "a reload must not drop the servers an enabled plugin still declares"
        );
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[tokio::test]
    async fn an_unknown_plugin_is_reported() {
        let (workspace, home) = fixture("unknown");
        let services = services_with_plugin(&workspace, &home);

        let error = set_plugin_enabled(&services, &workspace, &home, "nope", false)
            .await
            .expect_err("unknown plugin");
        assert!(error.contains("nope"), "{error}");
        assert_eq!(
            server_names(&services),
            vec!["demo-srv".to_string()],
            "a failed mutation must leave the hub untouched"
        );
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[tokio::test]
    async fn reconnecting_an_unknown_server_reports_the_hub_error() {
        let services = Services::empty();
        let error = reconnect_mcp_server(&services, "missing")
            .await
            .expect_err("unknown server");
        assert!(error.contains("没有名为 missing"), "{error}");
    }

    #[tokio::test]
    async fn reconnecting_every_server_accepts_an_empty_configuration() {
        let services = Services::empty();
        reconnect_all_mcp(&services).await;
    }

    #[test]
    fn a_skill_toggle_reports_unknown_names() {
        let services = Services::empty();
        let error = set_skill_enabled(&services, "missing", true).expect_err("unknown");
        assert!(error.contains("missing"), "{error}");
        let error = uninstall_skill(&services, "missing").expect_err("unknown");
        assert!(error.contains("missing"), "{error}");
    }

    #[tokio::test]
    async fn mcp_mutations_report_unknown_servers() {
        let services = Services::empty();
        let error = set_mcp_server_enabled(&services, "missing", true)
            .await
            .expect_err("unknown");
        assert!(error.contains("missing"), "{error}");
        let error = remove_mcp_server(&services, "missing")
            .await
            .expect_err("unknown");
        assert!(error.contains("missing"), "{error}");
        let error = add_mcp_server(
            &services,
            McpScope::Project,
            "bad name",
            serde_json::json!({}),
        )
        .await
        .expect_err("invalid name");
        assert!(error.contains("服务器名"), "{error}");
    }

    #[test]
    fn a_search_change_applies_before_the_persist_failure_is_reported() {
        let services = Services::empty();
        let error = update_search_settings(
            &services,
            None,
            |settings| settings.provider = Some("brave".to_string()),
            |_| Ok(()),
        )
        .expect_err("no model config to merge with");
        assert!(error.contains("本次会话生效"), "{error}");
        assert_eq!(
            services.search.get().provider.as_deref(),
            Some("brave"),
            "the running tools must see the change even when persisting cannot start"
        );
    }

    #[test]
    fn a_search_change_is_merged_into_the_persisted_config() {
        let services = Services::empty();
        let base = StoredConfig::new(
            harness_llm::ApiFormat::OpenAiChat,
            "https://api.example/v1".to_string(),
            "k".to_string(),
            "mock-model".to_string(),
            harness_llm::ThinkingLevel::Off,
        );
        let mut persisted = None;
        update_search_settings(
            &services,
            Some(base),
            |settings| {
                settings.provider = Some("duckduckgo".to_string());
                settings.base_url = Some("https://gateway.example".to_string());
            },
            |stored| {
                persisted = Some(stored.clone());
                Ok(())
            },
        )
        .expect("persisted");
        let stored = persisted.expect("callback");
        assert_eq!(stored.model, "mock-model");
        assert_eq!(stored.search.provider.as_deref(), Some("duckduckgo"));
    }

    #[test]
    fn a_persist_failure_is_reported_after_the_change() {
        let services = Services::empty();
        let base = StoredConfig::new(
            harness_llm::ApiFormat::OpenAiChat,
            "https://api.example/v1".to_string(),
            "k".to_string(),
            "mock-model".to_string(),
            harness_llm::ThinkingLevel::Off,
        );
        let error = update_search_settings(
            &services,
            Some(base),
            |settings| settings.provider = Some("brave".to_string()),
            |_| Err("disk full".to_string()),
        )
        .expect_err("persist error");
        assert!(error.contains("写入 config.json 失败"), "{error}");
        assert!(error.contains("disk full"), "{error}");
        assert_eq!(services.search.get().provider.as_deref(), Some("brave"));
    }

    fn stored_config() -> StoredConfig {
        StoredConfig::new(
            harness_llm::ApiFormat::OpenAiChat,
            "https://api.example/v1".to_string(),
            "k".to_string(),
            "mock-model".to_string(),
            harness_llm::ThinkingLevel::Off,
        )
    }

    /// Run two competing updates and return the values the persist callback saw.
    fn race_search_updates(
        services: &std::sync::Arc<Services>,
    ) -> Vec<(Option<String>, Option<String>)> {
        use std::sync::{Barrier, Mutex};
        use std::thread;
        use std::time::Duration;

        let barrier = std::sync::Arc::new(Barrier::new(2));
        let persisted = std::sync::Arc::new(Mutex::new(Vec::new()));

        let provider_services = services.clone();
        let provider_barrier = barrier.clone();
        let provider_persisted = persisted.clone();
        let provider = thread::spawn(move || {
            provider_barrier.wait();
            update_search_settings(
                &provider_services,
                Some(stored_config()),
                |settings| {
                    // Widen the read-modify-write window: the update must be
                    // atomic, so a concurrent writer cannot interleave here.
                    thread::sleep(Duration::from_millis(1));
                    settings.provider = Some("brave".to_string());
                },
                |stored| {
                    provider_persisted.lock().expect("lock").push((
                        stored.search.provider.clone(),
                        stored.search.base_url.clone(),
                    ));
                    Ok(())
                },
            )
            .expect("persist");
        });

        let url_services = services.clone();
        let url_barrier = barrier.clone();
        let url_persisted = persisted.clone();
        let url = thread::spawn(move || {
            url_barrier.wait();
            update_search_settings(
                &url_services,
                Some(stored_config()),
                |settings| {
                    thread::sleep(Duration::from_millis(1));
                    settings.base_url = Some("https://gateway.example".to_string());
                },
                |stored| {
                    url_persisted.lock().expect("lock").push((
                        stored.search.provider.clone(),
                        stored.search.base_url.clone(),
                    ));
                    Ok(())
                },
            )
            .expect("persist");
        });

        provider.join().expect("provider thread");
        url.join().expect("url thread");
        let seen = persisted.lock().expect("lock").clone();
        seen
    }

    #[test]
    fn a_session_only_change_is_carried_by_the_next_save() {
        // Contract, not an accident: a `base = None` update only changes the
        // session, but the next save persists the complete current settings, so
        // it carries that session-only change along (the pre-hardening TUI
        // behaved the same way).
        let services = Services::empty();
        let error = update_search_settings(
            &services,
            None,
            |settings| settings.provider = Some("brave".to_string()),
            |_| panic!("there is no model config to persist with"),
        )
        .expect_err("session-only update");
        assert!(error.contains("本次会话生效"), "{error}");

        let mut persisted = None;
        update_search_settings(
            &services,
            Some(stored_config()),
            |settings| settings.base_url = Some("https://gateway.example".to_string()),
            |stored| {
                persisted = Some(stored.clone());
                Ok(())
            },
        )
        .expect("persist");
        let stored = persisted.expect("callback");
        assert_eq!(
            stored.search.provider.as_deref(),
            Some("brave"),
            "the session-only provider change is saved with the next write"
        );
        assert_eq!(
            stored.search.base_url.as_deref(),
            Some("https://gateway.example")
        );
    }

    #[test]
    fn the_persist_callback_sees_the_updated_settings() {
        let services = Services::empty();
        let mut persisted = None;
        update_search_settings(
            &services,
            Some(stored_config()),
            |settings| {
                settings.provider = Some("brave".to_string());
                settings.base_url = Some("https://gateway.example".to_string());
            },
            |stored| {
                persisted = Some(stored.clone());
                Ok(())
            },
        )
        .expect("persist");

        let stored = persisted.expect("callback");
        assert_eq!(stored.search.provider.as_deref(), Some("brave"));
        assert_eq!(
            stored.search.base_url.as_deref(),
            Some("https://gateway.example")
        );
        let memory = services.search.get();
        assert_eq!(memory.provider.as_deref(), Some("brave"));
        assert_eq!(memory.base_url.as_deref(), Some("https://gateway.example"));
    }

    #[test]
    fn concurrent_search_updates_keep_every_field() {
        let services = std::sync::Arc::new(Services::empty());
        for _ in 0..200 {
            services.search.set(SearchSettings::default());
            race_search_updates(&services);
            let settings = services.search.get();
            assert_eq!(
                settings.provider.as_deref(),
                Some("brave"),
                "the provider update must survive the concurrent base-url update"
            );
            assert_eq!(
                settings.base_url.as_deref(),
                Some("https://gateway.example"),
                "the base-url update must survive the concurrent provider update"
            );
        }
    }

    #[test]
    fn concurrent_search_updates_persist_the_latest_value_last() {
        let services = std::sync::Arc::new(Services::empty());
        for _ in 0..50 {
            services.search.set(SearchSettings::default());
            let seen = race_search_updates(&services);
            let last = seen.last().expect("persist callback");
            assert_eq!(
                last.0.as_deref(),
                Some("brave"),
                "the last write must carry the provider update: {seen:?}"
            );
            assert_eq!(
                last.1.as_deref(),
                Some("https://gateway.example"),
                "the last write must carry the base-url update: {seen:?}"
            );
        }
    }
}
