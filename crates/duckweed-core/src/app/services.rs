//! Session-wide services, assembled once and handed to everything that needs
//! them.
//!
//! Hooks, memory, plugins, background tasks, async sub-agents, skills and MCP
//! used to live in process-wide statics reached through `current()` /
//! `manager()`. That made the dependency invisible at the call site, forced
//! tests to swap the globals behind `cfg(test)`, and kept a second front-end
//! (`plain`) from reusing them. [`Services`] owns the handles instead: the
//! composition root builds it, and every caller receives it as a parameter.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::hooks::Hooks;
use crate::mcp::McpHub;
use crate::memory::MemoryStore;
use crate::plugins::PluginRegistry;
use crate::skills::SkillRegistry;
use crate::subagent::SubagentPool;
use crate::tasks::TaskManager;
use crate::tools::websearch::SearchSettings;
use crate::tools::BashLimits;
use crate::trust::ProjectTrust;

/// A replaceable service.
///
/// Reloading a service (`/hooks reload`, `/plugin install`, `/memory remove`)
/// must stay visible to tasks that already hold a handle, so the slot keeps an
/// `Arc` that readers clone and the owner swaps.
pub struct Slot<T> {
    inner: Mutex<Arc<T>>,
}

impl<T> Slot<T> {
    pub fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(Arc::new(value)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Arc<T>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Current value; cheap to call on every use.
    pub fn get(&self) -> Arc<T> {
        self.lock().clone()
    }

    /// Replace the value and return the new handle.
    pub fn set(&self, value: T) -> Arc<T> {
        let value = Arc::new(value);
        *self.lock() = value.clone();
        value
    }

    /// Mutate a clone and publish it back, so on-disk and in-memory state stay
    /// in sync without handing out a mutable borrow of the shared value.
    pub fn update<R>(&self, operation: impl FnOnce(&mut T) -> R) -> R
    where
        T: Clone,
    {
        let mut slot = self.lock();
        let mut value = (**slot).clone();
        let result = operation(&mut value);
        *slot = Arc::new(value);
        result
    }
}

impl<T> Clone for Slot<T>
where
    T: Clone,
{
    fn clone(&self) -> Self {
        Self::new((*self.get()).clone())
    }
}

impl<T> std::fmt::Debug for Slot<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Slot").finish_non_exhaustive()
    }
}

/// Knobs read from the environment once, before any UI starts.
///
/// They used to live in separate `OnceLock`s; the second write silently failed,
/// so two sessions in one process could not choose different budgets. Passing
/// them explicitly keeps the values with the session that uses them.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Model requests allowed per agent run.
    pub(crate) max_rounds: usize,
    /// Sub-agents allowed to run at the same time.
    pub max_subagents: usize,
    /// Wall-clock limits for `bash` / `pwsh`.
    pub(crate) bash: BashLimits,
    /// Whether a finished run is scanned for durable memory notes. One extra
    /// small request per meaningful turn, so it is a startup knob
    /// (`DUCKWEED_AUTO_MEMORY`) and can also be toggled with `/memory auto`.
    pub(crate) auto_memory: bool,
}

impl Limits {
    /// Parse every startup limit, reporting the first malformed value.
    pub fn from_env() -> Result<Self, String> {
        Ok(Self {
            max_rounds: crate::agent::parse_max_rounds(|name| std::env::var(name).ok())?,
            max_subagents: crate::subagent::parse_max_concurrent(|name| std::env::var(name).ok())?,
            bash: BashLimits::from_env()?,
            auto_memory: crate::auto_memory::enabled_from_env(|name| std::env::var(name).ok())?,
        })
    }

    /// The defaults, for tests and for `Services::empty`.
    pub fn defaults() -> Self {
        Self {
            max_rounds: crate::agent::DEFAULT_MAX_ROUNDS,
            max_subagents: crate::subagent::DEFAULT_MAX_CONCURRENT,
            bash: BashLimits::defaults(),
            auto_memory: true,
        }
    }
}

/// Everything a session needs from its environment.
pub struct Services {
    /// Hook groups of this session; replaced by `/hooks reload`.
    pub hooks: Slot<Hooks>,
    /// Cross-session memory; replaced when a note is written.
    pub memory: Slot<MemoryStore>,
    /// Installed plugins; replaced by `/plugin` commands.
    pub plugins: Slot<PluginRegistry>,
    /// Background tasks and PTY sessions.
    pub tasks: Arc<TaskManager>,
    /// Sub-agents started with `wait: false` that are still running.
    pub subagents: Arc<SubagentPool>,
    /// Discovered skills and their enable state.
    pub skills: Arc<Mutex<SkillRegistry>>,
    /// MCP servers, their connections and their tools.
    pub mcp: Arc<McpHub>,
    /// Whether this workspace may load project-scope extensions; replaced when
    /// the user runs `/trust` or `/trust forget`.
    pub trust: Slot<ProjectTrust>,
    /// Web search backends and keys; replaced by `/search`.
    pub search: Slot<SearchSettings>,
    /// Serialises writes of the persisted search block. Only the persistence
    /// path of `update_search_settings` takes it, so a later file write cannot
    /// carry an older in-memory snapshot when two callers update settings
    /// concurrently.
    pub(crate) search_persist: Mutex<()>,
    /// Startup limits; fixed for the lifetime of the session.
    pub limits: Limits,
}

impl Services {
    /// Load every service for one workspace.
    ///
    /// The order matters: trust decides whether project-scope plugins load,
    /// plugins contribute hook groups and MCP servers, and skills learn the
    /// extra roots plugins provide.
    pub(crate) fn load(workspace: &Path, home: &Path, limits: Limits) -> Self {
        // `/search` writes this block; environment variables still win at use.
        let search = crate::config_file::load()
            .map(|config| SearchSettings::from_stored(&config.search))
            .unwrap_or_default();
        let trust = ProjectTrust::evaluate(workspace, home);
        let plugins = PluginRegistry::load(workspace, home, trust.trusted());
        let hooks = Hooks::load(workspace, home, trust.trusted(), plugins.hook_groups());
        let state = home.join(".duckweed").join("skills.json");
        let mut skills = SkillRegistry::load_with_trust(workspace, &state, home, trust.trusted());
        skills.set_extra_roots(plugins.skill_roots(), home, trust.trusted());
        Self {
            hooks: Slot::new(hooks),
            memory: Slot::new(MemoryStore::load(workspace, home)),
            plugins: Slot::new(plugins.clone()),
            tasks: Arc::new(TaskManager::default()),
            subagents: Arc::new(SubagentPool::new(limits.max_subagents)),
            skills: Arc::new(Mutex::new(skills)),
            mcp: Arc::new(McpHub::load_with(
                workspace,
                home,
                trust.trusted(),
                plugins.mcp_servers(),
            )),
            trust: Slot::new(trust),
            search: Slot::new(search),
            search_persist: Mutex::new(()),
            limits,
        }
    }

    /// Empty services: no hooks, no plugins, no servers, no skills.
    ///
    /// Tests and `--plain` start from here so a developer's own configuration
    /// never leaks into assertions or into a scripted run.
    pub fn empty() -> Self {
        let limits = Limits::defaults();
        Self {
            hooks: Slot::new(Hooks::default()),
            memory: Slot::new(MemoryStore::empty()),
            plugins: Slot::new(PluginRegistry::default()),
            tasks: Arc::new(TaskManager::default()),
            subagents: Arc::new(SubagentPool::new(limits.max_subagents)),
            skills: Arc::new(Mutex::new(SkillRegistry::empty())),
            mcp: Arc::new(McpHub::empty()),
            trust: Slot::new(ProjectTrust::untrusted()),
            search: Slot::new(SearchSettings::default()),
            search_persist: Mutex::new(()),
            limits,
        }
    }
}

impl std::fmt::Debug for Services {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Services")
            .field("hooks", &self.hooks)
            .field("plugins", &self.plugins)
            .field("tasks", &self.tasks)
            .field("trust", &self.trust.get().trusted())
            .field("search", &format!("{:?}", self.search.get()))
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_publishes_replacements_to_existing_readers() {
        let slot = Slot::new(1u32);
        let before = slot.get();
        assert_eq!(*before, 1);
        slot.set(2);
        assert_eq!(*slot.get(), 2, "new readers see the replacement");
        assert_eq!(*before, 1, "an old handle keeps its own value");
    }

    #[test]
    fn a_slot_update_mutates_and_publishes() {
        let slot = Slot::new(vec![1, 2]);
        let doubled = slot.update(|value| {
            value.push(3);
            value.iter().sum::<i32>()
        });
        assert_eq!(doubled, 6);
        assert_eq!(*slot.get(), vec![1, 2, 3]);
    }

    #[test]
    fn empty_services_carry_nothing() {
        let services = Services::empty();
        assert!(services.plugins.get().list().is_empty());
        assert!(services.skills.lock().expect("lock").list().is_empty());
        assert!(!services.trust.get().trusted());
        assert_eq!(services.subagents.pending(), 0);
        assert!(services.search.get().deepseek_api_key.is_none());
    }
}
