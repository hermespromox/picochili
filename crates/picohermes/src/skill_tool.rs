//! `SkillBackend` over `pico_store::SkillStore`: paged active catalog listing,
//! bounded active-skill body reads and pending proposals via
//! `SkillStore::propose` (never applied until `skills approve`).

use std::path::Path;
use std::sync::{Arc, Mutex};

use pico_store::SkillStore;
use pico_tools::skill::SkillBackend;

use crate::memory_tool::{truncate_notice, NOTICE_MAX_BYTES};
use crate::paths::RuntimePaths;

fn skill_is_inactive(path: &Path) -> bool {
    path.parent()
        .map(|parent| parent.join(".inactive").exists())
        .unwrap_or(false)
}

/// `pico_tools::SkillBackend` used by the model `skill` tool.
pub struct SkillToolBackend {
    paths: RuntimePaths,
    notices: Arc<Mutex<Vec<String>>>,
}

impl SkillToolBackend {
    pub fn new(paths: RuntimePaths, notices: Arc<Mutex<Vec<String>>>) -> Self {
        Self { paths, notices }
    }

    fn open(&self) -> Result<SkillStore, String> {
        SkillStore::open_with_state(&self.paths.skills_dir, &self.paths.skill_state_dir)
            .map_err(|e| e.to_string())
    }

    fn find_skill(&self, store: &SkillStore, name: &str) -> Result<Option<(bool, String)>, String> {
        // Scan the full catalog (bounded pages) to check active status and
        // produce the same metadata the model sees in `list`.
        for page in 0..100 {
            let items = store.catalog(page, 100);
            if items.is_empty() {
                break;
            }
            for item in items {
                if item.name == name {
                    return Ok(Some((!skill_is_inactive(&item.path), item.description)));
                }
            }
        }
        Ok(None)
    }
}

impl SkillBackend for SkillToolBackend {
    fn list(&mut self, page: usize, page_size: usize) -> Result<String, String> {
        let store = self.open()?;
        let mut lines = Vec::new();
        let mut scanned_pages = 0usize;
        // `SkillStore` pages include inactive skills, so gather until this page
        // yields active entries or the catalog is exhausted (bounded scan).
        let mut skip = page.saturating_mul(page_size);
        let mut out = Vec::new();
        for store_page in 0..100 {
            let items = store.catalog(store_page, 100);
            if items.is_empty() {
                break;
            }
            scanned_pages += 1;
            for item in items {
                if skill_is_inactive(&item.path) {
                    continue;
                }
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                if out.len() >= page_size {
                    break;
                }
                out.push(format!("{}: {}\n", item.name, item.description));
            }
            if out.len() >= page_size {
                break;
            }
        }
        let _ = scanned_pages;
        lines.extend(out);
        if lines.is_empty() {
            Ok("no skills".to_string())
        } else {
            Ok(lines.concat())
        }
    }

    fn read(&mut self, name: &str) -> Result<String, String> {
        let store = self.open()?;
        match self.find_skill(&store, name)? {
            None => return Err(format!("skill not found: {name}")),
            Some((false, _)) => return Err(format!("skill is inactive: {name}")),
            Some((true, _)) => {}
        }
        let body = store.load(name).map_err(|e| e.to_string())?;
        Ok(body.body)
    }

    fn propose(&mut self, name: &str, body: &str) -> Result<String, String> {
        let mut store = self.open()?;
        let pending = store.propose(name, body).map_err(|e| e.to_string())?;
        let notice = format!(
            "pending skill proposal {}: name={}; review with `picohermes skills diff {}` and confirm with `picohermes skills approve {}`",
            pending.id, pending.name, pending.id, pending.id
        );
        if let Ok(mut notices) = self.notices.lock() {
            notices.push(truncate_notice(&notice, NOTICE_MAX_BYTES));
        }
        Ok(pending.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn paths_for(root: &Path) -> RuntimePaths {
        let data = root.join("data");
        let work = root.join("work");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let key = root.join("key");
        let token = root.join("token");
        std::fs::write(&key, "k\n").unwrap();
        std::fs::write(&token, "t\n").unwrap();
        let text = format!(
            r#"schema_version = 1
data_dir = "{}"
workspace = "{}"

[provider]
kind = "openai-compatible"
base_url = "https://llm.internalhost.net/v1"
model = "test-model"
key_file = "{}"
context_tokens = 8192
reserve_output_tokens = 1024

[telegram]
token_file = "{}"
owner_id = 42
chat_id = 77

[limits]
active_turns = 1
queue_depth = 4
turn_timeout_secs = 15
max_calls = 4
storage_mib = 4
"#,
            data.display(),
            work.display(),
            key.display(),
            token.display()
        );
        let config = crate::config::Config::parse_str(&text).unwrap();
        RuntimePaths::from_config(&config)
    }

    fn write_skill(paths: &RuntimePaths, rel: &str, name: &str, description: &str, body: &str) {
        let path = paths.skills_dir.join(rel).join("SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
        )
        .unwrap();
    }

    #[test]
    fn list_read_and_propose_through_backend() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        write_skill(
            &paths,
            "ops/disk-check",
            "disk-check",
            "Check disk health safely",
            "# Disk check\nCheck free space first.",
        );
        write_skill(
            &paths,
            "ops/inactive-skill",
            "inactive-skill",
            "Hidden skill",
            "# Hidden",
        );
        std::fs::write(paths.skills_dir.join("ops/inactive-skill/.inactive"), "x").unwrap();
        let notices = Arc::new(Mutex::new(Vec::new()));
        let mut backend = SkillToolBackend::new(paths.clone(), notices.clone());

        let listed = backend.list(0, 10).unwrap();
        assert!(
            listed.contains("disk-check: Check disk health safely"),
            "{listed}"
        );
        assert!(!listed.contains("inactive-skill"), "{listed}");

        let body = backend.read("disk-check").unwrap();
        assert!(body.contains("Check free space first"), "{body}");
        assert!(backend.read("inactive-skill").is_err());
        assert!(backend.read("missing").is_err());

        let id = backend
            .propose("disk-check", "# Disk check\nCheck free space and SMART.")
            .unwrap();
        assert!(id.starts_with("p-"), "{id}");
        // Proposal is pending only: active skill body unchanged.
        assert!(backend
            .read("disk-check")
            .unwrap()
            .contains("Check free space first"));
        let pending = SkillStore::open_with_state(&paths.skills_dir, &paths.skill_state_dir)
            .unwrap()
            .list_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, id);
        let queued = notices.lock().unwrap().clone();
        assert_eq!(queued.len(), 1);
        assert!(queued[0].contains(&id));
        assert!(queued[0].contains("skills approve"));
    }

    #[test]
    fn list_pages_are_consistent() {
        let tmp = TempDir::new().unwrap();
        let paths = paths_for(tmp.path());
        write_skill(&paths, "a/alpha", "alpha", "First", "body");
        write_skill(&paths, "b/beta", "beta", "Second", "body");
        write_skill(&paths, "c/gamma", "gamma", "Third", "body");
        let notices = Arc::new(Mutex::new(Vec::new()));
        let mut backend = SkillToolBackend::new(paths, notices);
        let page0 = backend.list(0, 2).unwrap();
        let page1 = backend.list(1, 2).unwrap();
        assert!(page0.contains("alpha") && page0.contains("beta") && !page0.contains("gamma"));
        assert!(page1.contains("gamma") && !page1.contains("alpha"));
    }
}
