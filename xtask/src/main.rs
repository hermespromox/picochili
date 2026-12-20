//! Host-only task runner: measurement harness, fixture replay, inventory.
#![forbid(unsafe_code)]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("inventory") => {
            println!("xtask inventory: not implemented yet");
        }
        Some("cgroup") => {
            println!("xtask cgroup: not implemented yet");
        }
        Some("replay") => {
            println!("xtask replay: not implemented yet");
        }
        _ => {
            eprintln!("usage: xtask <inventory|cgroup|replay>");
            std::process::exit(2);
        }
    }
}
