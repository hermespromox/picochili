//! picohermes CLI. Exit codes: 0 ok, 2 usage/config, 3 policy, 4 upstream,
//! 5 resource limit, 6 storage/recovery fault.
#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};

const EXIT_USAGE: u8 = 2;

#[derive(Parser)]
#[command(name = "picohermes", version, about = "Low-memory single-user agent")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check toolchain, configuration and platform prerequisites.
    Doctor,
    /// One-shot text request (not implemented yet).
    Run {
        #[arg(long)]
        prompt: String,
    },
    /// Run the daemon (not implemented yet).
    Daemon {
        #[arg(long)]
        config: Option<String>,
    },
    /// Machine-readable local status.
    Status {
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Doctor => doctor(),
        Command::Run { prompt } => {
            let _ = prompt;
            eprintln!("error: `run` is not implemented in this build");
            EXIT_USAGE
        }
        Command::Daemon { config } => {
            let _ = config;
            eprintln!("error: `daemon` is not implemented in this build");
            EXIT_USAGE
        }
        Command::Status { json } => {
            let _ = json;
            eprintln!("error: `status` is not implemented in this build");
            EXIT_USAGE
        }
    };
    std::process::exit(code as i32);
}

fn doctor() -> u8 {
    println!("picohermes {}", env!("CARGO_PKG_VERSION"));
    for marker in [
        pico_core::CRATE,
        pico_store::CRATE,
        pico_wire::CRATE,
        pico_agent::CRATE,
        pico_tools::CRATE,
        pico_gateway::CRATE,
    ] {
        println!("crate: {marker}");
    }
    0
}
