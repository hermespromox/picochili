//! Tests for import-hermes: dry-run plan, conflicts, apply, inactive markers,
//! idempotence, unsupported reporting, secret exclusion and rollback.

use pico_store::{ImportKind, ImportPlan, StoreError, UnsupportedKind};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn write(base: &Path, rel: &str, content: &str) -> PathBuf {
    let p = base.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, content).unwrap();
    p
}

/// Build a Hermes-like home with approved files, secrets, plugins, symlinks,
/// executables and non-Markdown noise.
fn fixture() -> (TempDir, PathBuf, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("hermes-home");
    let dst = tmp.path().join("dest");
    fs::create_dir_all(&src).unwrap();
    write(&src, "MEMORY.md", "# Memory\nUser likes terse replies.\n");
    write(&src, "USER.md", "# User\nName: Ada\n");
    write(
        &src,
        "skills/ops/restart/SKILL.md",
        "---\nname: restart\ndescription: Restart a service\n---\n# Restart\nSteps.\n",
    );
    write(
        &src,
        "skills/ops/restart/reference.md",
        "Reference details.\n",
    );
    write(&src, "skills/ops/restart/run.py", "print('never run')\n");
    write(&src, ".env", "OPENAI_API_KEY=sk-fake-not-real\n");
    write(&src, "tokens.json", "{\"token\":\"fake-token-123\"}\n");
    write(&src, "plugins/demo/index.js", "module.exports = {};\n");
    write(&src, "plugins/demo/config.json", "{}\n");
    write(&src, "notes.md", "Unapproved root markdown.\n");
    write(&src, "image.png", "not really a png\n");
    let exe = write(&src, "bin/tool", "#!/bin/sh\necho hi\n");
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("MEMORY.md", src.join("link")).unwrap();
    (tmp, src, dst)
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, (String, u32)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, (String, u32)>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_path_buf();
            let md = fs::symlink_metadata(&p).unwrap();
            if md.file_type().is_symlink() {
                let t = fs::read_link(&p).unwrap().to_string_lossy().to_string();
                out.insert(rel, (format!("link:{t}"), 0));
            } else if md.is_dir() {
                walk(root, &p, out);
            } else {
                let content = fs::read(&p).unwrap();
                let text = String::from_utf8_lossy(&content).to_string();
                out.insert(rel, (text, md.permissions().mode() & 0o777));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn file_count(root: &Path) -> usize {
    fn walk(dir: &Path) -> usize {
        let mut n = 0;
        for e in fs::read_dir(dir).unwrap().flatten() {
            let md = fs::symlink_metadata(e.path()).unwrap();
            if md.is_dir() {
                n += walk(&e.path());
            } else {
                n += 1;
            }
        }
        n
    }
    if root.exists() {
        walk(root)
    } else {
        0
    }
}

#[test]
fn dry_run_plan_writes_nothing_and_lists_manifest_and_unsupported() {
    let (_tmp, src, dst) = fixture();
    let before = snapshot(&src);
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    assert!(!dst.exists(), "plan must be read-only");
    assert_eq!(snapshot(&src), before);
    assert!(plan.conflicts.is_empty());
    assert_eq!(plan.manifest.len(), 4);
    let rels: Vec<String> = plan
        .manifest
        .iter()
        .map(|m| m.relative.to_string_lossy().to_string())
        .collect();
    assert_eq!(
        rels,
        vec![
            "MEMORY.md",
            "USER.md",
            "skills/ops/restart/SKILL.md",
            "skills/ops/restart/reference.md"
        ]
    );
    assert_eq!(plan.manifest[0].kind, ImportKind::Memory);
    assert_eq!(plan.manifest[1].kind, ImportKind::User);
    assert_eq!(plan.manifest[2].kind, ImportKind::Skill);
    assert_eq!(plan.manifest[3].kind, ImportKind::SkillReference);
    assert_eq!(plan.manifest[0].sha256.len(), 64);
    assert_eq!(plan.manifest[0].size, 35);
    let kinds: Vec<UnsupportedKind> = plan.unsupported.iter().map(|u| u.kind).collect();
    for k in [
        UnsupportedKind::Credential,
        UnsupportedKind::PluginCode,
        UnsupportedKind::Symlink,
        UnsupportedKind::Executable,
        UnsupportedKind::NonMarkdown,
        UnsupportedKind::UnapprovedMarkdown,
    ] {
        assert!(
            kinds.contains(&k),
            "missing unsupported kind {k:?}: {kinds:?}"
        );
    }
    // Every source leaf is either in the manifest or reported as unsupported.
    let mut reported: Vec<String> = plan
        .manifest
        .iter()
        .map(|m| m.relative.to_string_lossy().to_string())
        .chain(
            plan.unsupported
                .iter()
                .map(|u| u.relative.to_string_lossy().to_string()),
        )
        .collect();
    reported.sort();
    let all: Vec<String> = snapshot(&src)
        .keys()
        .map(|p| p.to_string_lossy().to_string())
        .collect();
    assert_eq!(reported, all);
}

#[test]
fn fake_token_and_secrets_are_never_copied() {
    let (_tmp, src, dst) = fixture();
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    for secret in [".env", "tokens.json"] {
        let item = plan
            .unsupported
            .iter()
            .find(|u| u.relative == Path::new(secret))
            .expect("secret must be reported");
        assert_eq!(item.kind, UnsupportedKind::Credential);
        assert!(plan
            .manifest
            .iter()
            .all(|m| m.relative != Path::new(secret)));
    }
    plan.apply().unwrap();
    assert!(!dst.join(".env").exists());
    assert!(!dst.join("tokens.json").exists());
    let text = format!("{:?}", snapshot(&dst));
    assert!(!text.contains("sk-fake-not-real"));
    assert!(!text.contains("fake-token-123"));
}

#[test]
fn apply_copies_approved_markdown_and_marks_skills_inactive() {
    let (_tmp, src, dst) = fixture();
    let before = snapshot(&src);
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    let report = plan.apply().unwrap();
    assert_eq!(report.copied, 4);
    assert_eq!(report.unchanged, 0);
    assert_eq!(report.inactive_skills, vec!["restart".to_string()]);
    assert_eq!(report.manifest.len(), 4);
    for m in &plan.manifest {
        let dest = dst.join(&m.relative);
        assert_eq!(fs::read(&dest).unwrap(), fs::read(&m.source).unwrap());
        let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let marker = dst.join("skills/ops/restart/.inactive");
    assert!(marker.is_file());
    assert!(fs::read_to_string(&marker).unwrap().contains("inactive"));
    for ignored in [
        ".env",
        "tokens.json",
        "plugins/demo/index.js",
        "notes.md",
        "image.png",
        "bin/tool",
        "link",
    ] {
        assert!(!dst.join(ignored).exists(), "{ignored} must not be copied");
    }
    assert!(dst.join(".pico-import-manifest.json").is_file());
    assert_eq!(snapshot(&src), before, "source must never be touched");
}

#[test]
fn applying_same_home_twice_creates_no_duplicates() {
    let (_tmp, src, dst) = fixture();
    let p1 = ImportPlan::plan(&src, &dst).unwrap();
    let r1 = p1.apply().unwrap();
    assert_eq!(r1.copied, 4);
    let count_after_first = file_count(&dst);
    let p2 = ImportPlan::plan(&src, &dst).unwrap();
    assert!(p2.conflicts.is_empty());
    let r2 = p2.apply().unwrap();
    assert_eq!(r2.copied, 0);
    assert_eq!(r2.unchanged, 4);
    assert_eq!(r2.inactive_skills, vec!["restart".to_string()]);
    assert_eq!(file_count(&dst), count_after_first);
    assert_eq!(p2.manifest.len(), 4);
    // Snapshot lists each path once and rollback still removes the first copy.
    p2.rollback().unwrap();
    assert!(!dst.join("MEMORY.md").exists());
    assert!(!dst.join("skills").exists());
}

#[test]
fn rollback_removes_imported_files_markers_and_manifest() {
    let (_tmp, src, dst) = fixture();
    let before = snapshot(&src);
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    plan.apply().unwrap();
    assert!(dst.join("MEMORY.md").exists());
    plan.rollback().unwrap();
    assert!(!dst.join("MEMORY.md").exists());
    assert!(!dst.join("USER.md").exists());
    assert!(!dst.join("skills").exists());
    assert!(!dst.join(".pico-import-manifest.json").exists());
    assert_eq!(snapshot(&src), before);
    // Second rollback is a harmless no-op.
    plan.rollback().unwrap();
}

#[test]
fn rollback_preserves_preexisting_identical_files() {
    let (_tmp, src, dst) = fixture();
    fs::create_dir_all(&dst).unwrap();
    fs::write(
        dst.join("MEMORY.md"),
        fs::read(src.join("MEMORY.md")).unwrap(),
    )
    .unwrap();
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    assert!(plan.conflicts.is_empty());
    let report = plan.apply().unwrap();
    assert_eq!(report.copied, 3);
    assert_eq!(report.unchanged, 1);
    plan.rollback().unwrap();
    // Preexisting file survives; newly imported files are gone.
    assert!(dst.join("MEMORY.md").is_file());
    assert!(!dst.join("USER.md").exists());
    assert!(!dst.join("skills").exists());
}

#[test]
fn differing_destination_is_a_conflict_and_blocks_apply() {
    let (_tmp, src, dst) = fixture();
    fs::create_dir_all(&dst).unwrap();
    fs::write(dst.join("MEMORY.md"), "different local content\n").unwrap();
    let before = snapshot(&src);
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].relative, Path::new("MEMORY.md"));
    assert_eq!(plan.conflicts[0].dest, dst.join("MEMORY.md"));
    assert!(plan.conflicts[0].reason.contains("different content"));
    let err = plan.apply().unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));
    assert_eq!(
        fs::read_to_string(dst.join("MEMORY.md")).unwrap(),
        "different local content\n"
    );
    assert!(!dst.join("USER.md").exists());
    assert!(!dst.join(".pico-import-manifest.json").exists());
    assert_eq!(snapshot(&src), before);
}

#[test]
fn source_change_after_plan_is_detected_by_apply() {
    let (_tmp, src, dst) = fixture();
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    fs::write(src.join("USER.md"), "changed after plan\n").unwrap();
    let err = plan.apply().unwrap_err();
    assert!(err.to_string().contains("source changed"));
    assert!(!dst.join("MEMORY.md").exists());
}

#[test]
fn memories_directory_memory_files_and_root_skills_are_approved() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("home");
    let dst = tmp.path().join("out");
    write(&src, "memories/MEMORY.md", "memory in memories dir\n");
    write(&src, "memories/USER.md", "user in memories dir\n");
    write(
        &src,
        "skills/plain/SKILL.md",
        "---\nname: plain\ndescription: plain skill\n---\nbody\n",
    );
    write(&src, "other/README.md", "not approved\n");
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    let rels: Vec<String> = plan
        .manifest
        .iter()
        .map(|m| m.relative.to_string_lossy().to_string())
        .collect();
    assert_eq!(
        rels,
        vec![
            "memories/MEMORY.md",
            "memories/USER.md",
            "skills/plain/SKILL.md"
        ]
    );
    assert_eq!(plan.unsupported.len(), 1);
    assert_eq!(
        plan.unsupported[0].kind,
        UnsupportedKind::UnapprovedMarkdown
    );
    let report = plan.apply().unwrap();
    assert_eq!(report.copied, 3);
    assert!(dst.join("memories/MEMORY.md").is_file());
    assert!(dst.join("skills/plain/.inactive").is_file());
    assert!(!dst.join("other").exists());
}

#[test]
fn destination_inside_or_equal_to_source_is_rejected() {
    let (_tmp, src, _dst) = fixture();
    assert!(ImportPlan::plan(&src, &src).is_err());
    assert!(ImportPlan::plan(&src, &src.join("nested")).is_err());
    assert!(ImportPlan::plan(&src.join("missing"), Path::new("/tmp/out")).is_err());
}

#[test]
fn conflict_on_destination_directory_is_reported() {
    let (_tmp, src, dst) = fixture();
    fs::create_dir_all(dst.join("MEMORY.md")).unwrap();
    let plan = ImportPlan::plan(&src, &dst).unwrap();
    assert_eq!(plan.conflicts.len(), 1);
    assert!(plan.conflicts[0].reason.contains("not a regular file"));
    assert!(plan.apply().is_err());
}
