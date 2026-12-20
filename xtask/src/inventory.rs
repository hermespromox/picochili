//! Per-target dependency and linked/native inventory (host-only).
//!
//! Reports what can actually be observed on this machine:
//! * workspace direct dependencies from `cargo metadata` (offline, locked);
//! * built `picohermes` and `xtask` binaries found in the target directory;
//! * ELF architecture parsed from the binary header (not assumed from host);
//! * dynamic libraries from `ldd` and dynamic symbols from `nm`.
//!
//! It is explicit about host vs target: inspecting a host-built binary does
//! not prove behavior on the 95 MiB reference VM or the physical board.

use crate::cgroup::host_info;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn elf_info(path: &Path) -> Result<Value, String> {
    let data = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if data.len() < 64 || &data[0..4] != b"\x7fELF" {
        return Err("not an ELF file".to_string());
    }
    let class = data[4];
    let endian = data[5];
    let machine = if endian == 1 {
        u16::from_le_bytes([data[18], data[19]])
    } else {
        u16::from_be_bytes([data[18], data[19]])
    };
    let arch = match machine {
        62 => "x86_64",
        183 => "aarch64",
        40 => "arm",
        3 => "x86",
        243 => "riscv",
        _ => "unknown",
    };
    Ok(json!({
        "class": match class { 1 => "ELF32", 2 => "ELF64", _ => "unknown" },
        "endian": match endian { 1 => "little", 2 => "big", _ => "unknown" },
        "e_machine": machine,
        "arch": arch
    }))
}

fn ldd_inventory(path: &Path) -> Value {
    match Command::new("ldd").arg(path).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<Value> = stdout
                .lines()
                .chain(stderr.lines())
                .map(|l| Value::String(l.trim().to_string()))
                .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
                .collect();
            json!({
                "tool": "ldd",
                "exit_code": out.status.code(),
                "lines": lines,
                "note": if lines.is_empty() { "ldd produced no output (static binary or ldd unavailable)" } else { "raw ldd output; system runtime libraries are outside the Rust-only application boundary" }
            })
        }
        Err(e) => json!({"tool": "ldd", "error": format!("run ldd: {e}")}),
    }
}

fn nm_summary(path: &Path, mode_args: &[&str]) -> Value {
    let mut cmd = Command::new("nm");
    cmd.args(mode_args).arg(path);
    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let symbols: Vec<&str> = stdout
                .lines()
                .filter_map(|l| l.split_whitespace().last())
                .collect();
            let mut sorted: Vec<String> = symbols.iter().map(|s| (*s).to_string()).collect();
            sorted.sort();
            sorted.dedup();
            let sample: Vec<Value> = sorted
                .iter()
                .take(20)
                .map(|s| Value::String(s.clone()))
                .collect();
            json!({
                "exit_code": out.status.code(),
                "symbol_count": symbols.len(),
                "unique_symbol_count": sorted.len(),
                "symbol_sample": sample,
                "stderr": String::from_utf8_lossy(&out.stderr).trim()
            })
        }
        Err(e) => json!({"error": format!("run nm: {e}")}),
    }
}

fn inspect_binary(path: &Path, role: &str, host_machine: &str) -> Value {
    let size_bytes = fs::metadata(path).map(|m| m.len()).ok();
    let elf = match elf_info(path) {
        Ok(v) => v,
        Err(e) => json!({"error": e}),
    };
    let binary_arch = elf.get("arch").and_then(Value::as_str).unwrap_or("unknown");
    json!({
        "path": path.display().to_string(),
        "role": role,
        "size_bytes": size_bytes,
        "elf": elf,
        "target_assessment": {
            "host_machine": host_machine,
            "binary_arch": binary_arch,
            "same_arch_as_host": binary_arch == host_machine,
            "note": "binary was found on this host build; inspect the target triple in Cargo/build logs before claiming cross-target results"
        },
        "ldd": ldd_inventory(path),
        "nm_dynamic_defined": nm_summary(path, &["-D", "--defined-only"]),
        "nm_dynamic_undefined": nm_summary(path, &["-D", "--undefined-only"])
    })
}

fn metadata_inventory(root: &Path) -> Result<Value, String> {
    let manifest = root.join("Cargo.toml");
    let output = Command::new("cargo")
        .arg("metadata")
        .arg("--format-version")
        .arg("1")
        .arg("--locked")
        .arg("--offline")
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
        .map_err(|e| format!("run cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed (status {:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let meta: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("parse cargo metadata JSON: {e}"))?;
    let members: BTreeSet<String> = meta
        .get("workspace_members")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let packages = meta
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| "cargo metadata missing packages".to_string())?;

    let mut crates: Vec<Value> = Vec::new();
    for pkg in packages {
        let id = pkg.get("id").and_then(Value::as_str).unwrap_or("");
        if !members.contains(id) {
            continue;
        }
        let name = pkg.get("name").and_then(Value::as_str).unwrap_or("unknown");
        let manifest_path = pkg
            .get("manifest_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let rel = Path::new(manifest_path)
            .strip_prefix(root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| manifest_path.to_string());
        let deps: Vec<Value> = pkg
            .get("dependencies")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|d| {
                        json!({
                            "name": d.get("name").cloned().unwrap_or(Value::Null),
                            "kind": d.get("kind").cloned().unwrap_or(Value::String("normal".into())),
                            "req": d.get("req").cloned().unwrap_or(Value::Null),
                            "optional": d.get("optional").cloned().unwrap_or(Value::Bool(false)),
                            "path": d.get("path").cloned().unwrap_or(Value::Null)
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let targets: Vec<Value> = pkg
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|t| {
                        json!({
                            "name": t.get("name").cloned().unwrap_or(Value::Null),
                            "kind": t.get("kind").cloned().unwrap_or(Value::Null)
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let role = if name == "xtask" {
            "host-only-tool"
        } else {
            "device-candidate"
        };
        crates.push(json!({
            "crate": name,
            "manifest": rel,
            "role": role,
            "targets": targets,
            "direct_dependencies": deps
        }));
    }
    crates.sort_by(|a, b| {
        a.get("crate")
            .and_then(Value::as_str)
            .cmp(&b.get("crate").and_then(Value::as_str))
    });

    Ok(json!({
        "source": "cargo metadata --format-version 1 --locked --offline",
        "workspace_root": root.display().to_string(),
        "members": crates
    }))
}

pub fn run_inventory(target_dir_arg: Option<PathBuf>) -> (i32, Value) {
    let root = workspace_root();
    let host = host_info();
    let host_machine = host
        .get("machine")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    let metadata = match metadata_inventory(&root) {
        Ok(v) => v,
        Err(e) => {
            return (
                1,
                json!({
                    "tool": "xtask-inventory",
                    "schema_version": 1,
                    "host": host,
                    "error": e,
                    "verdict": {"ok": false, "reason": "cargo metadata failed; direct dependency list unavailable"}
                }),
            );
        }
    };

    let target_dir = target_dir_arg
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| root.join("target"));

    let profiles = ["debug", "release", "release-fast"];
    let binaries_spec = [("picohermes", "device-binary"), ("xtask", "host-tool")];
    let mut candidates: Vec<Value> = Vec::new();
    let mut found: Vec<Value> = Vec::new();
    for profile in profiles {
        for (bin, role) in binaries_spec {
            let path = target_dir.join(profile).join(bin);
            let exists = path.is_file();
            candidates.push(json!({
                "path": path.display().to_string(),
                "role": role,
                "exists": exists
            }));
            if exists {
                found.push(inspect_binary(&path, role, &host_machine));
            }
        }
    }

    let note = if found.is_empty() {
        format!(
            "no built picohermes/xtask binaries found under {}; build with `cargo build --locked -p picohermes -p xtask` and rerun inventory",
            target_dir.display()
        )
    } else {
        "inventory inspects host-built binaries; it does not prove behavior on the 95 MiB reference VM or physical target".to_string()
    };

    let report = json!({
        "tool": "xtask-inventory",
        "schema_version": 1,
        "host": host,
        "target_assessment": {
            "host_machine": host_machine,
            "target_dir": target_dir.display().to_string(),
            "note": note
        },
        "dependency_inventory": metadata,
        "binary_candidates": candidates,
        "binaries": found,
        "strict_rust_notes": [
            "Direct dependency graph is Rust crates from Cargo.lock; cargo metadata lists no non-Rust build packages.",
            "Dynamic libraries reported by ldd are platform runtime (libc, loader, vdso) and outside the Rust-only application boundary.",
            "nm reports dynamic symbols only; this inventory is evidence, not a proof of absence of native/assembly code in static sections. Conduct the strict-build review with unstripped artifacts in Phase 1."
        ]
    });

    (
        0,
        json!({
            "tool": report.get("tool").cloned().unwrap_or(Value::Null),
            "schema_version": 1,
            "host": report.get("host").cloned().unwrap_or(Value::Null),
            "target_assessment": report.get("target_assessment").cloned().unwrap_or(Value::Null),
            "dependency_inventory": report.get("dependency_inventory").cloned().unwrap_or(Value::Null),
            "binary_candidates": report.get("binary_candidates").cloned().unwrap_or(Value::Null),
            "binaries": report.get("binaries").cloned().unwrap_or(Value::Null),
            "strict_rust_notes": report.get("strict_rust_notes").cloned().unwrap_or(Value::Null),
            "verdict": {
                "ok": true,
                "built_binaries_found": report["binaries"].as_array().map(Vec::len).unwrap_or(0),
                "reason": "dependency inventory collected; binary linkage reported for binaries actually present"
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_elf() {
        let path = std::env::temp_dir().join(format!("xtask-elf-test-{}.txt", std::process::id()));
        fs::write(&path, b"not an elf").expect("write temp");
        let err = elf_info(&path).expect_err("must reject");
        assert!(err.contains("not an ELF"));
        let _ = fs::remove_file(&path);
    }
}
