//! tvs-mobile command line entry point.
//!
//! Subcommands (`serve`, `once`, `export`, `doctor`, `healthcheck`) are
//! being built on the dev branch; this skeleton only wires `--version`
//! and `healthcheck` so CI and container health checks have a real binary.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("tvs-mobile {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("healthcheck") => {
            // Placeholder until the server lands: the process itself is up.
            // Do not wire this to a Docker HEALTHCHECK yet — it would
            // report healthy for a server that does not exist.
            println!("ok");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("usage: tvs-mobile [--version | healthcheck]");
            eprintln!("serve/once/export/doctor are under development on the dev branch");
            ExitCode::from(2)
        }
    }
}
