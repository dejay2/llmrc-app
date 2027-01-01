//! Raw keyboard mode for `llmrc shell`.

use anyhow::Result;

#[cfg(unix)]
mod imp {
    use super::*;

    pub struct Raw(libc::termios);

    impl Raw {
        pub fn enter() -> Result<Self> {
            // SAFETY: termios is plain data and both calls check their result.
            unsafe {
                let mut old: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(0, &mut old) != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                let mut raw = old;
                libc::cfmakeraw(&mut raw);
                if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                Ok(Raw(old))
            }
        }
    }

    impl Drop for Raw {
        fn drop(&mut self) {
            tidy();
            // SAFETY: restores the settings read in `enter`.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
        }
    }

    pub fn size() -> (u16, u16) {
        // SAFETY: the kernel fills the struct we pass.
        let w = unsafe {
            let mut w: libc::winsize = std::mem::zeroed();
            if libc::ioctl(1, libc::TIOCGWINSZ, &mut w) != 0 {
                return (80, 24);
            }
            w
        };
        if w.ws_col == 0 || w.ws_row == 0 {
            (80, 24)
        } else {
            (w.ws_col, w.ws_row)
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::System::Console::*;

    pub struct Raw {
        input: u32,
        output: u32,
    }

    impl Raw {
        pub fn enter() -> Result<Self> {
            // SAFETY: standard handles of this process; results are checked.
            unsafe {
                let (hi, ho) = (
                    GetStdHandle(STD_INPUT_HANDLE),
                    GetStdHandle(STD_OUTPUT_HANDLE),
                );
                let (mut input, mut output) = (0, 0);
                if GetConsoleMode(hi, &mut input) == 0 || GetConsoleMode(ho, &mut output) == 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                let raw = (input
                    & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                let vt = output | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN;
                if SetConsoleMode(hi, raw) == 0 || SetConsoleMode(ho, vt) == 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                Ok(Raw { input, output })
            }
        }
    }

    impl Drop for Raw {
        fn drop(&mut self) {
            tidy();
            // SAFETY: restores the modes read in `enter`.
            unsafe {
                SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), self.input);
                SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), self.output);
            }
        }
    }

    pub fn size() -> (u16, u16) {
        // SAFETY: the call fills the struct we pass and its result is checked.
        unsafe {
            let mut i: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut i) == 0 {
                return (80, 24);
            }
            let w = i.srWindow;
            ((w.Right - w.Left + 1) as u16, (w.Bottom - w.Top + 1) as u16)
        }
    }
}

/// Programs on the other side may have switched on mouse, focus or paste
/// reports, hidden the cursor, changed the arrow keys, or be using the second
/// screen, as editors do. Undo that before handing the terminal back. Leaving
/// the second screen also puts the cursor where it was last noted. So it is noted
/// first, or it would jump if there was no second screen in use.
fn tidy() {
    use std::io::Write;
    let mut o = std::io::stdout();
    // If the terminal is gone there is nothing to tidy.
    let _ = o.write_all(
        b"\x1b7\x1b[?1049l\x1b[?1l\x1b>\x1b[?9001l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[m",
    );
    let _ = o.flush();
}

pub use imp::*;
