// Copyright 2025 Adrian Helvik
// SPDX-License-Identifier: AGPL-3.0-only

use std::process::ExitCode;

use tokio::io::{stdin, stdout, BufReader};

#[tokio::main]
async fn main() -> ExitCode {
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("hyperion-dap {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "--help" | "-h" => {
                println!(
                    "hyperion-dap {} — JVM Debug Adapter Protocol (DAP) server\n\n\
                     USAGE:\n    hyperion-dap [OPTIONS]\n\n\
                     OPTIONS:\n    -V, --version    Print version information\n    -h, --help       Print this help message\n\n\
                     Communicates via DAP JSON-RPC over stdin/stdout.",
                    env!("CARGO_PKG_VERSION")
                );
                return ExitCode::SUCCESS;
            }
            _ => {}
        }
    }

    // Log to a file (not stderr/stdout to avoid protocol interference).
    hyperion_dap::logging::init_file_logging();

    let reader = BufReader::new(stdin());
    let writer = stdout();

    if let Err(e) = hyperion_dap::server::run(reader, writer).await {
        tracing::error!("DAP server error: {e}");
        // Exit without waiting for `tokio::io::stdin()`'s blocking reader thread,
        // which stays blocked in `read(0)` if the client hasn't closed stdin yet.
        std::process::exit(1);
    }

    tracing::info!("Hyperion DAP Server stopped");
    std::process::exit(0);
}
