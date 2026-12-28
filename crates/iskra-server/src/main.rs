// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::print_stderr
)]

mod signals;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use iskra_config::default_config_path;
use iskra_proto::daemons::{history_path, saved_sessions_path};
use iskra_proto::log_line;
use iskra_proto::logs::{self, StderrLog};
use iskra_proto::{PROTOCOL_VERSION, default_socket_path};
use iskra_server::server::{ServerOptions, run_server_with_options};

fn main() {
    if iskra_version::requested() {
        println!("{}", iskra_version::line("iskra-server", PROTOCOL_VERSION));
        return;
    }

    // Whoever started the daemon chose where `stderr` goes (ADR-0021); a panic is recorded there.
    logs::install_panic_hook("iskra-server", None);
    logs::announce("iskra-server");

    let mut args = std::env::args().skip(1);
    let mut socket_path: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" | "--config" => {
                let Some(value) = args.next().map(PathBuf::from) else {
                    log_line!("iskra-server: {arg} needs a value");
                    std::process::exit(1);
                };
                if arg == "--socket" {
                    socket_path = Some(value);
                } else {
                    config_path = Some(value);
                }
            }
            "-h" | "--help" => {
                println!("Usage: iskra-server [--socket PATH] [--config PATH] [--version]");
                return;
            }
            other => {
                log_line!("iskra-server: unknown argument `{other}`");
                std::process::exit(1);
            }
        }
    }

    let path = socket_path.unwrap_or_else(default_socket_path);
    let cfg_path = config_path.unwrap_or_else(default_config_path);
    let shutdown = Arc::new(AtomicBool::new(false));
    if let Err(e) = signals::stop_on_signal(shutdown.clone()) {
        log_line!("iskra-server: cannot handle SIGTERM, it will end the daemon at once: {e}");
    }
    let options = ServerOptions {
        config_path: Some(cfg_path),
        // Ours to look after only if `stderr` is the log a starter opened for this socket.
        stderr_log: logs::server_log_path(&path).and_then(StderrLog::at),
        saved_sessions: saved_sessions_path(&path),
        history: history_path(&path),
        ..ServerOptions::from_env()
    };
    if let Err(e) = run_server_with_options(&path, shutdown, options) {
        log_line!("iskra-server error: {e}");
        std::process::exit(1);
    }
}
