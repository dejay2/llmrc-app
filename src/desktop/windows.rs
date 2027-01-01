//! Windows. By itself llmrc sees and uses only an unlocked desktop. While it is
//! locked, the helper of `llmrc lockscreen` does it, if the owner switched that
//! on. Which of the two is asked for again each time, as it can change at any
//! moment.

use std::time::{Duration, Instant};

use anyhow::Result;
pub use native::{display_env, prepare};
use windows_sys::{
    Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
    },
    w,
};

use super::{Again, Frame, Key, Named, PATIENCE, native};
use crate::{
    config,
    lockscreen::{
        client::{Line, Trouble},
        facts,
        rule::Seat,
        wire::{Ask, vk},
    },
    proto::{Button, fail},
};

const PROMPT: &str = "Windows is asking for a permission, or shows its screen for Ctrl+Alt+Del. llmrc cannot see or answer that";

enum Way<T> {
    Ours(T),
    Helper(Line),
}

/// Why it does not work now, and whether it may in a moment.
struct Not {
    why: anyhow::Error,
    again: Again,
}

fn not(why: impl std::fmt::Display, again: Again) -> Not {
    Not {
        why: fail("NO_DESKTOP", why.to_string()),
        again,
    }
}

/// By itself it may work again at once, as when the resolution changes.
fn ours(why: anyhow::Error) -> Not {
    Not {
        why,
        again: Again::Soon,
    }
}

fn helper(seat: Seat, t: Trouble) -> Not {
    let state = if seat == Seat::Away {
        "Remote Desktop was closed or somebody else uses the screen, and that locks this computer"
    } else {
        "this computer is locked"
    };
    match t {
        Trouble::Off => not(
            format!(
                "{state}. llmrc can show that too, if it is switched on there: unlock it, then run `llmrc lockscreen on`, or open llmrc and choose \"Also work when this PC is locked\""
            ),
            Again::No,
        ),
        Trouble::Passing(why) => not(format!("{state}, and {why}"), Again::Soon),
        Trouble::Pressed(why) => not(format!("{state}, and {why}"), Again::LetGo),
        Trouble::Lasting(why) => not(format!("{state}, and {why}"), Again::No),
    }
}

/// Changes to the way that works now, if it is not that one already.
fn choose<T>(now: &mut Option<Way<T>>, open: impl FnOnce() -> Result<T>) -> Result<Seat, Not> {
    let seat = facts::our_seat();
    let good = match (seat, &*now) {
        (Seat::Ours, Some(Way::Ours(_))) => true,
        (Seat::Locked | Seat::Away, Some(Way::Helper(l))) => l.is_open(),
        _ => false,
    };
    if !good {
        // The old one goes first: it may hold a place that is needed.
        *now = None;
        *now = Some(match seat {
            Seat::Ours => Way::Ours(open().map_err(ours)?),
            Seat::Prompt => return Err(not(PROMPT, Again::Soon)),
            Seat::Locked | Seat::Away => Way::Helper(Line::open().map_err(|t| helper(seat, t))?),
        });
    }
    Ok(seat)
}

pub struct Screen {
    way: Option<Way<native::Screen>>,
    again: Again,
}

impl Screen {
    /// Always works. What there is to see is looked for each time.
    pub fn open() -> Result<Self> {
        Ok(Self {
            way: None,
            again: Again::No,
        })
    }

    pub fn capture(&mut self) -> Result<Frame> {
        self.look().map_err(|n| {
            // A key that is down is no fault of the line.
            if n.again != Again::LetGo {
                self.way = None;
            }
            self.again = n.again;
            n.why
        })
    }

    fn look(&mut self) -> Result<Frame, Not> {
        let seat = choose(&mut self.way, native::Screen::open)?;
        match &mut self.way {
            Some(Way::Ours(s)) => s.capture().map_err(ours),
            Some(Way::Helper(l)) => {
                let p = l.look().map_err(|t| helper(seat, t))?;
                Ok(Frame {
                    width: p.width,
                    height: p.height,
                    data: p.data,
                    bgr: true,
                })
            }
            None => unreachable!("`choose` has just set it"),
        }
    }

    /// About the last failure.
    pub fn again(&self) -> Again {
        self.again
    }

    /// What somebody who watches should know about the last picture.
    pub fn note(&self) -> Option<String> {
        let Some(Way::Helper(_)) = self.way else {
            return None;
        };
        let mut note = format!("This is the lock screen of {}.", config::computer_name());
        if wants_ctrl_alt_del() {
            note += " It is set to ask for Ctrl+Alt+Del, which llmrc cannot press.";
        }
        Some(note)
    }

    pub fn draw_pointer(&self, _: &mut Frame) -> Result<()> {
        Ok(())
    }
}

/// The rule of a company goes before the setting on the computer itself.
/// Without either, a computer at home does not ask for that.
fn wants_ctrl_alt_del() -> bool {
    let off = |key| {
        let (mut off, mut size) = (0u32, size_of::<u32>() as u32);
        // SAFETY: both names are constant and end in a zero. Windows writes one
        // number, whose size is given.
        let found = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                w!("DisableCAD"),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut off).cast(),
                &mut size,
            )
        };
        (found == ERROR_SUCCESS).then_some(off)
    };
    off(w!(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"
    ))
    .or_else(|| off(w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon")))
        == Some(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Held {
    Key(Key),
    Button(Button),
}

pub struct Input {
    way: Option<Way<native::Input>>,
    held: Vec<Held>,
}

impl Input {
    /// Waits a while for a desktop that is changing. If that takes longer, each
    /// thing that is then tried says why it does not work, and the next may.
    pub fn open() -> Result<Self> {
        let mut i = Self {
            way: None,
            held: vec![],
        };
        let start = Instant::now();
        loop {
            match i.choose() {
                Err(n) if n.again == Again::No => return Err(n.why),
                Err(_) if start.elapsed() < PATIENCE => {
                    std::thread::sleep(Duration::from_millis(200));
                }
                _ => return Ok(i),
            }
        }
    }

    /// What is held down is let go where it was pressed, before anything is
    /// pressed elsewhere.
    fn choose(&mut self) -> Result<Seat, Not> {
        let same = match (facts::our_seat(), &self.way) {
            (Seat::Ours, Some(Way::Ours(_))) => true,
            (Seat::Locked | Seat::Away, Some(Way::Helper(l))) => l.is_open(),
            _ => false,
        };
        if same || self.held.is_empty() {
            return choose(&mut self.way, native::Input::open);
        }
        let held = std::mem::take(&mut self.held);
        let stuck = held
            .into_iter()
            .filter(|h| self.press(*h, false).is_err())
            .collect::<Vec<_>>();
        let seat = choose(&mut self.way, native::Input::open);
        // Too late there. But locking and unlocking stay in one session, where
        // the other way reaches the same keys. In another session, letting go of
        // what is not held does nothing.
        for h in stuck {
            if seat.is_err() || self.press(h, false).is_err() {
                self.held.push(h);
            }
        }
        seat
    }

    /// The way that was chosen before, whether or not it still works.
    fn press(&mut self, what: Held, down: bool) -> Result<()> {
        let ask = match what {
            Held::Key(Key::Char(c)) => Ask::Char(c, down),
            Held::Key(Key::Named(n)) => Ask::Key(number(n), down),
            Held::Button(b) => Ask::Button(b, down),
        };
        match &mut self.way {
            Some(Way::Helper(_)) if what == Held::Key(Key::Named(Named::F(8))) => Err(fail(
                "BAD_KEY",
                "the lock screen of Windows does not get F8 from llmrc: with Alt it shows a password",
            )),
            Some(Way::Ours(i)) => match what {
                Held::Key(k) => i.key(k, down),
                Held::Button(b) => i.button(b, down),
            },
            Some(Way::Helper(l)) => l.ask(ask).map_err(|t| helper(Seat::Locked, t).why),
            None => Err(not(PROMPT, Again::Soon).why),
        }
    }

    /// Chooses, and then does one of the two.
    fn with(
        &mut self,
        ours: impl FnOnce(&mut native::Input) -> Result<()>,
        theirs: impl FnOnce(&mut dyn FnMut(Ask) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        let seat = self.choose().map_err(|n| n.why)?;
        match &mut self.way {
            Some(Way::Ours(i)) => ours(i),
            Some(Way::Helper(l)) => theirs(&mut |a| l.ask(a).map_err(|t| helper(seat, t).why)),
            None => unreachable!("`choose` has just set it"),
        }
    }

    fn hold(&mut self, what: Held, down: bool) -> Result<()> {
        self.choose().map_err(|n| n.why)?;
        self.press(what, down)?;
        self.held.retain(|h| *h != what);
        if down {
            self.held.push(what);
        }
        Ok(())
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        let part = |v: f64| (v * 65535.0) as u16;
        self.with(
            |i| i.move_to(x, y),
            |ask| {
                ask(Ask::Move {
                    x: part(x),
                    y: part(y),
                })
            },
        )
    }

    pub fn button(&mut self, b: Button, down: bool) -> Result<()> {
        self.hold(Held::Button(b), down)
    }

    pub fn key(&mut self, k: Key, down: bool) -> Result<()> {
        self.hold(Held::Key(k), down)
    }

    pub fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        let few = |n: i32| n.clamp(-100, 100) as i8;
        self.with(
            |i| i.scroll(dx, dy),
            |ask| {
                ask(Ask::Scroll {
                    dx: few(dx),
                    dy: few(dy),
                })
            },
        )
    }

    pub fn text(&mut self, t: &str) -> Result<()> {
        self.with(
            |i| i.text(t),
            |ask| {
                for c in t.chars() {
                    let key = match c {
                        '\n' => vk::ENTER,
                        '\t' => vk::TAB,
                        // Nothing a keyboard can type.
                        c if c.is_control() => continue,
                        c => {
                            ask(Ask::Type(c))?;
                            continue;
                        }
                    };
                    ask(Ask::Key(key, true))?;
                    ask(Ask::Key(key, false))?;
                }
                Ok(())
            },
        )
    }
}

fn number(n: Named) -> u16 {
    match n {
        Named::Enter => vk::ENTER,
        Named::Tab => vk::TAB,
        Named::Escape => vk::ESCAPE,
        Named::Space => vk::SPACE,
        Named::Backspace => vk::BACKSPACE,
        Named::Delete => vk::DELETE,
        Named::Insert => vk::INSERT,
        Named::Home => vk::HOME,
        Named::End => vk::END,
        Named::PageUp => vk::PAGE_UP,
        Named::PageDown => vk::PAGE_DOWN,
        Named::Up => vk::UP,
        Named::Down => vk::DOWN,
        Named::Left => vk::LEFT,
        Named::Right => vk::RIGHT,
        Named::Ctrl => vk::CTRL,
        Named::Alt => vk::ALT,
        Named::Shift => vk::SHIFT,
        Named::Meta => vk::WIN,
        Named::CapsLock => vk::CAPS_LOCK,
        Named::Menu => vk::MENU,
        Named::PrintScreen => vk::PRINT_SCREEN,
        Named::Pause => vk::PAUSE,
        Named::VolumeUp => vk::VOLUME_UP,
        Named::VolumeDown => vk::VOLUME_DOWN,
        Named::Mute => vk::MUTE,
        Named::PlayPause => vk::PLAY_PAUSE,
        Named::NextTrack => vk::NEXT_TRACK,
        Named::PreviousTrack => vk::PREVIOUS_TRACK,
        Named::F(n) => vk::F1 + u16::from(n) - 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_with_a_name_reaches_the_lock_screen() {
        for name in [
            "enter",
            "tab",
            "esc",
            "space",
            "backspace",
            "delete",
            "insert",
            "home",
            "end",
            "pageup",
            "pagedown",
            "up",
            "down",
            "left",
            "right",
            "ctrl",
            "alt",
            "shift",
            "win",
            "capslock",
            "menu",
            "printscreen",
            "pause",
            "volumeup",
            "volumedown",
            "mute",
            "playpause",
            "nexttrack",
            "previoustrack",
            "f1",
            "f12",
            "f24",
        ] {
            let Key::Named(n) = super::super::parse_key(name).unwrap() else {
                panic!("{name}");
            };
            assert!(vk::is_known(number(n)), "{name}");
        }
    }
}
