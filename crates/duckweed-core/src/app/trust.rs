//! Project-trust use cases.
//!
//! Trusting or forgetting a project moves the trust store, the MCP hub's
//! project flag and every plugin-fed service. The functions here own that
//! sequence; the front-ends only render the returned line.

use std::path::Path;

use crate::app::Services;

/// Trust this workspace and apply the decision to the services.
///
/// The trust store, the trust slot and the MCP hub's project flag move
/// together; re-reading the plugin-fed surfaces stays with
/// [`crate::app::extensions::resync`] because only the caller knows when it is
/// safe to reconnect (the TUI runs it off the UI thread).
pub fn grant(services: &Services, workspace: &Path, home: &Path) -> Result<(), String> {
    let trust = crate::trust::trust(workspace, home)?;
    apply(services, trust);
    Ok(())
}

/// Remember that this workspace's project scope stays unloaded.
pub fn decline(services: &Services, workspace: &Path, home: &Path) -> Result<(), String> {
    let trust = crate::trust::decline(workspace, home)?;
    apply(services, trust);
    Ok(())
}

fn apply(services: &Services, trust: crate::trust::ProjectTrust) {
    services.mcp.set_project_trusted(trust.trusted());
    services.trust.set(trust);
}

/// Forget the stored decision for this workspace and unload project scope.
pub async fn revoke(services: &Services, workspace: &Path, home: &Path) -> Result<String, String> {
    let trust = crate::trust::forget(workspace, home)?;
    services.trust.set(trust);
    services.mcp.set_project_trusted(false);
    crate::app::extensions::resync(services, workspace, home).await;
    Ok("已撤销项目信任，项目级 MCP 服务器已断开".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    fn fixture(tag: &str) -> (PathBuf, PathBuf, Services) {
        let base =
            std::env::temp_dir().join(format!("duckweed-trust-use-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        let home = base.join("home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        // Without project-scope resources there is nothing to unload, and
        // `forget` correctly reports the workspace as still trusted.
        std::fs::write(workspace.join(".duckweed/mcp.json"), "{\"mcpServers\":{}}")
            .expect("mcp.json");
        (workspace, home, Services::empty())
    }

    #[test]
    fn granting_and_declining_apply_the_decision_to_the_services() {
        let fixture_base =
            std::env::temp_dir().join(format!("duckweed-trust-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&fixture_base);
        let workspace = fixture_base.join("workspace");
        let home = fixture_base.join("home");
        std::fs::create_dir_all(workspace.join(".duckweed")).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::write(workspace.join(".duckweed/mcp.json"), "{\"mcpServers\":{}}")
            .expect("mcp.json");
        let services = Services::empty();
        assert!(!services.trust.get().trusted());

        grant(&services, &workspace, &home).expect("grant");
        assert!(services.trust.get().trusted(), "the decision is applied");

        decline(&services, &workspace, &home).expect("decline");
        assert!(
            !services.trust.get().trusted(),
            "declining keeps the project scope unloaded"
        );
        let _ = std::fs::remove_dir_all(fixture_base);
    }

    #[tokio::test]
    async fn revoking_a_project_clears_the_decision_and_unloads_scope() {
        let (workspace, home, services) = fixture("forget");
        let trusted = crate::trust::trust(&workspace, &home).expect("trust");
        services.trust.set(trusted);
        assert!(services.trust.get().trusted());

        let message = revoke(&services, &workspace, &home).await.expect("forget");
        assert!(message.contains("已撤销"), "{message}");
        assert!(!services.trust.get().trusted(), "the decision is forgotten");
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }
}
