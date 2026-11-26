//! `iskra` CLI for inspecting and controlling `iskra-server` sessions.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg, default_socket_path};

fn find_sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

fn rpc(socket: &Path, msg: ClientMsg) -> Result<ServerMsg, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .map_err(|e| e.to_string())?;
    match read_frame_blocking::<_, ServerMsg>(&mut stream).map_err(|e| e.to_string())? {
        Some(ServerMsg::Welcome { .. }) => {}
        Some(ServerMsg::Error { message }) => return Err(message),
        other => return Err(format!("unexpected handshake response: {other:?}")),
    }
    write_frame_blocking(&mut stream, &msg).map_err(|e| e.to_string())?;
    read_frame_blocking::<_, ServerMsg>(&mut stream)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "server closed connection".to_string())
}

fn usage() {
    eprintln!(
        "iskra (proto v{PROTOCOL_VERSION})\n\n\
         Usage:\n  \
           iskra attach [session]         Open GUI attached to session (default: main)\n  \
           iskra ls                       List active sessions on iskra-server\n  \
           iskra kill-session <name|id>   Terminate a session\n  \
           iskra server [--socket PATH]   Run iskra-server in foreground"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = default_socket_path();

    match args.first().map(String::as_str) {
        Some("ls") | Some("list-sessions") => match rpc(&socket, ClientMsg::ListSessions) {
            Ok(ServerMsg::Sessions(sessions)) => {
                if sessions.is_empty() {
                    println!("No active sessions.");
                } else {
                    for s in sessions {
                        let title = if s.title.is_empty() {
                            String::new()
                        } else {
                            format!("  \"{}\"", s.title)
                        };
                        println!(
                            "{}\t{}\t{}x{}\t{} client(s){title}",
                            s.id.0, s.name, s.cols, s.rows, s.attached_clients
                        );
                    }
                }
            }
            Ok(ServerMsg::Error { message }) => {
                eprintln!("error: {message}");
                std::process::exit(1);
            }
            Ok(other) => {
                eprintln!("unexpected reply: {other:?}");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Some("kill-session") => {
            let Some(target) = args.get(1) else {
                eprintln!("usage: iskra kill-session <name|id>");
                std::process::exit(2);
            };
            match rpc(
                &socket,
                ClientMsg::KillSession {
                    target: target.clone(),
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => {
                    eprintln!("error: {message}");
                    std::process::exit(1);
                }
                Ok(other) => {
                    eprintln!("unexpected reply: {other:?}");
                    std::process::exit(1);
                }
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
        }
        Some("attach") => {
            let session = args.get(1).map(String::as_str).unwrap_or("main");
            let gui = find_sibling_binary("iskra-gui");
            let status = Command::new(&gui)
                .args(["--session", session])
                .status()
                .unwrap_or_else(|e| {
                    eprintln!("failed to launch {}: {e}", gui.display());
                    std::process::exit(1);
                });
            std::process::exit(status.code().unwrap_or(0));
        }
        Some("server") => {
            let srv = find_sibling_binary("iskra-server");
            let status = Command::new(&srv)
                .args(&args[1..])
                .status()
                .unwrap_or_else(|e| {
                    eprintln!("failed to launch {}: {e}", srv.display());
                    std::process::exit(1);
                });
            std::process::exit(status.code().unwrap_or(0));
        }
        _ => {
            usage();
        }
    }
}
