//! Manual-paste fallback for the browser-flow callback (design §13.1).
//!
//! When the browser cannot reach ZeroClaw's loopback listener (ZeroClaw in
//! a container, the operator's browser on another machine, an SSH tunnel
//! that rewrote `host:port`), the flow still ends somewhere visible: the
//! final URL in the browser's address bar. The operator pastes that URL
//! into the terminal, and `classify_callback_url` grades it with exactly
//! the rules the socket callback would have gotten — the pasted text
//! carries no more authority than the callback itself, and the token
//! exchange keeps posting the ORIGINAL `redirect_uri` the code was minted
//! with (RFC 6749 §4.1.3), so the address-bar rewrite is irrelevant.
//!
//! Process stdin is read ONLY for the explicit admin command
//! (`zeroclaw mcp signin`; see the `allow_stdin_paste` note in
//! `manager::authorize`), whose process exits once the flow ends - so
//! the reader never races another stdin owner for a line. Agent-turn
//! sign-ins never touch stdin and stay browser + listener only. The
//! injected paste feed (`McpOAuthManager::paste_feed`) owns no stdin
//! and remains available to every caller.

use tokio::sync::mpsc;

/// Events emitted by the terminal paste reader.
pub(crate) enum PasteEvent {
    Line(String),
    #[cfg(unix)]
    Interrupted,
}

/// Guards terminal state and stops the background reader thread when the
/// waiting flow finishes (by paste, browser callback, timeout, or drop).
pub(crate) struct StdinPasteGuard {
    #[cfg(unix)]
    _inner: unix::GuardInner,
}

/// Forward terminal lines to the waiting flow until the flow stops
/// listening, stdin hits EOF, or a read fails. On Unix, disables canonical
/// line mode (`ICANON`), echo (`ECHO`), and kernel signal generation
/// (`ISIG`) before returning so pastes longer than the kernel's 4095-byte
/// canonical buffer are preserved intact, authorization codes are not echoed
/// back, and Ctrl-C (`0x03`) restores terminal settings cleanly before
/// aborting; the returned guard restores the original terminal settings on
/// drop regardless of how the flow ends.
pub(crate) fn spawn_stdin_reader(tx: mpsc::Sender<PasteEvent>) -> StdinPasteGuard {
    #[cfg(unix)]
    {
        StdinPasteGuard {
            _inner: unix::spawn_fd_reader(libc::STDIN_FILENO, tx),
        }
    }
    #[cfg(not(unix))]
    {
        std::thread::spawn(move || {
            use std::io::BufRead;
            let stdin = std::io::stdin();
            let mut lines = stdin.lock().lines();
            loop {
                match lines.next() {
                    Some(Ok(line)) => {
                        if tx.blocking_send(PasteEvent::Line(line)).is_err() {
                            return;
                        }
                    }
                    // EOF, or a read error the stream cannot recover from
                    // line-by-line: stop rather than spin on phantom lines.
                    Some(Err(_)) | None => return,
                }
            }
        });
        StdinPasteGuard {}
    }
}

#[cfg(unix)]
mod unix {
    use super::PasteEvent;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    /// Upper bound on one pasted redirect line (well above Linux's 4095-byte
    /// canonical tty buffer, while bounding accidental huge pastes).
    const MAX_PASTE_LINE_BYTES: usize = 64 * 1024;
    const POLL_TIMEOUT_MS: libc::c_int = 100;

    struct SavedTermios {
        fd: libc::c_int,
        original: libc::termios,
    }

    #[derive(Clone)]
    struct TermiosRestore(Arc<Mutex<Option<SavedTermios>>>);

    impl TermiosRestore {
        fn enter(fd: libc::c_int) -> Self {
            let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: `termios` points to writable, aligned storage for one
            // `libc::termios`; we only assume init when `tcgetattr` returns 0.
            if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } != 0 {
                return Self(Arc::new(Mutex::new(None)));
            }
            // SAFETY: `tcgetattr` returned 0, so `termios` is initialized.
            let original = unsafe { termios.assume_init() };
            let mut updated = original;
            // Disable `ICANON` (avoid Linux's 4095-byte canonical truncation),
            // `ECHO` (keep pasted authorization codes out of terminal scrollback),
            // `ISIG` (intercept Ctrl-C as `0x03` so terminal settings are always
            // restored before exiting), and `ICRNL` (so `\r\n` collapses to one
            // newline instead of `\n\n`), while leaving output flags intact.
            updated.c_iflag &= !libc::ICRNL;
            updated.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            updated.c_cc[libc::VMIN] = 1;
            updated.c_cc[libc::VTIME] = 0;
            // SAFETY: `updated` is fully initialized from `tcgetattr`.
            let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &updated) };
            let saved = (rc == 0).then_some(SavedTermios { fd, original });
            Self(Arc::new(Mutex::new(saved)))
        }

        fn restore(&self) {
            let saved = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(saved) = saved {
                // SAFETY: `original` came from a successful `tcgetattr` on `fd`.
                unsafe {
                    let _ = libc::tcsetattr(saved.fd, libc::TCSANOW, &saved.original);
                }
            }
        }
    }

    pub(super) struct GuardInner {
        stop: Arc<AtomicBool>,
        restore: TermiosRestore,
        #[cfg(test)]
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for GuardInner {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.restore.restore();
            #[cfg(test)]
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    pub(super) fn spawn_fd_reader(fd: libc::c_int, tx: mpsc::Sender<PasteEvent>) -> GuardInner {
        let restore = TermiosRestore::enter(fd);
        let thread_restore = restore.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            read_lines_from_fd(fd, tx, &thread_stop, &thread_restore);
            thread_restore.restore();
        });
        #[cfg(not(test))]
        let _ = handle;
        GuardInner {
            stop,
            restore,
            #[cfg(test)]
            thread: Some(handle),
        }
    }

    fn sanitize_pasted_line(raw: String) -> String {
        if raw.contains("\x1b[200~") || raw.contains("\x1b[201~") {
            raw.replace("\x1b[200~", "").replace("\x1b[201~", "")
        } else {
            raw
        }
    }

    fn read_lines_from_fd(
        fd: libc::c_int,
        tx: mpsc::Sender<PasteEvent>,
        stop: &AtomicBool,
        restore: &TermiosRestore,
    ) {
        let mut chunk = [0u8; 4096];
        let mut buf = Vec::new();
        let mut overflow = false;
        let mut last_was_cr = false;
        while !stop.load(Ordering::Acquire) {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is a valid, live `pollfd` slice of length 1.
            let ready = unsafe { libc::poll(&mut pfd, 1, POLL_TIMEOUT_MS) };
            if ready == 0 {
                continue;
            }
            if ready < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if pfd.revents & libc::POLLIN == 0 {
                // `POLLHUP`, `POLLERR`, or `POLLNVAL` with no buffered input left.
                return;
            }
            // SAFETY: `chunk` is a valid writable buffer of `chunk.len()` bytes.
            let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted
                    || err.kind() == std::io::ErrorKind::WouldBlock
                {
                    continue;
                }
                return;
            }
            if n == 0 {
                if !overflow
                    && !buf.is_empty()
                    && let Ok(line) = String::from_utf8(std::mem::take(&mut buf))
                {
                    let _ = tx.blocking_send(PasteEvent::Line(sanitize_pasted_line(line)));
                }
                return;
            }
            let Ok(count) = usize::try_from(n) else {
                return;
            };
            for &byte in &chunk[..count] {
                if byte == b'\n' && std::mem::take(&mut last_was_cr) {
                    continue;
                }
                match byte {
                    b'\n' | b'\r' => {
                        last_was_cr = byte == b'\r';
                        if overflow {
                            eprintln!(
                                "MCP OAuth: pasted URL exceeded {MAX_PASTE_LINE_BYTES} bytes; still waiting for the sign-in."
                            );
                            overflow = false;
                            buf.clear();
                            continue;
                        }
                        let bytes = std::mem::take(&mut buf);
                        match String::from_utf8(bytes) {
                            Ok(line) => {
                                if tx
                                    .blocking_send(PasteEvent::Line(sanitize_pasted_line(line)))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(_) => {
                                eprintln!(
                                    "MCP OAuth: pasted input was not valid UTF-8; still waiting for the sign-in."
                                );
                            }
                        }
                    }
                    // Ctrl-C (`0x03`): restore terminal mode before notifying the flow.
                    0x03 => {
                        restore.restore();
                        let _ = tx.blocking_send(PasteEvent::Interrupted);
                        return;
                    }
                    // Ctrl-D in non-canonical mode acts as EOF when the line is empty.
                    0x04 if buf.is_empty() && !overflow => return,
                    0x08 | 0x7f if !overflow => {
                        while let Some(last) = buf.pop() {
                            // Stop after removing the leading byte of the UTF-8 char.
                            if last & 0xC0 != 0x80 {
                                break;
                            }
                        }
                    }
                    b => {
                        last_was_cr = false;
                        if overflow {
                            continue;
                        }
                        if buf.len() >= MAX_PASTE_LINE_BYTES {
                            overflow = true;
                            buf.clear();
                            continue;
                        }
                        buf.push(b);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct OwnedFd(libc::c_int);
        impl Drop for OwnedFd {
            fn drop(&mut self) {
                // SAFETY: `OwnedFd` exclusively owns this live descriptor.
                unsafe {
                    let _ = libc::close(self.0);
                }
            }
        }

        fn open_pty_pair() -> (OwnedFd, OwnedFd) {
            let mut master_fd = -1;
            let mut slave_fd = -1;
            // SAFETY: output pointers refer to live `c_int` storage; optional
            // name, termios, and winsize pointers are intentionally null.
            let rc = unsafe {
                libc::openpty(
                    &mut master_fd,
                    &mut slave_fd,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
            (OwnedFd(master_fd), OwnedFd(slave_fd))
        }

        fn get_termios(fd: libc::c_int) -> libc::termios {
            let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
            // SAFETY: `termios` points to aligned writable storage; only assumed
            // initialized after `tcgetattr` returns 0.
            assert_eq!(unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) }, 0);
            unsafe { termios.assume_init() }
        }

        #[test]
        fn pty_reader_preserves_redirect_url_longer_than_4095_bytes_and_restores_termios() {
            use super::super::super::listener::{
                CallbackFlow, CallbackVerdict, classify_callback_url,
            };
            use super::super::super::pkce::Pkce;

            let (master, slave) = open_pty_pair();
            let mut original = get_termios(slave.0);
            original.c_iflag |= libc::ICRNL;
            original.c_lflag |= libc::ICANON | libc::ECHO | libc::ISIG;
            // SAFETY: `original` was initialized by `tcgetattr`.
            assert_eq!(
                unsafe { libc::tcsetattr(slave.0, libc::TCSANOW, &original) },
                0
            );

            let code = "a".repeat(5200);
            let expected = format!("http://localhost:9999/callback?code={code}&state=s1");
            assert!(expected.len() > 5000);
            let wire = format!("\x1b[200~{expected}\x1b[201~\r\n");

            let (tx, mut rx) = mpsc::channel(4);
            let guard = spawn_fd_reader(slave.0, tx);

            let active = get_termios(slave.0);
            assert_eq!(active.c_lflag & libc::ICANON, 0, "ICANON must be disabled");
            assert_eq!(active.c_lflag & libc::ECHO, 0, "ECHO must be disabled");
            assert_eq!(active.c_lflag & libc::ISIG, 0, "ISIG must be disabled");

            let master_fd = master.0;
            let writer = std::thread::spawn(move || {
                let bytes = wire.as_bytes();
                let mut written = 0;
                while written < bytes.len() {
                    // SAFETY: slice pointer is live for the remaining length.
                    let n = unsafe {
                        libc::write(
                            master_fd,
                            bytes[written..].as_ptr().cast(),
                            bytes.len() - written,
                        )
                    };
                    assert!(
                        n > 0,
                        "pty write failed: {}",
                        std::io::Error::last_os_error()
                    );
                    written += usize::try_from(n).expect("positive write count");
                }
            });

            let Some(PasteEvent::Line(received)) = rx.blocking_recv() else {
                panic!("reader must deliver long URL");
            };
            writer.join().expect("writer finished");
            assert_eq!(received.len(), expected.len());
            assert_eq!(received, expected);
            let url = reqwest::Url::parse(&received).expect("pasted URL parses");
            let flow = CallbackFlow {
                state: "s1".to_string(),
                issuer: "https://as.example".to_string(),
                require_iss: false,
                pkce: Pkce::generate(),
            };
            assert!(
                matches!(classify_callback_url(&url, &flow), CallbackVerdict::Code(c) if c == code),
                "long pasted URL from PTY must classify intact"
            );

            drop(guard);
            let restored = get_termios(slave.0);
            assert_eq!(
                restored.c_iflag, original.c_iflag,
                "terminal input flags restored"
            );
            assert_eq!(
                restored.c_lflag, original.c_lflag,
                "terminal local flags restored"
            );
        }

        #[test]
        fn dropping_guard_without_input_restores_termios() {
            let (_master, slave) = open_pty_pair();
            let mut original = get_termios(slave.0);
            original.c_lflag |= libc::ICANON | libc::ECHO;
            // SAFETY: `original` was initialized by `tcgetattr`.
            assert_eq!(
                unsafe { libc::tcsetattr(slave.0, libc::TCSANOW, &original) },
                0
            );

            let (tx, _rx) = mpsc::channel(4);
            let guard = spawn_fd_reader(slave.0, tx);
            assert_eq!(get_termios(slave.0).c_lflag & libc::ICANON, 0);
            drop(guard);
            assert_eq!(get_termios(slave.0).c_lflag, original.c_lflag);
        }

        #[test]
        fn pty_reader_handles_crlf_backspace_and_eof() {
            let (master, slave) = open_pty_pair();
            let mut original = get_termios(slave.0);
            original.c_iflag |= libc::ICRNL;
            original.c_lflag |= libc::ICANON | libc::ECHO;
            // SAFETY: `original` was initialized by `tcgetattr`.
            assert_eq!(
                unsafe { libc::tcsetattr(slave.0, libc::TCSANOW, &original) },
                0
            );

            let (tx, mut rx) = mpsc::channel(4);
            let guard = spawn_fd_reader(slave.0, tx);
            let payload = b"bad\x7f\x7f\x7fhttp://localhost:9999/callback?code=c1&state=s1\r\n\x04";
            // SAFETY: `payload` is live for `payload.len()` bytes.
            let written = unsafe { libc::write(master.0, payload.as_ptr().cast(), payload.len()) };
            assert_eq!(
                usize::try_from(written).ok(),
                Some(payload.len()),
                "pty write failed: {}",
                std::io::Error::last_os_error()
            );

            let Some(PasteEvent::Line(first)) = rx.blocking_recv() else {
                panic!("first line");
            };
            assert_eq!(first, "http://localhost:9999/callback?code=c1&state=s1");
            assert!(
                rx.blocking_recv().is_none(),
                "Ctrl-D must stop reader on EOF"
            );

            drop(guard);
            assert_eq!(get_termios(slave.0).c_lflag, original.c_lflag);
            assert_eq!(get_termios(slave.0).c_iflag, original.c_iflag);
        }

        #[test]
        fn pty_reader_restores_termios_on_ctrl_c() {
            let (master, slave) = open_pty_pair();
            let mut original = get_termios(slave.0);
            original.c_lflag |= libc::ICANON | libc::ECHO | libc::ISIG;
            // SAFETY: `original` was initialized by `tcgetattr`.
            assert_eq!(
                unsafe { libc::tcsetattr(slave.0, libc::TCSANOW, &original) },
                0
            );

            let (tx, mut rx) = mpsc::channel(4);
            let guard = spawn_fd_reader(slave.0, tx);
            // SAFETY: single byte `0x03` (Ctrl-C) is live.
            let written = unsafe { libc::write(master.0, [0x03u8].as_ptr().cast(), 1) };
            assert_eq!(written, 1);

            assert!(matches!(rx.blocking_recv(), Some(PasteEvent::Interrupted)));
            assert_eq!(
                get_termios(slave.0).c_lflag,
                original.c_lflag,
                "Ctrl-C must restore terminal mode before signalling interrupt"
            );
            drop(guard);
        }
    }
}
