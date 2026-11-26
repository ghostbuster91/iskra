//! Linux pseudo-terminal (PTY) lifecycle management owned by `iskra-server`.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr;

pub struct Pty {
    master: OwnedFd,
    child_pid: libc::pid_t,
    pending_write: Vec<u8>,
}

impl Pty {
    pub fn spawn(cols: u16, rows: u16, pixel_w: u16, pixel_h: u16) -> io::Result<Self> {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        Self::spawn_program(cols, rows, pixel_w, pixel_h, &shell, &[])
    }

    pub fn spawn_program(
        cols: u16,
        rows: u16,
        pixel_w: u16,
        pixel_h: u16,
        program: &str,
        args: &[&str],
    ) -> io::Result<Self> {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: pixel_w,
            ws_ypixel: pixel_h,
        };

        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                ptr::null_mut(),
                ptr::null(),
                &ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }

        let prog_c =
            CString::new(program).unwrap_or_else(|_| CString::new("/bin/sh").expect("valid cstr"));
        let mut argv_c: Vec<CString> = Vec::with_capacity(1 + args.len());
        argv_c.push(prog_c.clone());
        for a in args {
            if let Ok(c) = CString::new(*a) {
                argv_c.push(c);
            }
        }
        let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(ptr::null());

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(io::Error::last_os_error());
        }

        if pid == 0 {
            unsafe {
                libc::close(master_fd);
                libc::setsid();
                libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_fd, libc::STDIN_FILENO);
                libc::dup2(slave_fd, libc::STDOUT_FILENO);
                libc::dup2(slave_fd, libc::STDERR_FILENO);
                if slave_fd > libc::STDERR_FILENO {
                    libc::close(slave_fd);
                }

                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::signal(libc::SIGTSTP, libc::SIG_DFL);
                libc::signal(libc::SIGTTIN, libc::SIG_DFL);
                libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);

                let set_env = |k: &str, v: &str| {
                    if let (Ok(kc), Ok(vc)) = (CString::new(k), CString::new(v)) {
                        libc::setenv(kc.as_ptr(), vc.as_ptr(), 1);
                    }
                };
                set_env("TERM", "xterm-256color");
                set_env("COLORTERM", "truecolor");
                set_env("TERM_PROGRAM", "iskra");
                set_env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
                if let Ok(kc) = CString::new("ZSH_TMUX_AUTOSTART") {
                    libc::unsetenv(kc.as_ptr());
                }

                libc::execvp(prog_c.as_ptr(), argv_ptrs.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave_fd);
            let flags = libc::fcntl(master_fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fd_flags = libc::fcntl(master_fd, libc::F_GETFD);
            if fd_flags >= 0 {
                libc::fcntl(master_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }

        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
        Ok(Self {
            master,
            child_pid: pid,
            pending_write: Vec::new(),
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }

    pub fn resize(&self, cols: u16, rows: u16, pixel_w: u16, pixel_h: u16) {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: pixel_w,
            ws_ypixel: pixel_h,
        };
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }

    /// Read all currently available bytes without blocking.
    /// Returns `Ok(None)` on EOF (child exited).
    pub fn read_available(&self, out: &mut Vec<u8>) -> io::Result<Option<usize>> {
        let mut total = 0;
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n =
                unsafe { libc::read(self.master.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n > 0 {
                let n = n as usize;
                out.extend_from_slice(&buf[..n]);
                total += n;
                if total >= 256 * 1024 {
                    break;
                }
            } else if n == 0 {
                return Ok(if total > 0 { Some(total) } else { None });
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => return Ok(Some(total)),
                    io::ErrorKind::Interrupted => continue,
                    _ if err.raw_os_error() == Some(libc::EIO) => {
                        return Ok(if total > 0 { Some(total) } else { None });
                    }
                    _ => return Err(err),
                }
            }
        }
        Ok(Some(total))
    }

    pub fn queue_write(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.pending_write.extend_from_slice(data);
        let _ = self.flush_writes();
    }

    pub fn has_pending_writes(&self) -> bool {
        !self.pending_write.is_empty()
    }

    pub fn flush_writes(&mut self) -> io::Result<()> {
        while !self.pending_write.is_empty() {
            let n = unsafe {
                libc::write(
                    self.master.as_raw_fd(),
                    self.pending_write.as_ptr().cast(),
                    self.pending_write.len(),
                )
            };
            if n > 0 {
                self.pending_write.drain(..n as usize);
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(err),
                }
            }
        }
        Ok(())
    }

    pub fn child_exited(&self) -> bool {
        let mut status: libc::c_int = 0;
        let res = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
        res == self.child_pid
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        unsafe {
            libc::kill(self.child_pid, libc::SIGHUP);
            let mut status: libc::c_int = 0;
            libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
        }
    }
}
