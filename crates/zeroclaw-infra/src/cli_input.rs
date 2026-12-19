//! Terminal UTF-8 erase (`IUTF8`) line-discipline guard for interactive CLI
//! input on Linux/Android.

#[must_use]
pub fn ensure_terminal_utf8_erase() -> TerminalUtf8EraseGuard {
    imp::ensure_terminal_utf8_erase()
}

pub struct TerminalUtf8EraseGuard {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    fd: libc::c_int,
    #[cfg(any(target_os = "android", target_os = "linux"))]
    original: Option<libc::termios>,
}

#[cfg(any(target_os = "android", target_os = "linux"))]
impl Drop for TerminalUtf8EraseGuard {
    fn drop(&mut self) {
        let Some(original) = self.original.as_ref() else {
            return;
        };
        // Best-effort restoration: this guard only tweaks terminal line
        // discipline for interactive CLI input, and drop must not panic.
        // SAFETY: `original` was initialized by a successful `tcgetattr` on
        // this same descriptor, and the guard retains both until restoration.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, original);
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
impl Drop for TerminalUtf8EraseGuard {
    fn drop(&mut self) {}
}

#[cfg(any(target_os = "android", target_os = "linux"))]
mod imp {
    use super::TerminalUtf8EraseGuard;

    pub(super) fn ensure_terminal_utf8_erase() -> TerminalUtf8EraseGuard {
        ensure_terminal_utf8_erase_for_fd(libc::STDIN_FILENO)
    }

    pub(super) fn ensure_terminal_utf8_erase_for_fd(fd: libc::c_int) -> TerminalUtf8EraseGuard {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
        // SAFETY: `termios` points to writable, correctly aligned storage for
        // one `libc::termios`; initialization is trusted only when rc is zero.
        let rc = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
        if rc != 0 {
            return TerminalUtf8EraseGuard { fd, original: None };
        }

        // SAFETY: the successful `tcgetattr` above initialized every byte of
        // the `termios` output object.
        let original = unsafe { termios.assume_init() };
        if original.c_iflag & libc::IUTF8 != 0 {
            return TerminalUtf8EraseGuard { fd, original: None };
        }

        let mut updated = original;
        updated.c_iflag |= libc::IUTF8;
        // SAFETY: `updated` is a fully initialized `termios` value derived
        // from this descriptor's state and remains live for the call.
        let rc = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &updated) };
        TerminalUtf8EraseGuard {
            fd,
            original: (rc == 0).then_some(original),
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
mod imp {
    use super::TerminalUtf8EraseGuard;

    pub(super) fn ensure_terminal_utf8_erase() -> TerminalUtf8EraseGuard {
        TerminalUtf8EraseGuard {}
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[test]
    fn terminal_utf8_erase_guard_sets_and_restores_iutf8() {
        let mut master_fd = -1;
        let mut slave_fd = -1;
        // SAFETY: both output pointers refer to live `c_int` storage; the
        // optional name and termios/winsize inputs are intentionally null.
        let openpty_rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(openpty_rc, 0, "openpty failed");

        // SAFETY: `openpty` succeeded, so both descriptors are live. Each
        // `MaybeUninit` output is read only after its `tcgetattr` succeeds,
        // and both descriptors are closed exactly once at the end.
        unsafe {
            let mut original = std::mem::MaybeUninit::<libc::termios>::uninit();
            assert_eq!(libc::tcgetattr(slave_fd, original.as_mut_ptr()), 0);
            let mut original = original.assume_init();
            original.c_iflag &= !libc::IUTF8;
            assert_eq!(libc::tcsetattr(slave_fd, libc::TCSANOW, &original), 0);

            {
                let _guard = super::imp::ensure_terminal_utf8_erase_for_fd(slave_fd);
                let mut updated = std::mem::MaybeUninit::<libc::termios>::uninit();
                assert_eq!(libc::tcgetattr(slave_fd, updated.as_mut_ptr()), 0);
                assert_ne!(updated.assume_init().c_iflag & libc::IUTF8, 0);
            }

            let mut restored = std::mem::MaybeUninit::<libc::termios>::uninit();
            assert_eq!(libc::tcgetattr(slave_fd, restored.as_mut_ptr()), 0);
            assert_eq!(restored.assume_init().c_iflag & libc::IUTF8, 0);

            libc::close(slave_fd);
            libc::close(master_fd);
        }
    }
}
