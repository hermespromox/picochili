//! Tests for MEMORY.md / USER.md handling.

use pico_store::{MemoryFile, StoreError, DEFAULT_MEMORY_MAX_BYTES};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

fn mem_path(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join("memory").join("MEMORY.md")
}

#[test]
fn open_creates_file_with_restrictive_permissions() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mf = MemoryFile::open(&path, 0).unwrap();
    assert_eq!(mf.content(), "");
    assert_eq!(mf.len(), 0);
    assert!(mf.is_empty());
    assert_eq!(mf.max_bytes(), DEFAULT_MEMORY_MAX_BYTES);
    assert!(path.exists());
    let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);
    let dir_mode = fs::metadata(path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);
}

#[test]
fn add_appends_lines_and_persists_across_reopen() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut mf = MemoryFile::open(&path, 1024).unwrap();
    let r0 = mf.revision();
    let r1 = mf.add("first decision", r0).unwrap();
    assert_ne!(r0, r1);
    assert_eq!(r1, mf.revision());
    assert_eq!(mf.content(), "first decision\n");
    let r2 = mf.add("second decision", r1).unwrap();
    assert_eq!(mf.content(), "first decision\nsecond decision\n");
    assert_ne!(r1, r2);
    drop(mf);
    let reopened = MemoryFile::open(&path, 1024).unwrap();
    assert_eq!(reopened.content(), "first decision\nsecond decision\n");
    assert_eq!(reopened.revision(), r2);
}

#[test]
fn replace_and_remove_update_content_and_revision() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut mf = MemoryFile::open_default(&path).unwrap();
    let r1 = mf
        .add("owner prefers concise replies", mf.revision())
        .unwrap();
    let r2 = mf.replace("concise", "detailed", r1).unwrap();
    assert_eq!(mf.content(), "owner prefers detailed replies\n");
    assert_ne!(r2, r1);
    let r3 = mf.remove("detailed ", r2).unwrap();
    assert_eq!(mf.content(), "owner prefers replies\n");
    assert_ne!(r3, r2);
    let on_disk = fs::read_to_string(&path).unwrap();
    assert_eq!(on_disk, mf.content());
    assert_eq!(MemoryFile::open_default(&path).unwrap().revision(), r3);
}

#[test]
fn revision_conflicts_are_rejected_without_changes() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut mf = MemoryFile::open_default(&path).unwrap();
    let r1 = mf.add("keep me", mf.revision()).unwrap();
    let before_disk = fs::read_to_string(&path).unwrap();
    assert!(mf.add("nope", r1.wrapping_add(1)).is_err());
    assert!(mf.replace("keep", "drop", r1 ^ 1).is_err());
    assert!(mf.remove("keep", 0).is_err());
    assert_eq!(mf.content(), "keep me\n");
    assert_eq!(mf.revision(), r1);
    assert_eq!(fs::read_to_string(&path).unwrap(), before_disk);
}

#[test]
fn stale_second_handle_conflict_is_rejected() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut a = MemoryFile::open_default(&path).unwrap();
    let mut b = MemoryFile::open_default(&path).unwrap();
    let r0 = b.revision();
    let r1 = a.add("from a", a.revision()).unwrap();
    assert!(matches!(
        b.add("from b", r1),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "from a\n");
    assert_eq!(a.revision(), r1);
    // Re-opening observes the new revision; a stale expected revision still fails.
    let mut b2 = MemoryFile::open_default(&path).unwrap();
    assert_eq!(b2.revision(), r1);
    assert!(b2.add("from b", r0).is_err());
    b2.add("from b", r1).unwrap();
    assert_eq!(b2.content(), "from a\nfrom b\n");
}

#[test]
fn oversize_add_is_rejected_not_truncated() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut mf = MemoryFile::open(&path, 24).unwrap();
    let r1 = mf.add("short", mf.revision()).unwrap();
    let before = mf.content().to_string();
    let err = mf.add("012345678901234567890", r1).unwrap_err();
    assert!(matches!(err, StoreError::InvalidInput(_)));
    assert_eq!(mf.content(), before);
    assert_eq!(mf.revision(), r1);
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
    assert!(mf.len() <= 24);
}

#[test]
fn oversize_correction_is_rejected_and_original_preserved() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut mf = MemoryFile::open(&path, 32).unwrap();
    let r1 = mf.add("the model is gpt-4", mf.revision()).unwrap();
    let long_new = "x".repeat(64);
    assert!(mf.replace("gpt-4", &long_new, r1).is_err());
    assert!(mf.content().contains("gpt-4"));
    assert_eq!(mf.revision(), r1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "the model is gpt-4\n");
    // Exact boundary is accepted.
    let rest = "the model is gpt-4\n".len() - "gpt-4".len();
    let exact = "y".repeat(32 - rest);
    let r2 = mf.replace("gpt-4", &exact, r1).unwrap();
    assert_eq!(mf.len(), 32);
    assert_ne!(r2, r1);
}

#[test]
fn existing_oversized_file_is_rejected_on_open() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "z".repeat(100)).unwrap();
    assert!(MemoryFile::open(&path, 16).is_err());
}

#[test]
fn empty_and_missing_operations_return_errors() {
    let dir = TempDir::new().unwrap();
    let path = mem_path(&dir);
    let mut mf = MemoryFile::open_default(&path).unwrap();
    let r = mf.revision();
    assert!(mf.add("", r).is_err());
    assert!(mf.replace("", "x", r).is_err());
    assert!(mf.remove("", r).is_err());
    assert!(mf.replace("absent", "x", r).is_err());
    assert!(mf.remove("absent", r).is_err());
    assert_eq!(mf.revision(), r);
    assert_eq!(mf.content(), "");
}

#[test]
fn revision_is_deterministic_for_same_content() {
    let dir = TempDir::new().unwrap();
    let p1 = dir.path().join("a.md");
    let p2 = dir.path().join("b.md");
    let mut a = MemoryFile::open_default(&p1).unwrap();
    let mut b = MemoryFile::open_default(&p2).unwrap();
    a.add("same", a.revision()).unwrap();
    b.add("same", b.revision()).unwrap();
    assert_eq!(a.revision(), b.revision());
    assert_ne!(
        a.revision(),
        MemoryFile::open_default(&dir.path().join("c.md"))
            .unwrap()
            .revision()
    );
}
