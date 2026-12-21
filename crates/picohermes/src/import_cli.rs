//! `import-hermes`: dry-run by default, explicit apply, rollback.

use std::path::Path;

use pico_store::{ImportPlan, StoreError};

use crate::paths::RuntimePaths;

pub fn run(
    paths: &RuntimePaths,
    from: &Path,
    apply: bool,
    rollback: bool,
) -> Result<Vec<String>, StoreError> {
    let plan = ImportPlan::plan(from, &paths.imported_dir)?;
    if rollback {
        plan.rollback()?;
        return Ok(vec![format!(
            "rolled back imported files from {}",
            paths.imported_dir.display()
        )]);
    }
    let mut lines = Vec::new();
    if apply {
        let report = plan.apply()?;
        lines.push(format!(
            "applied: copied={} unchanged={} inactive_skills={}",
            report.copied,
            report.unchanged,
            report.inactive_skills.join(",")
        ));
    } else {
        lines.push("dry-run: no changes made".to_string());
    }
    lines.push(format!(
        "destination: {} manifest={} conflicts={} unsupported={}",
        plan.dest.display(),
        plan.manifest.len(),
        plan.conflicts.len(),
        plan.unsupported.len()
    ));
    for entry in &plan.manifest {
        lines.push(format!(
            "{}:{} {} bytes {}",
            match entry.kind {
                pico_store::ImportKind::Memory => "memory",
                pico_store::ImportKind::User => "user",
                pico_store::ImportKind::Skill => "skill",
                pico_store::ImportKind::SkillReference => "reference",
            },
            entry.relative.display(),
            entry.size,
            entry.sha256
        ));
    }
    for conflict in &plan.conflicts {
        lines.push(format!(
            "conflict: {} ({})",
            conflict.relative.display(),
            conflict.reason
        ));
    }
    for item in &plan.unsupported {
        lines.push(format!(
            "unsupported: {} {:?} ({})",
            item.relative.display(),
            item.kind,
            item.reason
        ));
    }
    Ok(lines)
}
