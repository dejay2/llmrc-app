//! X11, spoken directly so the program needs no system libraries.

use std::{
    ffi::OsString,
    io::Read,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use x11rb::{
    CURRENT_TIME,
    connection::Connection,
    protocol::{
        xfixes::ConnectionExt as _,
        xkb::{ConnectionExt as _, Group, ID},
        xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, ImageFormat,
            KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT, ModMask, Window,
        },
        xtest::ConnectionExt as _,
    },
    rust_connection::{DefaultStream, RustConnection},
    wrapper::ConnectionExt as _,
};

use super::{Again, Frame, Key, Named};
use crate::proto::{Button, fail};

/// Where every display has a socket. Anybody on this computer can add one.
const SOCKETS: &str = "/tmp/.X11-unix";

/// A background service starts without knowing which display to use, and maybe
/// before there is one. This tells the commands and terminals it starts.
pub fn display_env() -> Vec<(&'static str, OsString)> {
    if std::env::var_os("DISPLAY").is_some() {
        return vec![];
    }
    let dir = Path::new(SOCKETS);
    let Some(n) = displays(dir).into_iter().find(|n| dial(dir, *n).is_some()) else {
        return vec![];
    };
    let mut out = vec![("DISPLAY", format!(":{n}").into())];
    if std::env::var_os("XAUTHORITY").is_none()
        && let Some(f) = authorities()
            .into_iter()
            .find(|f| !cookies(&own_file(f), n).is_empty())
    {
        out.push(("XAUTHORITY", f.into()));
    }
    out
}

/// The displays in this folder, lowest number first.
fn displays(dir: &Path) -> Vec<u32> {
    let mut all: Vec<u32> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.strip_prefix('X')?.parse().ok())
        .collect();
    all.sort_unstable();
    all
}

/// Opens a display we found ourselves. Another user could run a false one to
/// read what is typed, so it must belong to us or to the administrator. Asked of
/// this very connection, as the file may be replaced at any time.
fn dial(dir: &Path, n: u32) -> Option<UnixStream> {
    // SAFETY: cannot fail.
    let me = unsafe { libc::geteuid() };
    let s = dial_any(&dir.join(format!("X{n}"))).ok()?;
    is_trusted(&s, me).then_some(s)
}

fn is_trusted(s: &UnixStream, me: u32) -> bool {
    owner(s).is_ok_and(|o| o == 0 || o == me)
}

/// Unlike the standard one it never waits, which somebody could make last for ever.
fn dial_any(path: &Path) -> std::io::Result<UnixStream> {
    use std::io::Error;
    // SAFETY: plain numbers and bytes, for which zero is fine.
    let mut at: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    at.sun_family = libc::AF_UNIX as _;
    let path = path.as_os_str().as_bytes();
    if path.len() >= at.sun_path.len() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    for (to, from) in at.sun_path.iter_mut().zip(path) {
        *to = *from as _;
    }
    let kind = libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK;
    // SAFETY: the socket is new and ours alone, and the address is of the size given.
    unsafe {
        let s = libc::socket(libc::AF_UNIX, kind, 0);
        if s < 0 {
            return Err(Error::last_os_error());
        }
        let s = UnixStream::from_raw_fd(s);
        let size = size_of_val(&at) as libc::socklen_t;
        if libc::connect(s.as_raw_fd(), (&raw const at).cast(), size) != 0 {
            return Err(Error::last_os_error());
        }
        Ok(s)
    }
}

/// The user who runs the program at the other end.
fn owner(s: &UnixStream) -> std::io::Result<u32> {
    let mut who = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut size = size_of_val(&who) as libc::socklen_t;
    // SAFETY: the socket is open, and `who` is of the size given.
    let failed = unsafe {
        libc::getsockopt(
            s.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut who).cast(),
            &mut size,
        )
    };
    if failed != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(who.uid)
}

/// Where the password for a display may be. The login screens of GNOME and KDE
/// keep it in a place that only programs started from the desktop are told.
fn authorities() -> Vec<PathBuf> {
    // SAFETY: cannot fail.
    let run = PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }));
    let given = std::env::var_os("XAUTHORITY").map(PathBuf::from);
    let usual = || Some(PathBuf::from(std::env::var_os("HOME")?).join(".Xauthority"));
    let mut all: Vec<_> = given.or_else(usual).into_iter().collect();
    all.push(run.join("gdm/Xauthority"));
    for dir in [&run, Path::new("/tmp")] {
        let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let sddm = files.filter(|f| f.file_name().as_bytes().starts_with(b"xauth_"));
        all.extend(sddm.map(|f| f.path()));
    }
    all
}

/// Nothing if it is not there, not a file, or put there by another user.
fn own_file(path: &Path) -> Vec<u8> {
    let read = || {
        let f = std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK) // it could be a pipe
            .open(path)?;
        let m = f.metadata()?;
        let mut all = vec![];
        // SAFETY: cannot fail.
        if m.is_file() && m.uid() == unsafe { libc::geteuid() } {
            f.take(1 << 20).read_to_end(&mut all)?;
        }
        std::io::Result::Ok(all)
    };
    read().unwrap_or_default()
}

const COOKIE: &[u8] = b"MIT-MAGIC-COOKIE-1";

/// The passwords for display `n` of this computer in an X authority file. There
/// can be several, as this computer may have had another name.
fn cookies(file: &[u8], n: u32) -> Vec<Vec<u8>> {
    fn number(b: &mut &[u8]) -> Option<u16> {
        let (n, rest) = b.split_first_chunk()?;
        *b = rest;
        Some(u16::from_be_bytes(*n))
    }
    fn part<'a>(b: &mut &'a [u8]) -> Option<&'a [u8]> {
        let size = number(b)?;
        let (part, rest) = b.split_at_checked(size.into())?;
        *b = rest;
        Some(part)
    }
    let mut rest = file;
    let mut entry = || {
        let family = number(&mut rest)?;
        let [_host, display, kind, secret] = [(); 4].map(|()| part(&mut rest));
        Some((family, display?, kind?, secret?))
    };
    let n = n.to_string();
    std::iter::from_fn(&mut entry)
        // This computer, or any.
        .filter(|(family, ..)| matches!(family, 256 | 65535))
        .filter(|(_, d, kind, _)| (d.is_empty() || *d == n.as_bytes()) && *kind == COOKIE)
        .map(|(.., secret)| secret.to_vec())
        .collect()
}

/// Whether a Wayland desktop is running. It offers an X display too, but one
/// that shows nothing.
fn wayland_running() -> bool {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return false;
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let name = e.file_name();
            name.to_string_lossy().starts_with("wayland-")
                && std::os::unix::net::UnixStream::connect(e.path()).is_ok()
        })
}

fn connect() -> Result<(RustConnection, Window)> {
    // Looked up each time: a service can start long before anybody logs in.
    let given = std::env::var("DISPLAY").ok();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
        || (given.is_none() && wayland_running());
    if wayland {
        return Err(fail(
            "NO_DESKTOP",
            "this computer uses a Wayland desktop, which llmrc cannot show yet. Commands, files and ports still work. For the desktop, log in with an X11 (Xorg) session",
        ));
    }
    let Some(d) = given else {
        return find(Path::new(SOCKETS), &authorities());
    };
    let (c, n) = RustConnection::connect(Some(&d)).map_err(cannot_open)?;
    let root = c.setup().roots[n].root;
    Ok((c, root))
}

fn cannot_open(e: impl std::fmt::Display) -> anyhow::Error {
    fail("NO_DESKTOP", format!("cannot open the desktop: {e}"))
}

/// The first display in this folder that lets us in.
fn find(dir: &Path, authorities: &[PathBuf]) -> Result<(RustConnection, Window)> {
    let mut why = fail(
        "NO_DESKTOP",
        "this computer has no desktop running. Commands, files and ports still work",
    );
    let files: Vec<_> = authorities.iter().map(|f| own_file(f)).collect();
    for n in displays(dir) {
        // One of them may belong to the login screen, which lets nobody else in.
        let known = files.iter().flat_map(|f| cookies(f, n));
        let mut ways: Vec<_> = known.map(|c| (COOKIE.to_vec(), c)).collect();
        ways.push((vec![], vec![]));
        for (kind, secret) in ways {
            let Some(s) = dial(dir, n) else { break };
            let (s, _) = DefaultStream::from_unix_stream(s)?;
            match RustConnection::connect_to_stream_with_auth_info(s, 0, kind, secret) {
                Ok(c) => {
                    let root = c.setup().roots[0].root;
                    return Ok((c, root));
                }
                Err(e) => why = cannot_open(e),
            }
        }
    }
    Err(why)
}

pub struct Screen {
    c: RustConnection,
    root: Window,
    cursor: bool,
}

impl Screen {
    pub fn open() -> Result<Self> {
        let (c, root) = connect()?;
        let cursor = c
            .xfixes_query_version(5, 0)
            .is_ok_and(|v| v.reply().is_ok());
        Ok(Self { c, root, cursor })
    }

    /// The screen without the mouse pointer.
    pub fn capture(&mut self) -> Result<Frame> {
        // Asked every time, because the resolution can change.
        let g = self.c.get_geometry(self.root)?.reply()?;
        let img = self
            .c
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                0,
                0,
                g.width,
                g.height,
                !0,
            )?
            .reply()
            .map_err(|e| fail("NO_DESKTOP", format!("cannot read the screen: {e}")))?;
        let (width, height) = (g.width as usize, g.height as usize);
        if img.data.len() != width * height * 4 {
            return Err(fail(
                "NO_DESKTOP",
                "this desktop does not use 24-bit colour",
            ));
        }
        Ok(Frame {
            width,
            height,
            data: img.data,
            bgr: true,
        })
    }

    /// A desktop that cannot be seen stays like that.
    pub fn again(&self) -> Again {
        Again::No
    }

    pub fn note(&self) -> Option<String> {
        None
    }

    pub fn draw_pointer(&self, f: &mut Frame) -> Result<()> {
        if !self.cursor {
            return Ok(());
        }
        let Ok(cur) = self.c.xfixes_get_cursor_image()?.reply() else {
            return Ok(()); // some displays have no cursor
        };
        let (left, top) = (
            i32::from(cur.x) - i32::from(cur.xhot),
            i32::from(cur.y) - i32::from(cur.yhot),
        );
        for (i, px) in cur.cursor_image.iter().enumerate() {
            let x = left + (i % cur.width as usize) as i32;
            let y = top + (i / cur.width as usize) as i32;
            if x < 0 || y < 0 || x >= f.width as i32 || y >= f.height as i32 {
                continue;
            }
            let at = (y as usize * f.width + x as usize) * 4;
            let [b, g, r, a] = px.to_le_bytes();
            for (dst, src) in f.data[at..at + 3].iter_mut().zip([b, g, r]) {
                // Colours already include their transparency.
                let under = u32::from(*dst) * (255 - u32::from(a)) / 255;
                *dst = (u32::from(src) + under).min(255) as u8;
            }
        }
        Ok(())
    }
}

pub struct Input {
    c: RustConnection,
    root: Window,
    /// First key code, codes per key, and the symbols on each key.
    first: u8,
    per: usize,
    syms: Vec<u32>,
    shift: u8,
    /// An unused key borrowed to type characters the layout lacks.
    spare: u8,
    borrowed: Option<u32>,
    /// Whether the display lets us switch Caps Lock off and on.
    xkb: bool,
}

impl Input {
    pub fn open() -> Result<Self> {
        let (c, root) = connect()?;
        let no = |why: &str| fail("NO_DESKTOP", why);
        // Fails at once if the display lacks it altogether.
        c.xtest_get_version(2, 2)
            .ok()
            .and_then(|v| v.reply().ok())
            .ok_or_else(|| no("this desktop does not allow remote control (no XTEST)"))?;
        let xkb = c
            .xkb_use_extension(1, 0)
            .ok()
            .and_then(|v| v.reply().ok())
            .is_some_and(|v| v.supported);
        let first = c.setup().min_keycode;
        let count = c.setup().max_keycode - first + 1;
        let map = c.get_keyboard_mapping(first, count)?.reply()?;
        let per = map.keysyms_per_keycode as usize;
        let syms = map.keysyms;
        let find = |want: u32| {
            syms.chunks(per)
                .position(|k| k.first() == Some(&want))
                .map(|i| first + i as u8)
        };
        let shift = find(0xffe1).ok_or_else(|| no("the keyboard layout has no Shift key"))?;
        let spare = syms
            .chunks(per)
            .rposition(|k| k.iter().all(|s| *s == 0))
            .map(|i| first + i as u8)
            .ok_or_else(|| no("the keyboard layout has no free key"))?;
        Ok(Self {
            c,
            root,
            first,
            per,
            syms,
            shift,
            spare,
            borrowed: None,
            xkb,
        })
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.c
            .xtest_fake_input(kind, detail, CURRENT_TIME, self.root, x, y, 0)?
            .check()?;
        Ok(())
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        // Asked every time, because the resolution can change.
        let g = self.c.get_geometry(self.root)?.reply()?;
        let at = |v: f64, size: u16| ((v * f64::from(size)) as u16).min(size - 1) as i16;
        self.fake(MOTION_NOTIFY_EVENT, 0, at(x, g.width), at(y, g.height))
    }

    pub fn button(&mut self, b: Button, down: bool) -> Result<()> {
        let n = match b {
            Button::Left => 1,
            Button::Middle => 2,
            Button::Right => 3,
        };
        self.fake(
            if down {
                BUTTON_PRESS_EVENT
            } else {
                BUTTON_RELEASE_EVENT
            },
            n,
            0,
            0,
        )
    }

    pub fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        for (n, back, fwd) in [(dy, 4, 5), (dx, 6, 7)] {
            for _ in 0..n.abs() {
                let b = if n < 0 { back } else { fwd };
                self.fake(BUTTON_PRESS_EVENT, b, 0, 0)?;
                self.fake(BUTTON_RELEASE_EVENT, b, 0, 0)?;
            }
        }
        Ok(())
    }

    /// The key holding this symbol and whether it needs Shift.
    fn lookup(&self, sym: u32) -> Option<(u8, bool)> {
        [0, 1].into_iter().find_map(|level| {
            self.syms
                .chunks(self.per)
                .position(|k| k.get(level) == Some(&sym))
                .map(|i| (self.first + i as u8, level == 1))
        })
    }

    fn code_for(&mut self, sym: u32) -> Result<(u8, bool)> {
        if let Some(k) = self.lookup(sym) {
            return Ok(k);
        }
        if self.borrowed != Some(sym) {
            self.c
                .change_keyboard_mapping(1, self.spare, 2, &[sym, sym])?
                .check()?;
            self.c.sync()?;
            // Programs need a moment to notice the new key.
            std::thread::sleep(Duration::from_millis(60));
            self.borrowed = Some(sym);
        }
        Ok((self.spare, false))
    }

    /// Caps Lock would turn "a" into "A", so it is off while this runs.
    fn without_caps(&mut self, f: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let board = ID::USE_CORE_KBD.into();
        let on = self.xkb
            && self
                .c
                .xkb_get_state(board)?
                .reply()?
                .locked_mods
                .contains(ModMask::LOCK);
        if !on {
            return f(self);
        }
        self.caps(false)?;
        let done = f(self);
        // Also after a failure.
        done.and(self.caps(true))
    }

    fn caps(&self, on: bool) -> Result<()> {
        let (lock, none) = (ModMask::LOCK, ModMask::default());
        self.c
            .xkb_latch_lock_state(
                ID::USE_CORE_KBD.into(),
                lock,
                if on { lock } else { none },
                false,
                Group::M1,
                none,
                false,
                0,
            )?
            .check()?;
        Ok(())
    }

    pub fn key(&mut self, k: Key, down: bool) -> Result<()> {
        // With Shift held, Caps Lock is what makes a small letter, and the
        // caller asks for one only if they have it on too.
        if let Key::Char(c) = k
            && down
            && (c.is_uppercase() || !self.shift_held()?)
        {
            return self.without_caps(|i| i.press(k, down));
        }
        self.press(k, down)
    }

    fn press(&mut self, k: Key, down: bool) -> Result<()> {
        let sym = match k {
            Key::Char(c) => char_sym(c),
            Key::Named(n) => named_sym(n),
        };
        let (code, shift) = self.code_for(sym)?;
        // If Shift is needed the caller is holding it, except for a lone
        // symbol such as "?", where we add it around the press.
        let add = shift && down && !self.shift_held()?;
        if add {
            self.fake(KEY_PRESS_EVENT, self.shift, 0, 0)?;
        }
        self.fake(
            if down {
                KEY_PRESS_EVENT
            } else {
                KEY_RELEASE_EVENT
            },
            code,
            0,
            0,
        )?;
        if add {
            self.fake(KEY_RELEASE_EVENT, self.shift, 0, 0)?;
        }
        Ok(())
    }

    fn shift_held(&self) -> Result<bool> {
        let keys = self.c.query_keymap()?.reply()?.keys;
        Ok(keys[self.shift as usize / 8] & (1 << (self.shift % 8)) != 0)
    }

    pub fn text(&mut self, t: &str) -> Result<()> {
        self.without_caps(|i| i.type_out(t))
    }

    fn type_out(&mut self, t: &str) -> Result<()> {
        for c in t.chars() {
            let k = match c {
                '\n' | '\r' => Key::Named(Named::Enter),
                '\t' => Key::Named(Named::Tab),
                c => Key::Char(c),
            };
            self.press(k, true)?;
            self.press(k, false)?;
            std::thread::sleep(Duration::from_millis(if self.borrowed.is_some() {
                12
            } else {
                3
            }));
        }
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        if self.borrowed.is_some() {
            // Let the last character land before giving the key back.
            std::thread::sleep(Duration::from_millis(100));
            let _ = self.c.change_keyboard_mapping(1, self.spare, 2, &[0, 0]);
            let _ = self.c.sync();
        }
    }
}

fn char_sym(c: char) -> u32 {
    match c as u32 {
        n @ (0x20..=0x7e | 0xa0..=0xff) => n,
        n => 0x0100_0000 | n,
    }
}

fn named_sym(n: Named) -> u32 {
    match n {
        Named::Enter => 0xff0d,
        Named::Tab => 0xff09,
        Named::Escape => 0xff1b,
        Named::Space => 0x20,
        Named::Backspace => 0xff08,
        Named::Delete => 0xffff,
        Named::Insert => 0xff63,
        Named::Home => 0xff50,
        Named::End => 0xff57,
        Named::PageUp => 0xff55,
        Named::PageDown => 0xff56,
        Named::Up => 0xff52,
        Named::Down => 0xff54,
        Named::Left => 0xff51,
        Named::Right => 0xff53,
        Named::Ctrl => 0xffe3,
        Named::Alt => 0xffe9,
        Named::Shift => 0xffe1,
        Named::Meta => 0xffeb,
        Named::CapsLock => 0xffe5,
        Named::Menu => 0xff67,
        Named::PrintScreen => 0xff61,
        Named::Pause => 0xff13,
        Named::VolumeUp => 0x1008_ff13,
        Named::VolumeDown => 0x1008_ff11,
        Named::Mute => 0x1008_ff12,
        Named::PlayPause => 0x1008_ff14,
        Named::NextTrack => 0x1008_ff17,
        Named::PreviousTrack => 0x1008_ff16,
        Named::F(n) => 0xffbd + u32::from(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("llmrc-x-{}", crate::random_id()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn entry(family: u16, display: &str, secret: &[u8]) -> Vec<u8> {
        let mut out = family.to_be_bytes().to_vec();
        for part in [b"some-host", display.as_bytes(), COOKIE, secret] {
            out.extend((part.len() as u16).to_be_bytes());
            out.extend(part);
        }
        out
    }

    #[test]
    fn only_a_display_that_runs_and_is_ours_is_used() {
        let f = Folder::new();
        assert!(displays(&f.0).is_empty() && displays(&f.0.join("no")).is_empty());
        let on = |n: u32| UnixListener::bind(f.0.join(format!("X{n}"))).unwrap();
        let _live = (on(12), on(5));
        drop(on(3)); // leaves its file behind
        std::fs::write(f.0.join("X4"), "").unwrap();
        std::fs::write(f.0.join("other"), "").unwrap();
        assert_eq!(displays(&f.0), [3, 4, 5, 12]);
        // A program that another test starts right now has a copy of it, until
        // it runs.
        let start = std::time::Instant::now();
        while dial(&f.0, 3).is_some() && start.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let open = [3, 4, 5, 12].map(|n| dial(&f.0, n).is_some());
        assert_eq!(open, [false, false, true, true]);
    }

    /// Tests cannot be another user, but they can see who the other end is.
    #[test]
    fn the_user_behind_a_display_is_known() {
        let f = Folder::new();
        let _l = UnixListener::bind(f.0.join("X1")).unwrap();
        let me = std::fs::metadata(&f.0).unwrap().uid();
        let s = dial_any(&f.0.join("X1")).unwrap();
        assert_eq!(owner(&s).unwrap(), me);
        assert!(is_trusted(&s, me));
        assert!(!is_trusted(&s, me + 1) || me == 0);
    }

    #[test]
    fn passwords_are_read_from_an_authority_file() {
        let all = [
            entry(256, "1", b"one"),
            entry(0, "1", b"over the network"),
            entry(65535, "", b"any"),
            entry(256, "11", b"eleven"),
            entry(256, "1", b"older"),
        ]
        .concat();
        assert_eq!(cookies(&all, 1), [&b"one"[..], b"any", b"older"]);
        assert_eq!(cookies(&all, 2), [b"any"]);
        for cut in 0..all.len() {
            cookies(&all[..cut], 1); // must not crash
        }
    }

    /// As for a service that was there before anybody logged in.
    #[test]
    #[ignore = "needs Xvfb; run with --include-ignored"]
    fn a_desktop_that_starts_later_is_found() {
        use std::{io::BufRead, process::*};
        struct Stop(Child);
        impl Drop for Stop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let f = Folder::new();
        let (sockets, pass) = (f.0.join("x"), f.0.join("pass"));
        std::fs::create_dir(&sockets).unwrap();
        let none: [PathBuf; 0] = [];
        let why = |r: Result<_>| {
            r.map(|_: (RustConnection, Window)| ())
                .unwrap_err()
                .to_string()
        };
        assert!(why(find(&sockets, &none)).contains("no desktop running"));

        std::fs::write(&pass, entry(65535, "", b"0123456789abcdef")).unwrap();
        let mut x = Command::new("Xvfb");
        x.args(["-displayfd", "1", "-screen", "0", "1000x700x24", "-auth"])
            .arg(&pass)
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut x = Stop(x.spawn().expect("Xvfb"));
        let mut n = String::new();
        std::io::BufReader::new(x.0.stdout.as_mut().unwrap())
            .read_line(&mut n)
            .unwrap();
        let name = format!("X{}", n.trim());
        std::os::unix::fs::symlink(Path::new(SOCKETS).join(&name), sockets.join(&name)).unwrap();
        assert!(why(find(&sockets, &none)).contains("cannot open the desktop"));
        let old = f.0.join("old");
        std::fs::write(&old, entry(256, "", b"fedcba9876543210")).unwrap();
        let (c, root) = find(&sockets, &[f.0.join("missing"), old, pass]).unwrap();
        let size = c.get_geometry(root).unwrap().reply().unwrap();
        assert_eq!((size.width, size.height), (1000, 700));
    }
}
