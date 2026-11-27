use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use iskra_config::default_config_path;
use iskra_proto::default_socket_path;
use iskra_server::server::run_server_with_config;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut socket_path: Option<PathBuf> = None;
    let mut config_path: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                socket_path = args.next().map(PathBuf::from);
            }
            "--config" => {
                config_path = args.next().map(PathBuf::from);
            }
            _ => {}
        }
    }

    let path = socket_path.unwrap_or_else(default_socket_path);
    let cfg_path = config_path.unwrap_or_else(default_config_path);
    let shutdown = Arc::new(AtomicBool::new(false));
    if let Err(e) = run_server_with_config(&path, shutdown, None, Some(cfg_path)) {
        eprintln!("iskra-server error: {e}");
        std::process::exit(1);
    }
}
