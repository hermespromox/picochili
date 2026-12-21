//! Host-only task runner: cgroup measurement harness, negative control,
//! fixture replay and dependency inventory.
//!
//! This crate is a host build/test tool, not shipped device logic. It still
//! uses only safe Rust (`#![forbid(unsafe_code)]`). The cgroup child is placed
//! in its group before exec with a small self-exec shim that waits for the
//! parent's handshake over a Unix socket, then calls `CommandExt::exec` (safe).
#![forbid(unsafe_code)]

mod cgroup;
mod inventory;
mod mem;
mod mock;
mod replay;

use std::path::PathBuf;

fn usage() -> ! {
    eprintln!(
        "usage:\n  xtask inventory [--target-dir DIR]\n  xtask cgroup [--max-bytes N] [--swap-max N] [--interval-ms N] [--base-dir DIR] -- <command...>\n  xtask negative-control [--max-bytes N] [--swap-max N] [--alloc-mib N] [--hold-ms N] [--interval-ms N] [--base-dir DIR]\n  xtask mem [--json]\n  xtask replay <fixture.json>"
    );
    std::process::exit(2);
}

fn print_json(value: &serde_json::Value) {
    match serde_json::to_string_pretty(value) {
        Ok(s) => println!("{s}"),
        Err(e) => {
            eprintln!("xtask: failed to serialize report: {e}");
            std::process::exit(1);
        }
    }
}

fn take_value(args: &[String], i: &mut usize, flag: &str) -> String {
    if *i + 1 >= args.len() {
        eprintln!("xtask: {flag} requires a value");
        std::process::exit(2);
    }
    *i += 1;
    args[*i].clone()
}

fn parse_u64(raw: &str, flag: &str) -> u64 {
    match raw.parse::<u64>() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("xtask: invalid {flag} value {raw:?}: {e}");
            std::process::exit(2);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
    };

    let rest = &args[1..];

    match cmd {
        "__shim" => {
            // Internal: connect back to parent, wait for "go", then exec.
            let target: &[String] = if rest.first().map(String::as_str) == Some("--") {
                &rest[1..]
            } else {
                rest
            };
            std::process::exit(cgroup::cmd_shim(target));
        }
        "__workload" => {
            // Internal: allocate/touch memory and hold, used by cgroup and
            // negative-control runs. Silent on stdout so reports stay clean.
            std::process::exit(cgroup::cmd_workload(rest));
        }
        "inventory" => {
            let mut target_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--target-dir" => {
                        target_dir = Some(PathBuf::from(take_value(rest, &mut i, "--target-dir")));
                    }
                    other => {
                        eprintln!("xtask inventory: unknown argument {other}");
                        usage();
                    }
                }
                i += 1;
            }
            let (code, report) = inventory::run_inventory(target_dir);
            print_json(&report);
            std::process::exit(code);
        }
        "cgroup" => {
            let mut max_bytes = 33_554_432u64;
            let mut swap_max = 0u64;
            let mut interval_ms = 1000u64;
            let mut base_dir: Option<PathBuf> = None;
            let mut command: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--max-bytes" => {
                        let raw = take_value(rest, &mut i, "--max-bytes");
                        max_bytes = parse_u64(&raw, "--max-bytes");
                    }
                    "--swap-max" => {
                        let raw = take_value(rest, &mut i, "--swap-max");
                        swap_max = parse_u64(&raw, "--swap-max");
                    }
                    "--interval-ms" => {
                        let raw = take_value(rest, &mut i, "--interval-ms");
                        interval_ms = parse_u64(&raw, "--interval-ms");
                    }
                    "--base-dir" => {
                        base_dir = Some(PathBuf::from(take_value(rest, &mut i, "--base-dir")));
                    }
                    "--" => {
                        command = rest[i + 1..].to_vec();
                        break;
                    }
                    other => {
                        eprintln!("xtask cgroup: unknown argument {other} (use -- before command)");
                        usage();
                    }
                }
                i += 1;
            }
            if command.is_empty() {
                eprintln!("xtask cgroup: missing workload command after --");
                usage();
            }
            let (code, report) =
                cgroup::run_cgroup_command(base_dir, command, max_bytes, swap_max, interval_ms);
            print_json(&report);
            std::process::exit(code);
        }
        "negative-control" => {
            let mut max_bytes = 33_554_432u64;
            let mut swap_max = 0u64;
            let mut alloc_mib = 64u64;
            let mut hold_ms = 5000u64;
            let mut interval_ms = 1000u64;
            let mut base_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--max-bytes" => {
                        let raw = take_value(rest, &mut i, "--max-bytes");
                        max_bytes = parse_u64(&raw, "--max-bytes");
                    }
                    "--swap-max" => {
                        let raw = take_value(rest, &mut i, "--swap-max");
                        swap_max = parse_u64(&raw, "--swap-max");
                    }
                    "--alloc-mib" => {
                        let raw = take_value(rest, &mut i, "--alloc-mib");
                        alloc_mib = parse_u64(&raw, "--alloc-mib");
                    }
                    "--hold-ms" => {
                        let raw = take_value(rest, &mut i, "--hold-ms");
                        hold_ms = parse_u64(&raw, "--hold-ms");
                    }
                    "--interval-ms" => {
                        let raw = take_value(rest, &mut i, "--interval-ms");
                        interval_ms = parse_u64(&raw, "--interval-ms");
                    }
                    "--base-dir" => {
                        base_dir = Some(PathBuf::from(take_value(rest, &mut i, "--base-dir")));
                    }
                    other => {
                        eprintln!("xtask negative-control: unknown argument {other}");
                        usage();
                    }
                }
                i += 1;
            }
            let (code, report) = cgroup::run_negative_control(
                base_dir,
                max_bytes,
                swap_max,
                alloc_mib,
                hold_ms,
                interval_ms,
            );
            print_json(&report);
            std::process::exit(code);
        }
        "mem" => {
            let mut json_out = false;
            for arg in rest {
                match arg.as_str() {
                    "--json" => json_out = true,
                    other => {
                        eprintln!("xtask mem: unknown argument {other}");
                        usage();
                    }
                }
            }
            let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".to_string());
            let invocation = format!(
                "CARGO_TARGET_DIR={target} cargo run -q -p xtask --locked -- {}",
                args.join(" ")
            );
            let (code, report) = mem::run_mem(&invocation);
            if json_out {
                match serde_json::to_string(&report) {
                    Ok(s) => println!("{s}"),
                    Err(e) => {
                        eprintln!("xtask: failed to serialize report: {e}");
                        std::process::exit(1);
                    }
                }
            } else {
                print_json(&report);
            }
            std::process::exit(code);
        }
        "replay" => {
            let mut path: Option<&String> = None;
            for arg in rest {
                if arg.starts_with('-') {
                    eprintln!("xtask replay: unknown option {arg}");
                    usage();
                }
                if path.is_some() {
                    eprintln!("xtask replay: expected exactly one fixture path");
                    usage();
                }
                path = Some(arg);
            }
            let Some(path) = path else {
                eprintln!("xtask replay: missing fixture path");
                usage();
            };
            let (code, report) = replay::run_replay_cli(path);
            print_json(&report);
            std::process::exit(code);
        }
        other => {
            eprintln!("xtask: unknown subcommand {other}");
            usage();
        }
    }
}
