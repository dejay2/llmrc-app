//! Windows and macOS, through the `xcap` and `enigo` crates.

use anyhow::Result;
use enigo::{Axis, Coordinate, Direction, Enigo, Keyboard, Mouse, Settings};
use xcap::Monitor;

#[cfg(not(windows))]
use super::Again;
use super::{Frame, Key, Named};
use crate::proto::{Button, fail};

#[cfg(windows)]
pub fn prepare() {
    // Without this Windows reports scaled sizes and clicks land in the wrong
    // place on high-resolution screens.
    if enigo::set_dpi_awareness().is_err() {
        eprintln!("note: could not switch to true pixel sizes; clicks may be slightly off");
    }
}

/// Only Linux has more than one desktop to choose from.
pub fn display_env() -> [(&'static str, String); 0] {
    []
}

fn hint(e: impl std::fmt::Display) -> anyhow::Error {
    let help = if cfg!(target_os = "macos") {
        ". On this Mac, open System Settings > Privacy & Security and allow llmrc under both Screen Recording and Accessibility, then restart llmrc"
    } else {
        ". The screen may have just been locked, or show a permission prompt, which llmrc cannot use"
    };
    fail("NO_DESKTOP", format!("{e}{help}"))
}

pub struct Screen(Monitor);

impl Screen {
    pub fn open() -> Result<Self> {
        let all = Monitor::all().map_err(hint)?;
        let main = all
            .into_iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .ok_or_else(|| hint("no main screen found"))?;
        Ok(Self(main))
    }

    /// The screen without the mouse pointer, which both systems leave out.
    pub fn capture(&mut self) -> Result<Frame> {
        let img = self.0.capture_image().map_err(hint)?;
        Ok(Frame {
            width: img.width() as usize,
            height: img.height() as usize,
            data: img.into_raw(),
            bgr: false,
        })
    }

    /// A desktop that cannot be seen stays like that.
    #[cfg(not(windows))]
    pub fn again(&self) -> Again {
        Again::No
    }

    #[cfg(not(windows))]
    pub fn note(&self) -> Option<String> {
        None
    }

    #[cfg(not(windows))]
    pub fn draw_pointer(&self, _: &mut Frame) -> Result<()> {
        Ok(())
    }
}

pub struct Input {
    e: Enigo,
}

fn way(down: bool) -> Direction {
    if down {
        Direction::Press
    } else {
        Direction::Release
    }
}

impl Input {
    pub fn open() -> Result<Self> {
        let e = Enigo::new(&Settings::default()).map_err(hint)?;
        Ok(Self { e })
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let at = |v: f64, size: i32| ((v * f64::from(size)) as i32).min(size - 1);
        // Asked every time, because the resolution can change.
        let (w, h) = self.e.main_display().map_err(hint)?;
        let (x, y) = (at(x, w), at(y, h));
        self.e.move_mouse(x, y, Coordinate::Abs).map_err(hint)
    }

    pub fn button(&mut self, b: Button, down: bool) -> Result<()> {
        let b = match b {
            Button::Left => enigo::Button::Left,
            Button::Right => enigo::Button::Right,
            Button::Middle => enigo::Button::Middle,
        };
        self.e.button(b, way(down)).map_err(hint)
    }

    pub fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dy != 0 {
            self.e.scroll(dy, Axis::Vertical).map_err(hint)?;
        }
        if dx != 0 {
            self.e.scroll(dx, Axis::Horizontal).map_err(hint)?;
        }
        Ok(())
    }

    pub fn text(&mut self, t: &str) -> Result<()> {
        // Line breaks and tabs must be real key presses to work in every app.
        for (i, line) in t.split('\n').enumerate() {
            if i > 0 {
                self.press(enigo::Key::Return)?;
            }
            for (j, part) in line.split('\t').enumerate() {
                if j > 0 {
                    self.press(enigo::Key::Tab)?;
                }
                if !part.is_empty() {
                    self.e.text(part).map_err(hint)?;
                }
            }
        }
        Ok(())
    }

    fn press(&mut self, k: enigo::Key) -> Result<()> {
        self.e.key(k, Direction::Click).map_err(hint)
    }

    pub fn key(&mut self, k: Key, down: bool) -> Result<()> {
        let k = match k {
            Key::Char(c) => enigo::Key::Unicode(c),
            Key::Named(n) => named(n)?,
        };
        self.e.key(k, way(down)).map_err(hint)
    }
}

#[cfg(not(windows))]
fn not_on_a_mac(key: &str) -> anyhow::Error {
    fail("BAD_KEY", format!("a Mac has no {key} key"))
}

fn named(n: Named) -> Result<enigo::Key> {
    use enigo::Key as E;
    Ok(match n {
        Named::Enter => E::Return,
        Named::Tab => E::Tab,
        Named::Escape => E::Escape,
        Named::Space => E::Space,
        Named::Backspace => E::Backspace,
        Named::Delete => E::Delete,
        #[cfg(windows)]
        Named::Insert => E::Insert,
        #[cfg(not(windows))]
        Named::Insert => return Err(not_on_a_mac("Insert")),
        Named::Home => E::Home,
        Named::End => E::End,
        Named::PageUp => E::PageUp,
        Named::PageDown => E::PageDown,
        Named::Up => E::UpArrow,
        Named::Down => E::DownArrow,
        Named::Left => E::LeftArrow,
        Named::Right => E::RightArrow,
        Named::Ctrl => E::Control,
        Named::Alt => E::Alt,
        Named::Shift => E::Shift,
        Named::Meta => E::Meta,
        Named::CapsLock => E::CapsLock,
        #[cfg(windows)]
        Named::Menu => E::Apps,
        #[cfg(not(windows))]
        Named::Menu => return Err(not_on_a_mac("Menu")),
        #[cfg(windows)]
        Named::PrintScreen => E::PrintScr,
        #[cfg(not(windows))]
        Named::PrintScreen => return Err(not_on_a_mac("Print Screen")),
        #[cfg(windows)]
        Named::Pause => E::Pause,
        #[cfg(not(windows))]
        Named::Pause => return Err(not_on_a_mac("Pause")),
        Named::VolumeUp => E::VolumeUp,
        Named::VolumeDown => E::VolumeDown,
        Named::Mute => E::VolumeMute,
        Named::PlayPause => E::MediaPlayPause,
        Named::NextTrack => E::MediaNextTrack,
        Named::PreviousTrack => E::MediaPrevTrack,
        Named::F(n) => {
            const F: &[E] = &[
                E::F1,
                E::F2,
                E::F3,
                E::F4,
                E::F5,
                E::F6,
                E::F7,
                E::F8,
                E::F9,
                E::F10,
                E::F11,
                E::F12,
                E::F13,
                E::F14,
                E::F15,
                E::F16,
                E::F17,
                E::F18,
                E::F19,
                E::F20,
                #[cfg(windows)]
                E::F21,
                #[cfg(windows)]
                E::F22,
                #[cfg(windows)]
                E::F23,
                #[cfg(windows)]
                E::F24,
            ];
            *F.get(usize::from(n) - 1)
                .ok_or_else(|| fail("BAD_KEY", format!("this computer has no F{n} key")))?
        }
    })
}
