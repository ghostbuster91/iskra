//! Stopping on request. Without a handler `SIGTERM` ends the daemon on the spot: its socket stays
//! behind, and nothing it has to do last gets done.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Only what is allowed in a signal handler: `OnceLock::get` and `store` are atomic operations.
extern "C" fn stop(_signal: libc::c_int) {
    if let Some(flag) = STOP.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

/// Set `shutdown` when the process is told to end: `SIGTERM` (`iskra daemons stop`, systemd at
/// logout or reboot), `SIGINT` (Ctrl+C in a terminal) or `SIGHUP`. The server's loop looks at it
/// at least every 50 ms. Programs in panes start with the default handlers, as `exec` restores
/// them. One that was ignored when the daemon started stays so: `nohup` is to outlive the terminal.
pub(crate) fn stop_on_signal(shutdown: Arc<AtomicBool>) -> io::Result<()> {
    // A second call keeps the first flag; the process has one server.
    let _ = STOP.set(shutdown);
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        if signal != libc::SIGTERM && is_ignored(signal) {
            continue;
        }
        // SAFETY: `stop` is async-signal-safe, and a zeroed `sigaction` with a handler and an
        // empty mask is valid.
        let rc = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = stop as extern "C" fn(libc::c_int) as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut())
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn is_ignored(signal: libc::c_int) -> bool {
    // SAFETY: a zeroed `sigaction` is valid to be written to, and no handler is set.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action) == 0
            && action.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use iskra_server::server::{ServerOptions, run_server_with_options};

    use super::*;

    #[test]
    fn sigterm_ends_the_server_cleanly_and_takes_its_socket_along() {
        let dir = std::env::temp_dir().join(format!("iskra-sigterm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create dir");
        let socket = dir.join("server.sock");
        let shutdown = Arc::new(AtomicBool::new(false));
        // SAFETY: as `nohup` does.
        unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) };
        stop_on_signal(shutdown.clone()).expect("install handlers");
        // SAFETY: would end the process if it were neither handled nor ignored.
        assert_eq!(unsafe { libc::raise(libc::SIGHUP) }, 0);
        assert!(!shutdown.load(Ordering::SeqCst));
        let server = std::thread::spawn({
            let socket = socket.clone();
            move || run_server_with_options(&socket, shutdown, ServerOptions::default())
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "the server did not start");
            std::thread::sleep(Duration::from_millis(5));
        }

        // SAFETY: sends this process a signal it handles.
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
        server.join().expect("no panic").expect("a clean stop");
        assert!(!socket.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
