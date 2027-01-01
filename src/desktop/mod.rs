//! Seeing and using the desktop. The parts that differ per system live in
//! `linux.rs` and `native.rs`; both offer the same `Screen` and `Input`.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(not(target_os = "linux"))]
mod native;
#[cfg(target_os = "macos")]
use native as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

pub mod video;

use std::time::{Duration, Instant};

use anyhow::Result;
use image::{DynamicImage, ImageFormat, RgbImage, codecs::jpeg::JpegEncoder, imageops};
pub use platform::display_env;
#[cfg(windows)]
pub use platform::prepare;
use platform::{Input, Screen};

use crate::proto::*;

pub struct Frame {
    pub width: usize,
    pub height: usize,
    /// Four bytes per pixel.
    pub data: Vec<u8>,
    /// Blue first (true) or red first (false).
    pub bgr: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Char(char),
    Named(Named),
}

macro_rules! named_keys {
    ($($key:ident: $($alias:literal)|+;)+) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Named { $($key,)+ F(u8) }
        fn named(s: &str) -> Option<Named> {
            match s { $($($alias)|+ => Some(Named::$key),)+ _ => None }
        }
    };
}

named_keys! {
    Enter: "enter" | "return";
    Tab: "tab";
    Escape: "esc" | "escape";
    Space: "space";
    Backspace: "backspace";
    Delete: "delete" | "del";
    Insert: "insert" | "ins";
    Home: "home";
    End: "end";
    PageUp: "pageup" | "pgup";
    PageDown: "pagedown" | "pgdn";
    Up: "up" | "arrowup";
    Down: "down" | "arrowdown";
    Left: "left" | "arrowleft";
    Right: "right" | "arrowright";
    Ctrl: "ctrl" | "control";
    Alt: "alt" | "option";
    Shift: "shift";
    Meta: "meta" | "win" | "cmd" | "super" | "command" | "os";
    CapsLock: "capslock";
    Menu: "menu" | "contextmenu";
    PrintScreen: "printscreen" | "prtsc";
    Pause: "pause";
    VolumeUp: "volumeup" | "audiovolumeup";
    VolumeDown: "volumedown" | "audiovolumedown";
    Mute: "mute" | "audiovolumemute";
    PlayPause: "playpause" | "mediaplaypause";
    NextTrack: "nexttrack" | "mediatracknext";
    PreviousTrack: "previoustrack" | "mediatrackprevious";
}

pub fn parse_key(s: &str) -> Result<Key> {
    let mut chars = s.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        match c {
            '\n' | '\r' => return Ok(Key::Named(Named::Enter)),
            '\t' => return Ok(Key::Named(Named::Tab)),
            // No keyboard has these.
            c if c.is_control() => {}
            c => return Ok(Key::Char(c)),
        }
    }
    let low = s.to_lowercase();
    if let Some(n) = named(&low) {
        return Ok(Key::Named(n));
    }
    if let Some(n) = low.strip_prefix('f').and_then(|n| n.parse().ok())
        && (1..=24).contains(&n)
    {
        return Ok(Key::Named(Named::F(n)));
    }
    // Does not repeat it: this ends up in the activity log, and it may be a
    // password that was meant for somewhere else.
    Err(fail(
        "BAD_KEY",
        "unknown key. Use one character or a name such as enter, tab, esc, up, pagedown, f5, ctrl, alt, shift, win. To type a text, use `type`",
    ))
}

/// "ctrl+shift+t" into its keys, in order. "ctrl++" means ctrl and plus.
pub fn parse_combo(s: &str) -> Result<Vec<Key>> {
    let (body, plus) = match s.strip_suffix("++") {
        Some(b) => (b, true),
        None if s == "+" => ("", true),
        None => (s, false),
    };
    let mut keys = body
        .split('+')
        .filter(|p| !(plus && p.is_empty()))
        .map(parse_key)
        .collect::<Result<Vec<_>>>()?;
    if plus {
        keys.push(Key::Char('+'));
    }
    // "Ctrl+C" means the C key, not a capital C with Shift.
    if keys.len() > 1 {
        for k in &mut keys {
            if let Key::Char(c) = k {
                *c = c.to_ascii_lowercase();
            }
        }
    }
    Ok(keys)
}

/// Uses the mouse and keyboard, and lets go of everything still held when
/// dropped, so a lost link cannot leave a key stuck down.
pub struct Hands {
    input: Input,
    keys: Vec<Key>,
    buttons: Vec<Button>,
}

const STEP: Duration = Duration::from_millis(12);

/// Asked between small steps. An error means stop now: access was removed,
/// the link closed or a person took over.
pub type Halt<'a> = &'a dyn Fn() -> Result<()>;

impl Hands {
    pub fn new() -> Result<Self> {
        Ok(Self {
            input: Input::open()?,
            keys: vec![],
            buttons: vec![],
        })
    }

    fn key(&mut self, k: Key, down: bool) -> Result<()> {
        if down && !self.keys.contains(&k) {
            self.keys.push(k);
        }
        self.input.key(k, down)?;
        // Only now: if letting go was refused, `release` tries again.
        if !down {
            self.keys.retain(|h| *h != k);
        }
        Ok(())
    }

    fn button(&mut self, b: Button, down: bool) -> Result<()> {
        if down && !self.buttons.contains(&b) {
            self.buttons.push(b);
        }
        self.input.button(b, down)?;
        if !down {
            self.buttons.retain(|h| *h != b);
        }
        Ok(())
    }

    fn go(&mut self, x: f64, y: f64) -> Result<()> {
        if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
            return Err(fail("OFF_SCREEN", "that position is outside the screen"));
        }
        self.input.move_to(x, y)
    }

    pub fn act(&mut self, e: &Event, halt: Halt) -> Result<()> {
        halt()?;
        match e {
            Event::Move { x, y } => self.go(*x, *y)?,
            Event::Click {
                x,
                y,
                button,
                count,
            } => {
                self.go(*x, *y)?;
                std::thread::sleep(STEP);
                for _ in 0..(*count).clamp(1, 3) {
                    self.button(*button, true)?;
                    std::thread::sleep(STEP);
                    self.button(*button, false)?;
                    std::thread::sleep(STEP * 3);
                }
            }
            Event::Drag { x, y, x2, y2 } => {
                self.go(*x, *y)?;
                std::thread::sleep(STEP);
                self.button(Button::Left, true)?;
                for i in 1..=20 {
                    std::thread::sleep(STEP);
                    let t = f64::from(i) / 20.0;
                    self.go(x + (x2 - x) * t, y + (y2 - y) * t)?;
                }
                std::thread::sleep(STEP * 4);
                self.button(Button::Left, false)?;
            }
            Event::Scroll { x, y, dx, dy } => {
                self.go(*x, *y)?;
                std::thread::sleep(STEP);
                self.input
                    .scroll((*dx).clamp(-100, 100), (*dy).clamp(-100, 100))?;
            }
            Event::Text(t) => {
                let all: Vec<char> = t.replace("\r\n", "\n").chars().collect();
                for some in all.chunks(40) {
                    halt()?;
                    self.input.text(&some.iter().collect::<String>())?;
                }
            }
            Event::Key(combo) => {
                let keys = parse_combo(combo)?;
                for k in &keys {
                    self.key(*k, true)?;
                    std::thread::sleep(STEP);
                }
                for k in keys.iter().rev() {
                    self.key(*k, false)?;
                }
                std::thread::sleep(STEP);
            }
            Event::KeyDown(k) => self.key(parse_key(k)?, true)?,
            Event::KeyUp(k) => self.key(parse_key(k)?, false)?,
            Event::ButtonDown(b) => self.button(*b, true)?,
            Event::ButtonUp(b) => self.button(*b, false)?,
            Event::Wait(ms) => {
                let end = Instant::now() + Duration::from_millis((*ms).min(30_000));
                while let Some(left) = end.checked_duration_since(Instant::now()) {
                    halt()?;
                    std::thread::sleep(left.min(Duration::from_millis(50)));
                }
            }
        }
        Ok(())
    }

    pub fn release(&mut self) {
        // Nothing useful can be done if letting go fails: the desktop is gone.
        for k in std::mem::take(&mut self.keys) {
            let _ = self.input.key(k, false);
        }
        for b in std::mem::take(&mut self.buttons) {
            let _ = self.input.button(b, false);
        }
    }
}

impl Drop for Hands {
    fn drop(&mut self) {
        self.release();
    }
}

/// How long to wait for a desktop that is changing, such as to the lock screen
/// or back.
const PATIENCE: Duration = Duration::from_secs(3);

/// Whether what just failed may work in a moment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only Windows changes desktops")
)]
pub enum Again {
    No,
    Soon,
    /// As soon as somebody lets go of a key or button. Until then the last
    /// picture is as good as any.
    LetGo,
}

/// How long to wait for a picture.
#[derive(Clone, Copy)]
struct Patience {
    soon: Duration,
    let_go: Duration,
}

/// For a single picture.
const ONCE: Patience = Patience {
    soon: PATIENCE,
    let_go: PATIENCE,
};

/// A picture. Waits a while if there is none just now, unless nobody wants it
/// any more.
fn look(screen: &mut Screen, most: Patience, wanted: &dyn Fn() -> bool) -> Result<Frame> {
    wait_for(
        || screen.capture().map_err(|e| (e, screen.again())),
        most,
        wanted,
    )
}

fn wait_for<T>(
    mut take: impl FnMut() -> Result<T, (anyhow::Error, Again)>,
    most: Patience,
    wanted: &dyn Fn() -> bool,
) -> Result<T> {
    let start = Instant::now();
    let mut soon = start;
    loop {
        let (why, again) = match take() {
            Ok(t) => return Ok(t),
            Err(e) => e,
        };
        let more = match again {
            Again::No => false,
            Again::Soon => soon.elapsed() < most.soon,
            Again::LetGo => {
                soon = Instant::now();
                start.elapsed() < most.let_go
            }
        };
        if !more || !wanted() {
            return Err(why);
        }
        std::thread::sleep(Duration::from_millis(match again {
            // That has waited already.
            Again::LetGo => 20,
            _ => 200,
        }));
    }
}

/// Do the actions, then take the picture. If an action fails, the error says
/// how many were done before it.
pub fn act(events: &[Event], shot: Option<&Shot>, halt: Halt) -> Result<(Acted, Vec<u8>)> {
    let mut screen = shot.map(|_| Screen::open()).transpose()?;
    let wanted = || halt().is_ok();
    let before = match &mut screen {
        Some(s) if !events.is_empty() => Some(look(s, ONCE, &wanted)?),
        _ => None,
    };
    if !events.is_empty() {
        let mut hands = Hands::new()?;
        for (i, e) in events.iter().enumerate() {
            hands.act(e, halt).map_err(|err| {
                let at = format!("stopped at action {} of {}", i + 1, events.len());
                let f = crate::host::outward(err);
                fail(&f.code, format!("{} ({at})", f.msg))
            })?;
        }
    }
    let mut out = (
        Acted {
            done: events.len(),
            shot: None,
        },
        vec![],
    );
    if let (Some(want), Some(screen)) = (shot, &mut screen) {
        let (mut frame, settled) = settle(screen, want.settle_ms, &wanted)?;
        // Compared without the pointer: moving it is no sign that a click did
        // anything.
        let changed = before.map(|b| b.data != frame.data);
        screen.draw_pointer(&mut frame)?;
        let (bytes, width, height) = picture(&frame, want)?;
        out.1 = bytes;
        out.0.shot = Some(ShotInfo {
            width,
            height,
            screen: (frame.width as u32, frame.height as u32),
            changed,
            settled,
        });
    }
    Ok(out)
}

/// Wait until two pictures in a row match, so menus and pages have opened.
fn settle(screen: &mut Screen, max_ms: u64, wanted: &dyn Fn() -> bool) -> Result<(Frame, bool)> {
    let end = Instant::now() + Duration::from_millis(max_ms.min(30_000));
    if max_ms > 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut last = look(screen, ONCE, wanted)?;
    if max_ms == 0 {
        return Ok((last, true));
    }
    loop {
        std::thread::sleep(Duration::from_millis(150));
        let next = look(screen, ONCE, wanted)?;
        if next.data == last.data {
            return Ok((next, true));
        }
        if Instant::now() >= end {
            return Ok((next, false));
        }
        last = next;
    }
}

fn picture(f: &Frame, want: &Shot) -> Result<(Vec<u8>, u32, u32)> {
    let [x, y, w, h] = want.region;
    if want.region.iter().any(|v| !(0.0..=1.0).contains(v)) || w <= 0.0 || h <= 0.0 {
        return Err(fail("OFF_SCREEN", "that region is outside the screen"));
    }
    let px = |v: f64, size: usize| ((v * size as f64).round() as usize).min(size);
    let (x0, y0) = (px(x, f.width), px(y, f.height));
    let (x1, y1) = (
        px((x + w).min(1.0), f.width),
        px((y + h).min(1.0), f.height),
    );
    if x1 <= x0 || y1 <= y0 {
        return Err(fail("OFF_SCREEN", "that region is too small"));
    }
    let mut rgb = Vec::with_capacity((x1 - x0) * (y1 - y0) * 3);
    for row in y0..y1 {
        let line = &f.data[(row * f.width + x0) * 4..(row * f.width + x1) * 4];
        for p in line.as_chunks::<4>().0 {
            rgb.extend(if f.bgr {
                [p[2], p[1], p[0]]
            } else {
                [p[0], p[1], p[2]]
            });
        }
    }
    let mut img = RgbImage::from_raw((x1 - x0) as u32, (y1 - y0) as u32, rgb)
        .ok_or_else(|| fail("INTERNAL", "picture size mismatch"))?;
    let max = want.max_width.clamp(64, 8192);
    if img.width() > max {
        let h = (u64::from(img.height()) * u64::from(max) / u64::from(img.width())).max(1) as u32;
        img = imageops::resize(&img, max, h, imageops::FilterType::Triangle);
    }
    let (w, h) = img.dimensions();
    let img = DynamicImage::ImageRgb8(img);
    let mut out = std::io::Cursor::new(vec![]);
    if want.jpeg {
        img.write_with_encoder(JpegEncoder::new_with_quality(&mut out, 85))?;
    } else {
        img.write_to(&mut out, ImageFormat::Png)?;
    }
    Ok((out.into_inner(), w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos() {
        use Key::*;
        assert_eq!(
            parse_combo("Ctrl+Shift+T").unwrap(),
            [
                Named(super::Named::Ctrl),
                Named(super::Named::Shift),
                Char('t')
            ]
        );
        assert_eq!(
            parse_combo("ctrl++").unwrap(),
            [Named(super::Named::Ctrl), Char('+')]
        );
        assert_eq!(parse_combo("+").unwrap(), [Char('+')]);
        assert_eq!(parse_combo("A").unwrap(), [Char('A')]);
        assert_eq!(parse_combo("f12").unwrap(), [Named(super::Named::F(12))]);
        assert_eq!(parse_combo("F24").unwrap(), [Named(super::Named::F(24))]);
        // As a browser calls it.
        assert_eq!(
            parse_combo("ContextMenu").unwrap(),
            [Named(super::Named::Menu)]
        );
        for (c, key) in [
            ("\n", super::Named::Enter),
            ("\r", super::Named::Enter),
            ("\t", super::Named::Tab),
        ] {
            assert_eq!(parse_combo(c).unwrap(), [Named(key)]);
        }
        for bad in [
            "",
            "ctrl+",
            "ctrl+nope",
            "f25",
            "f99",
            "\0",
            "\u{1b}",
            "\u{9f}",
        ] {
            let e = parse_combo(bad).unwrap_err().to_string();
            assert!(e.starts_with("BAD_KEY"), "{bad:?}: {e}");
        }
        // This message ends up in the activity log. It must stay short, and the
        // text may be a password that was meant for somewhere else.
        for s in ["hunter2", "ctrl+hunter2", &"hunter2".repeat(10_000)] {
            let e = parse_combo(s).unwrap_err().to_string();
            assert!(e.len() < 300 && !e.contains("hunter"), "{e}");
        }
    }

    #[test]
    fn a_held_key_is_waited_for_much_longer() {
        let most = Patience {
            soon: Duration::from_millis(250),
            let_go: Duration::MAX,
        };
        // Fails like this, and then works.
        let run = |fails: &[Again], most, wanted: &dyn Fn() -> bool| {
            let mut left = fails.iter();
            let take = || match left.next() {
                Some(a) => Err((anyhow::anyhow!("{a:?}"), *a)),
                None => Ok(()),
            };
            wait_for(take, most, wanted).map_err(|e| e.to_string())
        };
        let yes = || true;
        use Again::*;
        assert_eq!(run(&[Soon], most, &yes), Ok(()));
        assert_eq!(run(&[Soon; 9], most, &yes), Err("Soon".into()));
        assert_eq!(run(&[LetGo; 30], most, &yes), Ok(()));
        // What comes after a long wait gets its own time.
        let both = [&[LetGo; 30][..], &[Soon]].concat();
        assert_eq!(run(&both, most, &yes), Ok(()));
        let once = Patience {
            let_go: most.soon,
            ..most
        };
        assert_eq!(run(&[LetGo; 90], once, &yes), Err("LetGo".into()));
        assert_eq!(run(&[No], most, &yes), Err("No".into()));
        assert_eq!(run(&[LetGo], most, &|| false), Err("LetGo".into()));
    }

    #[test]
    fn crop_and_scale() {
        // Left half red, right half blue, in blue-first order.
        let mut data = vec![];
        for _ in 0..100 {
            for x in 0..200 {
                data.extend(if x < 100 {
                    [0, 0, 255, 0]
                } else {
                    [255, 0, 0, 0]
                });
            }
        }
        let f = Frame {
            width: 200,
            height: 100,
            data,
            bgr: true,
        };
        let shot = |region, max_width| Shot {
            max_width,
            region,
            jpeg: false,
            settle_ms: 0,
        };
        let (png, w, h) = picture(&f, &shot([0.5, 0.0, 0.5, 1.0], 64)).unwrap();
        assert_eq!((w, h), (64, 64));
        let img = image::load_from_memory(&png).unwrap().to_rgb8();
        assert!(img.pixels().all(|p| p.0 == [0, 0, 255]));
        for bad in [
            [0.0, 0.0, 0.0, 1.0],
            [-0.1, 0.0, 1.0, 1.0],
            [1.0, 1.0, 0.1, 0.1],
        ] {
            assert!(picture(&f, &shot(bad, 64)).is_err());
        }
    }
}
