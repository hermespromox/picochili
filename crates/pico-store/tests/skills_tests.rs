//! Tests for SkillStore: catalog paging, loading, metadata validation,
//! pending proposals, approval versions and rollback.

use pico_store::{SkillStore, StoreError, DEFAULT_SKILL_BODY_MAX_BYTES};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn write_skill(
    root: &Path,
    category: Option<&str>,
    dir_name: &str,
    name: &str,
    desc: &str,
    body: &str,
) -> PathBuf {
    let base = match category {
        Some(c) => root.join(c).join(dir_name),
        None => root.join(dir_name),
    };
    fs::create_dir_all(&base).unwrap();
    let path = base.join("SKILL.md");
    fs::write(
        &path,
        format!("---\nname: {name}\ndescription: {desc}\n---\n{body}"),
    )
    .unwrap();
    path
}

fn store(dir: &TempDir) -> SkillStore {
    SkillStore::open(dir.path()).unwrap()
}

#[test]
fn catalog_pages_one_thousand_skills() {
    let dir = TempDir::new().unwrap();
    for i in 0..1000 {
        let cat = format!("cat-{:02}", i % 10);
        let name = format!("skill-{i:04}");
        write_skill(dir.path(), Some(&cat), &name, &name, "desc", "body\n");
    }
    let s = store(&dir);
    let mut seen = Vec::new();
    let page_size = 50;
    for page in 0..20 {
        let p = s.catalog(page, page_size);
        assert_eq!(p.len(), page_size, "page {page}");
        for item in p {
            assert_eq!(item.version, 1);
            assert!(item.path.is_file());
            seen.push(item.name);
        }
    }
    assert_eq!(seen.len(), 1000);
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 1000);
    assert_eq!(seen, sorted);
    assert!(s.catalog(20, page_size).is_empty());
    assert!(s.catalog(0, 0).is_empty());
    let first = s.catalog(0, 1);
    assert_eq!(first[0].name, "skill-0000");
    assert_eq!(first[0].description, "desc");
}

#[test]
fn load_reads_category_skill_and_body() {
    let dir = TempDir::new().unwrap();
    let path = write_skill(
        dir.path(),
        Some("ops"),
        "restart",
        "restart",
        "Restart a service",
        "line one\nline two\n",
    );
    let s = store(&dir);
    let body = s.load("restart").unwrap();
    assert_eq!(body.name, "restart");
    assert_eq!(body.description, "Restart a service");
    assert_eq!(body.body, "line one\nline two\n");
    assert_eq!(body.path, path);
    assert!(matches!(
        s.load("missing"),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn oversized_body_is_rejected_but_exact_limit_loads() {
    let dir = TempDir::new().unwrap();
    let exact = "a".repeat(DEFAULT_SKILL_BODY_MAX_BYTES);
    write_skill(dir.path(), None, "exact", "exact", "ok", &exact);
    let over = "b".repeat(DEFAULT_SKILL_BODY_MAX_BYTES + 1);
    write_skill(dir.path(), None, "over", "over", "too big", &over);
    let s = store(&dir);
    let ok = s.load("exact").unwrap();
    assert_eq!(ok.body.len(), DEFAULT_SKILL_BODY_MAX_BYTES);
    let err = s.load("over").unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));
    assert!(err.to_string().contains("exceeds maximum"));
}

#[test]
fn malformed_metadata_is_rejected_with_explicit_errors() {
    let dir = TempDir::new().unwrap();
    let cases: [(&str, &str); 4] = [
        ("nofront", "just a body\n"),
        ("missingdesc", "---\nname: missingdesc\n---\nbody\n"),
        ("unclosed", "---\nname: unclosed\ndescription: x\nbody\n"),
        ("badline", "---\nname: badline\ndescription x\n---\nbody\n"),
    ];
    for (name, content) in cases {
        let p = dir.path().join(name).join("SKILL.md");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
    }
    let s = store(&dir);
    for (name, _) in cases {
        let err = s.load(name).unwrap_err();
        assert!(
            matches!(err, StoreError::Corruption(_)),
            "{name}: unexpected {err:?}"
        );
    }
    assert!(s.catalog(0, 100).is_empty());
}

#[test]
fn conflicting_names_are_reported_and_ambiguous_load_errors() {
    let dir = TempDir::new().unwrap();
    let p1 = write_skill(dir.path(), Some("a"), "dup", "dup", "one", "body one\n");
    let p2 = write_skill(dir.path(), Some("b"), "dup", "dup", "two", "body two\n");
    let s = store(&dir);
    let conflicts = s.conflicts();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].name, "dup");
    assert_eq!(conflicts[0].paths, vec![p1, p2]);
    assert!(s.load("dup").is_err());
    let cat = s.catalog(0, 10);
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].name, "dup");
}

#[test]
fn propose_stores_pending_diff_and_lists_it() {
    let dir = TempDir::new().unwrap();
    write_skill(
        dir.path(),
        None,
        "existing",
        "existing",
        "Old desc",
        "line one\nkeep me\n",
    );
    let mut s = store(&dir);
    let pending = s
        .propose("existing", "line one\nreplace me\nadded line\n")
        .unwrap();
    assert_eq!(pending.name, "existing");
    assert!(pending.id.starts_with("p-"));
    assert!(pending.diff.contains("--- a/existing"));
    assert!(pending.diff.contains("+++ b/existing"));
    assert!(pending.diff.contains("-keep me"));
    assert!(pending.diff.contains("+replace me"));
    assert!(pending.diff.contains("+added line"));
    let list = s.list_pending();
    assert_eq!(list, vec![pending.clone()]);
    // Proposing the same content again is idempotent.
    let again = s
        .propose("existing", "line one\nreplace me\nadded line\n")
        .unwrap();
    assert_eq!(again.id, pending.id);
    assert_eq!(s.list_pending().len(), 1);
    // Still not applied to disk.
    assert_eq!(s.load("existing").unwrap().body, "line one\nkeep me\n");
}

#[test]
fn approve_new_skill_creates_version_one() {
    let dir = TempDir::new().unwrap();
    let mut s = store(&dir);
    let p = s.propose("fresh", "# Fresh\nDo the thing\n").unwrap();
    let v = s.approve(&p.id).unwrap();
    assert_eq!(v, 1);
    let body = s.load("fresh").unwrap();
    assert_eq!(body.name, "fresh");
    assert!(body.body.contains("Do the thing"));
    assert_eq!(body.description, "Fresh");
    assert!(s.list_pending().is_empty());
    assert!(s.approve(&p.id).is_err());
    let cat = s.catalog(0, 10);
    assert_eq!(cat.len(), 1);
    assert_eq!(cat[0].version, 1);
}

#[test]
fn approve_existing_creates_v2_and_rollback_restores_v1_across_reopen() {
    let dir = TempDir::new().unwrap();
    write_skill(
        dir.path(),
        None,
        "existing",
        "existing",
        "Old desc",
        "old line\nkeep\n",
    );
    let mut s = store(&dir);
    let p = s.propose("existing", "new line\nkeep\n").unwrap();
    let v2 = s.approve(&p.id).unwrap();
    assert_eq!(v2, 2);
    assert_eq!(s.load("existing").unwrap().body, "new line\nkeep\n");
    assert_eq!(s.load("existing").unwrap().description, "Old desc");
    assert_eq!(s.catalog(0, 10)[0].version, 2);

    let mut reopened = store(&dir);
    assert_eq!(reopened.catalog(0, 10)[0].version, 2);
    let restored = reopened.rollback("existing").unwrap();
    assert_eq!(restored, 1);
    let body = reopened.load("existing").unwrap();
    assert_eq!(body.body, "old line\nkeep\n");
    assert_eq!(body.description, "Old desc");
    assert_eq!(reopened.catalog(0, 10)[0].version, 1);
    // No older version remains.
    assert!(reopened.rollback("existing").is_err());
    // A later approval creates version 3, preserving history.
    let p3 = reopened.propose("existing", "third line\nkeep\n").unwrap();
    assert_eq!(reopened.approve(&p3.id).unwrap(), 3);
    assert_eq!(reopened.rollback("existing").unwrap(), 1);
    assert_eq!(reopened.load("existing").unwrap().body, "old line\nkeep\n");
}

#[test]
fn pending_and_history_persist_across_reopen() {
    let dir = TempDir::new().unwrap();
    write_skill(dir.path(), None, "persist", "persist", "desc", "base\n");
    let pending = {
        let mut s = store(&dir);
        let p = s.propose("persist", "changed\n").unwrap();
        assert_eq!(s.list_pending().len(), 1);
        p
    };
    let mut s2 = store(&dir);
    assert_eq!(s2.list_pending(), vec![pending.clone()]);
    assert_eq!(s2.approve(&pending.id).unwrap(), 2);
    drop(s2);
    let mut s3 = store(&dir);
    assert_eq!(s3.catalog(0, 10)[0].version, 2);
    assert_eq!(s3.rollback("persist").unwrap(), 1);
    assert_eq!(s3.load("persist").unwrap().body, "base\n");
    // Explicit state directory works too.
    let state = TempDir::new().unwrap();
    let mut explicit = SkillStore::open_with_state(dir.path(), state.path()).unwrap();
    let p = explicit.propose("persist", "other\n").unwrap();
    assert_eq!(explicit.approve(&p.id).unwrap(), 2);
    assert!(state.path().join("history").join("persist.json").exists());
}

#[test]
fn oversized_proposal_is_rejected_at_limit() {
    let dir = TempDir::new().unwrap();
    let mut s = store(&dir);
    let over = "x".repeat(DEFAULT_SKILL_BODY_MAX_BYTES + 1);
    assert!(s.propose("big", &over).is_err());
    assert!(s.list_pending().is_empty());
    let exact = "y".repeat(DEFAULT_SKILL_BODY_MAX_BYTES);
    let p = s.propose("exact", &exact).unwrap();
    assert_eq!(s.approve(&p.id).unwrap(), 1);
    assert_eq!(
        s.load("exact").unwrap().body.len(),
        DEFAULT_SKILL_BODY_MAX_BYTES
    );
    assert!(s.propose("blank", "").is_err());
}

#[test]
fn unsafe_names_and_pending_ids_are_rejected() {
    let dir = TempDir::new().unwrap();
    let mut s = store(&dir);
    for bad in ["../evil", "a/b", ".hidden", "..", "", "with space"] {
        assert!(s.propose(bad, "body").is_err(), "name {bad:?}");
    }
    assert!(s.approve("../history").is_err());
    assert!(s.approve("p-doesnotexist").is_err());
    assert!(s.rollback("missing").is_err());
}

#[test]
fn unsupported_dependencies_are_reported() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("py").join("SKILL.md");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(
        &p,
        "---\nname: py\ndescription: uses python\nrequires: python3, http\n---\nbody\n",
    )
    .unwrap();
    write_skill(dir.path(), None, "plain", "plain", "plain", "body\n");
    let s = store(&dir);
    let deps = s.unsupported_dependencies();
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0].skill, "py");
    assert_eq!(deps[0].requires, "python3");
    assert!(s.load("py").is_ok());
}
