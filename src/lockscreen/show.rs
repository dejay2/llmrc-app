//! The part that sees and uses the lock screen, as the system, in the session on
//! the computer's own screen. It serves one connection and then ends.
//!
//! Before every picture and every single key press it makes sure that this is
//! still the lock screen. What can happen between that and the act itself:
//!
//! - It is unlocked. Then Windows refuses the act: this thread belongs to the
//!   desktop called Winlogon, and can reach no other one.
//! - A permission prompt comes up, on that same desktop. But its program must
//!   have started before it can show anything, and then it was seen.
//!
//! What somebody else types there must stay unseen too. Windows shows it while
//! the mouse is down on the eye in the password field, or Alt+F8 is. So there is
//! no picture while anything is down, whoever pressed it, nor just after.

use std::{
    fs::File,
    io::{Read, Write},
    mem::zeroed,
    os::windows::io::FromRawHandle,
    ptr::null_mut,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, GENERIC_ALL, GetLastError, SetLastError},
    Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
        CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC,
        SRCCOPY, SelectObject,
    },
    System::{
        Console::{GetStdHandle, STD_INPUT_HANDLE},
        Power::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED, SetThreadExecutionState},
        StationsAndDesktops::{
            CloseDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop,
            UOI_NAME,
        },
        SystemInformation::GetTickCount,
    },
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyboardLayout, GetLastInputInfo, INPUT, INPUT_0, INPUT_KEYBOARD,
            INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
            LASTINPUTINFO, MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
            MOUSEINPUT, MapVirtualKeyExW, SendInput, VkKeyScanExW,
        },
        WindowsAndMessaging::{
            GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXSCREEN,
            SM_CYSCREEN,
        },
    },
};

use super::{
    facts,
    rule::No,
    wire::{ASK, Ask, VERSION, picture_size, vk},
};
use crate::{admin::system, proto::Button};

/// Windows itself, as a user.
pub const SYSTEM: &str = "S-1-5-18";
const DESKTOP: &str = "Winlogon";
/// Nobody holds down more than this at once.
const MAX_HELD: usize = 32;
/// Windows takes a fraction of this for any picture or key.
const STUCK: Duration = Duration::from_secs(15);
/// Windows hides a password again within a few hundredths of a second after the
/// key or button is let go. In milliseconds.
const QUIET: u32 = 150;
/// How long to wait for such a moment.
const PATIENCE: Duration = Duration::from_secs(1);

pub fn run(user: &str) -> Result<()> {
    if system::user()? != SYSTEM {
        bail!("the lock screen helper starts this by itself");
    }
    let session = facts::our_session()?;
    // SAFETY: `serve` put the pipe there, for this program alone to use and
    // close. Nothing else here reads the standard input.
    let mut pipe = unsafe {
        let h = GetStdHandle(STD_INPUT_HANDLE);
        if h.is_null() {
            bail!("there is no line to llmrc");
        }
        File::from_raw_handle(h)
    };
    let busy = watch(session);
    let mut hands = Hands {
        user,
        session,
        desktop: null_mut(),
        held: vec![],
    };
    // Somebody is looking, so the screen should not go dark now. Windows forgets
    // this when the program ends.
    // SAFETY: only takes and returns flags.
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
    busy.stop();
    pipe.write_all(&[VERSION, 0])?;
    let mut ask = [0; ASK];
    // An error here means that they hung up.
    while pipe.read_exact(&mut ask).is_ok() {
        busy.start();
        let done = match Ask::read(&ask) {
            None => Err(No::BadRequest),
            Some(Ask::Look) => hands.look().map(Some),
            Some(what) => hands.act(what).map(|()| None),
        };
        busy.stop();
        let sent = match done {
            Err(no) => pipe.write_all(&[no as u8]),
            Ok(None) => pipe.write_all(&[0]),
            Ok(Some((w, h, data))) => {
                let head = [&[0][..], &w.to_be_bytes(), &h.to_be_bytes()].concat();
                pipe.write_all(&head).and_then(|()| pipe.write_all(&data))
            }
        };
        if sent.is_err() {
            break;
        }
    }
    busy.start();
    hands.let_go();
    Ok(())
}

/// When the work at hand began, or 0.
#[derive(Clone)]
struct Busy(Arc<AtomicU64>, Instant);

impl Busy {
    fn start(&self) {
        let now = self.1.elapsed().as_millis() as u64;
        self.0.store(now.max(1), Relaxed);
    }
    fn stop(&self) {
        self.0.store(0, Relaxed);
    }
}

/// Ends this program when another session comes on the screen, or when Windows
/// does not come back from something. The other side then connects afresh.
fn watch(session: u32) -> Busy {
    let busy = Busy(Arc::default(), Instant::now());
    busy.start();
    let b = busy.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(250));
            if facts::console() != Some(session) {
                std::process::exit(0);
            }
            let since = b.0.load(Relaxed);
            if since != 0 && b.1.elapsed() > Duration::from_millis(since) + STUCK {
                std::process::exit(1);
            }
        }
    });
    busy
}

/// Something that is held down, and how it was pressed.
#[derive(Clone, Copy, PartialEq)]
enum Held {
    Button(Button),
    Key(u16),
    Char(char, Press),
}

/// A character has a key of its own, or is sent as it is.
#[derive(Clone, Copy, PartialEq)]
enum Press {
    Key(u16),
    Text,
}

struct Hands<'a> {
    user: &'a str,
    session: u32,
    /// The one that this thread belongs to, once it was chosen here.
    desktop: HDESK,
    held: Vec<Held>,
}

impl Hands<'_> {
    /// Nothing may come between this and what it allows.
    fn check(&mut self) -> Result<(), No> {
        self.enter()?;
        facts::check(self.session, self.user)
    }

    /// Moves this thread to the desktop that has the screen and the keyboard
    /// now, if that is the one of the lock screen.
    fn enter(&mut self) -> Result<(), No> {
        // SAFETY: the sizes match, and every desktop is closed once: a refused
        // one here, and the one in use when the next takes its place.
        unsafe {
            let d = OpenInputDesktop(0, 0, GENERIC_ALL);
            if d.is_null() {
                return Err(No::NotShown);
            }
            let mut name = [0u16; 32];
            let size = size_of_val(&name) as u32;
            let p = name.as_mut_ptr().cast();
            let named = GetUserObjectInformationW(d, UOI_NAME, p, size, null_mut()) != 0
                && name.starts_with(&system::wide(DESKTOP));
            if !named || SetThreadDesktop(d) == 0 {
                CloseDesktop(d);
                return Err(No::NotShown);
            }
            if !self.desktop.is_null() {
                CloseDesktop(self.desktop);
            }
            self.desktop = d;
        }
        Ok(())
    }

    /// One single event.
    fn send(&mut self, event: INPUT) -> Result<(), No> {
        self.check()?;
        // SAFETY: one complete event, and its size. If the desktop was changed
        // just now, Windows drops it, and says so only in the last error.
        unsafe {
            SetLastError(0);
            let sent = SendInput(1, &event, size_of::<INPUT>() as i32);
            if sent != 1 || GetLastError() == ERROR_ACCESS_DENIED {
                return Err(No::NotDone);
            }
        }
        Ok(())
    }

    fn key(&mut self, key: u16, down: bool) -> Result<(), No> {
        // SAFETY: only looks up numbers.
        let scan = unsafe { MapVirtualKeyExW(key.into(), MAPVK_VK_TO_VSC, layout()) };
        // The arrows and their neighbours, which the number pad has too.
        let extended = matches!(key, vk::PAGE_UP..=vk::DOWN | vk::INSERT | vk::DELETE
            | vk::PRINT_SCREEN | vk::WIN | vk::MENU | vk::MUTE..=vk::PLAY_PAUSE);
        let flags = if extended { KEYEVENTF_EXTENDEDKEY } else { 0 };
        self.send(keyboard(key, scan as u16, flags, down))
    }

    /// As it is, whatever keyboard this computer has, and also with Caps Lock.
    fn text(&mut self, c: char, down: bool) -> Result<(), No> {
        for unit in c.encode_utf16(&mut [0; 2]) {
            self.send(keyboard(0, *unit, KEYEVENTF_UNICODE, down))?;
        }
        Ok(())
    }

    fn holds(&self, key: u16) -> bool {
        self.held.contains(&Held::Key(key))
    }

    /// With Ctrl, Alt or Windows it is part of a shortcut, which takes a key.
    fn how(&self, c: char) -> Press {
        if c == ' ' {
            // It also presses buttons.
            return Press::Key(vk::SPACE);
        }
        let shortcut = [vk::CTRL, vk::ALT, vk::WIN].iter().any(|k| self.holds(*k));
        let mut units = [0; 2];
        if let (true, [unit]) = (shortcut, &*c.encode_utf16(&mut units)) {
            // SAFETY: only looks up a number.
            let [needs, key] = unsafe { VkKeyScanExW(*unit, layout()) }.to_be_bytes();
            // Above 1 it is a character made with AltGr, or there is no such key.
            if needs <= 1 {
                return Press::Key(key.into());
            }
        }
        Press::Text
    }

    fn press(&mut self, what: Held, down: bool) -> Result<(), No> {
        if down && !self.held.contains(&what) && self.held.len() >= MAX_HELD {
            return Err(No::BadRequest);
        }
        match what {
            Held::Button(b) => {
                let (press, lift) = match b {
                    Button::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
                    Button::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                    Button::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                };
                self.send(mouse(if down { press } else { lift }, 0, 0, 0))?;
            }
            Held::Key(k) | Held::Char(_, Press::Key(k)) => self.key(k, down)?,
            Held::Char(c, Press::Text) => self.text(c, down)?,
        }
        self.held.retain(|h| *h != what);
        if down {
            self.held.push(what);
        }
        Ok(())
    }

    fn act(&mut self, what: Ask) -> Result<(), No> {
        match what {
            Ask::Look => unreachable!("handled by the caller"),
            Ask::Move { x, y } => {
                let how = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
                self.send(mouse(how, x.into(), y.into(), 0))
            }
            Ask::Button(b, down) => self.press(Held::Button(b), down),
            Ask::Scroll { dx, dy } => {
                // One notch of a wheel. Windows counts up as positive.
                let notches = |n: i8| i32::from(n) * 120;
                if dy != 0 {
                    self.send(mouse(MOUSEEVENTF_WHEEL, 0, 0, -notches(dy)))?;
                }
                if dx != 0 {
                    self.send(mouse(MOUSEEVENTF_HWHEEL, 0, 0, notches(dx)))?;
                }
                Ok(())
            }
            Ask::Key(k, down) => self.press(Held::Key(k), down),
            Ask::Char(c, true) => self.press(Held::Char(c, self.how(c)), true),
            Ask::Char(c, false) => {
                // As it was pressed, whatever is held besides it by now.
                let same = |h: &&Held| matches!(h, Held::Char(k, _) if *k == c);
                match self.held.iter().find(same) {
                    Some(h) => self.press(*h, false),
                    None => Ok(()),
                }
            }
            Ask::Type(c) => {
                self.text(c, true)?;
                self.text(c, false)
            }
        }
    }

    /// Only while this is still the lock screen. After that, the owner's own
    /// llmrc lets go in the session itself.
    fn let_go(&mut self) {
        for h in self.held.clone() {
            let _ = self.press(h, false);
        }
    }

    fn look(&mut self) -> Result<(u32, u32, Vec<u8>), No> {
        let start = Instant::now();
        loop {
            self.check()?;
            if let Some(since) = quiet() {
                let picture = capture()?;
                // Nobody gets to see what came up while it was taken.
                self.check()?;
                if quiet() == Some(since) {
                    return Ok(picture);
                }
            }
            if start.elapsed() > PATIENCE {
                return Err(No::Pressed);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// When the last thing happened with the keyboard or mouse of this session, if
/// that was a while ago and nothing is down. Also counts what other programs and
/// the person at the computer do. This thread must belong to the desktop that is
/// shown, or Windows says that nothing is down.
fn quiet() -> Option<u32> {
    let mut last = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: writes one number into `last`, whose size is given. The others only
    // return numbers.
    unsafe {
        if GetLastInputInfo(&mut last) == 0 {
            return None;
        }
        // Mouse buttons are among these.
        let down = (1..0xff).any(|k| GetAsyncKeyState(k) < 0);
        let age = GetTickCount().wrapping_sub(last.dwTime);
        (!down && age >= QUIET).then_some(last.dwTime)
    }
}

/// The keyboard that whoever gets the keys now works with.
fn layout() -> *mut core::ffi::c_void {
    // SAFETY: only asks. Without a window in front it is our own.
    unsafe { GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), null_mut())) }
}

fn keyboard(key: u16, scan: u16, flags: u32, down: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags | if down { 0 } else { KEYEVENTF_KEYUP },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse(flags: u32, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// The main screen, on the desktop that this thread belongs to. Windows gives
/// nothing if another one has taken its place.
fn capture() -> Result<(u32, u32, Vec<u8>), No> {
    // SAFETY: only asks for numbers.
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let len = picture_size(w as u32, h as u32).ok_or(No::Blank)?;
    let mut data = vec![0u8; len];
    // SAFETY: each thing that is made is let go of once, after its last use, and
    // letting go of nothing does nothing. `data` has room for what `about`
    // describes: 4 bytes for each pixel, which leaves no gaps between lines.
    let ok = unsafe {
        let screen = GetDC(null_mut());
        let copy = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, w, h);
        let mut ok = !screen.is_null() && !copy.is_null() && !bitmap.is_null();
        if ok {
            let old = SelectObject(copy, bitmap);
            ok = BitBlt(copy, 0, 0, w, h, screen, 0, 0, SRCCOPY | CAPTUREBLT) != 0;
            // It must not be in use while it is read.
            SelectObject(copy, old);
            let mut about: BITMAPINFO = zeroed();
            about.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // From the top down.
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            };
            let out = data.as_mut_ptr().cast();
            ok = ok && GetDIBits(copy, bitmap, 0, h as u32, out, &mut about, DIB_RGB_COLORS) == h;
        }
        DeleteObject(bitmap);
        DeleteDC(copy);
        ReleaseDC(null_mut(), screen);
        ok
    };
    if !ok {
        return Err(No::Blank);
    }
    Ok((w as u32, h as u32, data))
}
