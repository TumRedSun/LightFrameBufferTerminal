// SPDX-License-Identifier: GPL-3.0-only
//! PTY creation (openpty + fork + exec), winsize sync, child reaping.

use std::ffi::CString;
use std::os::unix::io::RawFd;

/// Force a fd into raw mode (kept for tools/debugging; the compositor
/// deliberately leaves the pty termios in its cooked default).
#[allow(dead_code)]
pub fn set_raw(fd: RawFd) {
    let mut tio = unsafe { std::mem::zeroed::<libc::termios>() };
    unsafe {
        if libc::tcgetattr(fd, &mut tio) != 0 {
            return;
        }
        libc::cfmakeraw(&mut tio);
        libc::tcsetattr(fd, libc::TCSANOW, &tio);
    }
}

pub fn set_winsize(fd: RawFd, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ, &ws);
    }
}

/// Fork a child attached to a fresh PTY. Returns (master_fd, pid).
pub fn spawn_pty(
    cols: u16,
    rows: u16,
    command: &str,
    shell: &str,
    is_shell_itself: bool,
) -> Option<(RawFd, i32)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    unsafe {
        if libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) != 0
        {
            eprintln!("lft: openpty failed");
            return None;
        }
    }
    // Leave the pty termios at the openpty default (cooked: ONLCR, ISIG,
    // ECHO...).  cfmakeraw here would break "\n" output (no \r), Ctrl+C
    // and echo for every child; the shell/TUI apps set the modes they need
    // themselves.  The compositor side reads the master directly, which is
    // unaffected by the line discipline's input-side processing.
    set_winsize(master, cols, rows);

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        eprintln!("lft: fork failed");
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        return None;
    }
    if pid > 0 {
        unsafe {
            libc::close(slave);
        }
        return Some((master, pid));
    }

    // child
    unsafe {
        libc::setsid();
        if libc::ioctl(slave, libc::TIOCSCTTY, 0) != 0 {}
        libc::dup2(slave, 0);
        libc::dup2(slave, 1);
        libc::dup2(slave, 2);
        if slave > 2 {
            libc::close(slave);
        }
        libc::close(master);

        let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into());
        std::env::set_var("TERM", term);
        std::env::set_var("COLORTERM", "truecolor");
        std::env::set_var("SHELL", shell);
        if std::env::var("LANG").is_err() {
            std::env::set_var("LANG", "C.UTF-8");
        }
        if let Ok(home) = std::env::var("HOME") {
            std::env::set_var("PWD", &home);
        }
        std::env::set_var("LFT", "1");

        if is_shell_itself {
            let sh = CString::new(shell).unwrap();
            let null = std::ptr::null::<libc::c_char>();
            let argv: [*const libc::c_char; 2] = [sh.as_ptr(), null];
            libc::execvp(sh.as_ptr(), argv.as_ptr());
        } else {
            // exec the command directly (PATH lookup via execvp)
            let parts: Vec<&str> = command.split_whitespace().collect();
            if parts.is_empty() {
                libc::_exit(127);
            }
            let mut argv: Vec<CString> = Vec::new();
            for a in &parts {
                argv.push(CString::new(*a).unwrap_or_default());
            }
            let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|s| s.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            libc::execvp(argv[0].as_ptr(), ptrs.as_ptr());
        }
        // exec failed
        eprintln!("lft: exec failed");
        libc::_exit(127);
    }
}

/// Detached autostart command (no PTY, no shell parsing, whitespace split).
pub fn spawn_detached(command: &str) {
    let pid = unsafe { libc::fork() };
    if pid > 0 {
        return;
    }
    if pid < 0 {
        return;
    }
    unsafe {
        libc::setsid();
        let devnull = CString::new("/dev/null").unwrap();
        let fd = libc::open(devnull.as_ptr(), libc::O_RDWR);
        if fd >= 0 {
            libc::dup2(fd, 0);
            libc::dup2(fd, 1);
            libc::dup2(fd, 2);
            if fd > 2 {
                libc::close(fd);
            }
        }
        let parts: Vec<&str> = command.split_whitespace().collect();
        if parts.is_empty() {
            libc::_exit(0);
        }
        let mut argv: Vec<CString> = Vec::new();
        for a in &parts {
            argv.push(CString::new(*a).unwrap_or_default());
        }
        let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        libc::execvp(argv[0].as_ptr(), ptrs.as_ptr());
        libc::_exit(127);
    }
}

/// Reap all finished children. Returns a list of (pid) that exited.
pub fn reap_children() -> Vec<i32> {
    let mut exited = Vec::new();
    unsafe {
        loop {
            let mut status: libc::c_int = 0;
            let pid = libc::waitpid(-1, &mut status, libc::WNOHANG);
            if pid <= 0 {
                break;
            }
            exited.push(pid);
        }
    }
    exited
}

pub fn kill_child(pid: i32) {
    unsafe {
        libc::kill(pid, libc::SIGHUP);
    }
}
