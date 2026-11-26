use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use iskra_proto::default_socket_path;
use iskra_server::server::run_server;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut socket_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        if arg == "--socket" {
            socket_path = args.next().map(PathBuf::from);
        }
    }

    let path = socket_path.unwrap_or_else(default_socket_path);
    let shutdown = Arc::new(AtomicBool::new(false));
    if let Err(e) = run_server(&path, shutdown, None) {
        eprintln!("iskra-server error: {e}");
        std::process::exit(1);
    }
}
