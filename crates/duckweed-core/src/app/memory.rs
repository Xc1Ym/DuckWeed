//! Cross-session memory use cases.
//!
//! `/memory add|remove`, the settings panel and the automatic capture write the
//! same store; the functions here own the "which scope, which index" translation
//! so the entry points cannot drift. Search and listing are read-only and stay
//! in [`crate::memory`]; the extraction prompt lives in [`crate::auto_memory`].

use crate::app::Services;
use crate::auto_memory::CapturedNote;
use crate::memory::MemoryScope;

/// Save a note in the project scope.
///
/// This is what both `/memory add` and the panel's "add note" field do; the
/// scope is explicit so a future UI can offer the user scope without a second
/// copy of the rule.
pub fn save_note(services: &Services, content: &str) -> String {
    if content.trim().is_empty() {
        return "参数错误：缺少 content".to_string();
    }
    crate::memory::save_note(&services.memory, MemoryScope::Project, content, &[])
}

/// Delete the note at the 1-based index `/memory` shows.
pub fn remove_note(services: &Services, index: u64) -> String {
    crate::memory::remove_note(&services.memory, index.saturating_sub(1) as usize)
}

/// Delete the note at a zero-based list index (the settings panel selection).
///
/// `remove_note` speaks the 1-based numbering the `/memory` list prints; the
/// panel already works with list positions, so it uses this entry instead of
/// touching the store directly.
pub fn remove_at(services: &Services, index: usize) -> Result<String, String> {
    services
        .memory
        .update(|store| store.remove(index))
        .map(|entry| entry.title)
        .map_err(|error| format!("删除记忆失败：{error}"))
}

/// Save the notes one automatic extraction reported.
///
/// A failed note does not block the others: whatever was stored is reported and
/// the caller keeps the scan cursor back so the next run retries the whole span
/// (exact duplicates are refreshed by [`crate::memory::MemoryStore::save`], so a
/// retry cannot double-store a note).
pub(crate) fn save_captured(
    services: &Services,
    notes: &[CapturedNote],
) -> (Vec<String>, Option<String>) {
    if notes.is_empty() {
        return (Vec::new(), None);
    }
    let tags = ["自动".to_string()];
    let mut saved = Vec::new();
    let mut error = None;
    for note in notes {
        match services
            .memory
            .update(|store| store.save(note.scope, &note.text, &tags))
        {
            Ok(entry) => saved.push(entry.title),
            Err(message) => {
                if error.is_none() {
                    error = Some(format!("保存自动记忆失败：{message}"));
                }
            }
        }
    }
    (saved, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    use crate::memory::MemoryStore;

    fn fixture(tag: &str) -> (PathBuf, Services) {
        let base =
            std::env::temp_dir().join(format!("duckweed-memory-use-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let workspace = base.join("workspace");
        let home = base.join("home");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        let mut services = Services::empty();
        services.memory = crate::app::services::Slot::new(MemoryStore::load(&workspace, &home));
        (workspace, services)
    }

    #[test]
    fn saves_a_project_note_and_removes_it_by_index() {
        let (workspace, services) = fixture("roundtrip");
        let saved = save_note(&services, "先读 README\n正文");
        assert!(saved.contains("已保存"), "{saved}");
        assert_eq!(services.memory.get().entries().len(), 1);

        let removed = remove_note(&services, 1);
        assert!(removed.contains("已删除"), "{removed}");
        assert_eq!(services.memory.get().entries().len(), 0);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn remove_at_speaks_zero_based_panel_indexes() {
        let (workspace, services) = fixture("remove-at");
        save_note(&services, "第一条");
        save_note(&services, "第二条");

        let title = remove_at(&services, 0).expect("remove first");
        assert!(title.contains("第一条"), "{title}");
        assert_eq!(services.memory.get().entries().len(), 1);
        let error = remove_at(&services, 5).expect_err("out of range");
        assert!(!error.is_empty());
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn an_empty_note_is_rejected() {
        let (workspace, services) = fixture("empty");
        let message = save_note(&services, "   ");
        assert!(message.contains("参数错误"), "{message}");
        assert_eq!(services.memory.get().entries().len(), 0);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn captured_notes_land_in_their_scope_and_report_titles() {
        let (workspace, services) = fixture("captured");
        let notes = vec![
            CapturedNote {
                scope: MemoryScope::User,
                text: "用户偏好：回复用中文".to_string(),
            },
            CapturedNote {
                scope: MemoryScope::Project,
                text: "构建检查：提交前跑四个检查".to_string(),
            },
        ];
        let (saved, error) = save_captured(&services, &notes);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            saved,
            vec!["用户偏好：回复用中文", "构建检查：提交前跑四个检查"]
        );

        let store = services.memory.get();
        assert_eq!(store.entries().len(), 2);
        assert_eq!(store.entries()[0].scope, MemoryScope::User);
        assert_eq!(store.entries()[1].scope, MemoryScope::Project);
        assert_eq!(store.entries()[0].tags, vec!["自动".to_string()]);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn a_repeated_capture_does_not_store_the_same_note_twice() {
        let (workspace, services) = fixture("dedupe");
        let notes = vec![CapturedNote {
            scope: MemoryScope::Project,
            text: "构建检查：提交前跑四个检查".to_string(),
        }];
        let _ = save_captured(&services, &notes);
        let _ = save_captured(&services, &notes);
        assert_eq!(services.memory.get().entries().len(), 1);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }

    #[test]
    fn no_notes_is_a_noop() {
        let (workspace, services) = fixture("noop");
        assert_eq!(save_captured(&services, &[]), (Vec::new(), None));
        assert_eq!(services.memory.get().entries().len(), 0);
        let _ = std::fs::remove_dir_all(workspace.parent().expect("base"));
    }
}
