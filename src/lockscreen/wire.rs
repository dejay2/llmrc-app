//! What goes over the line between the normal llmrc and the helper.
//!
//! The helper speaks first: its version, and 0 or why it refuses (see `No`).
//! After that each request is 6 bytes, and each answer one: 0 or why not. A
//! picture follows its answer: width and height in 4 bytes each, then 4 bytes
//! for each pixel, blue first.

use crate::proto::Button;

/// Goes up when the two sides would no longer understand each other: the
/// installed helper stays as it is when llmrc itself is updated. What the helper
/// says first must stay as it is, or the two could not even find that out.
pub const VERSION: u8 = 1;

pub const ASK: usize = 6;

/// Larger than any screen, and small enough to hold in memory.
const MAX_SIDE: u32 = 16384;
const MAX_PICTURE: u64 = 256 << 20;

/// The size of a picture in bytes, if it can be one.
pub fn picture_size(width: u32, height: u32) -> Option<usize> {
    let fits = |n| (1..=MAX_SIDE).contains(&n);
    if !fits(width) || !fits(height) {
        return None;
    }
    let size = u64::from(width) * u64::from(height) * 4;
    (size <= MAX_PICTURE).then_some(size as usize)
}

/// Windows' own numbers for the keys that have a name.
pub mod vk {
    pub const BACKSPACE: u16 = 0x08;
    pub const TAB: u16 = 0x09;
    pub const ENTER: u16 = 0x0d;
    pub const SHIFT: u16 = 0x10;
    pub const CTRL: u16 = 0x11;
    pub const ALT: u16 = 0x12;
    pub const PAUSE: u16 = 0x13;
    pub const CAPS_LOCK: u16 = 0x14;
    pub const ESCAPE: u16 = 0x1b;
    pub const SPACE: u16 = 0x20;
    pub const PAGE_UP: u16 = 0x21;
    pub const PAGE_DOWN: u16 = 0x22;
    pub const END: u16 = 0x23;
    pub const HOME: u16 = 0x24;
    pub const LEFT: u16 = 0x25;
    pub const UP: u16 = 0x26;
    pub const RIGHT: u16 = 0x27;
    pub const DOWN: u16 = 0x28;
    pub const PRINT_SCREEN: u16 = 0x2c;
    pub const INSERT: u16 = 0x2d;
    pub const DELETE: u16 = 0x2e;
    pub const WIN: u16 = 0x5b;
    pub const MENU: u16 = 0x5d;
    /// The first of 24.
    pub const F1: u16 = 0x70;
    /// With Alt it shows a password that was typed. It is of no other use on a
    /// lock screen, and to look whether Alt is down would leave a gap in which
    /// another connection presses it.
    pub const F8: u16 = F1 + 7;
    pub const MUTE: u16 = 0xad;
    pub const VOLUME_DOWN: u16 = 0xae;
    pub const VOLUME_UP: u16 = 0xaf;
    pub const NEXT_TRACK: u16 = 0xb0;
    pub const PREVIOUS_TRACK: u16 = 0xb1;
    pub const PLAY_PAUSE: u16 = 0xb3;

    pub fn is_known(k: u16) -> bool {
        matches!(
            k,
            BACKSPACE
                | TAB
                | ENTER
                | SHIFT..=CAPS_LOCK
                | ESCAPE
                | SPACE..=DOWN
                | PRINT_SCREEN..=DELETE
                | WIN
                | MENU
                | MUTE..=PREVIOUS_TRACK
                | PLAY_PAUSE
        ) || (k != F8 && (F1..F1 + 24).contains(&k))
    }
}

/// The only things that the helper can be asked to do.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Ask {
    Look,
    /// From 0 to 65535, from the left and top edge to the other one.
    Move {
        x: u16,
        y: u16,
    },
    Button(Button, bool),
    /// Steps to the right and down.
    Scroll {
        dx: i8,
        dy: i8,
    },
    /// One of `vk`.
    Key(u16, bool),
    /// The key for a character.
    Char(char, bool),
    /// One character of a text.
    Type(char),
}

impl Ask {
    pub fn write(self) -> [u8; ASK] {
        let two = |tag: u8, a: [u8; 2], b: [u8; 2]| [tag, 0, a[0], a[1], b[0], b[1]];
        let char = |tag: u8, down: bool, c: char| {
            let [a, b, c, d] = u32::from(c).to_be_bytes();
            [tag, u8::from(down), a, b, c, d]
        };
        match self {
            Ask::Look => two(b'l', [0; 2], [0; 2]),
            Ask::Move { x, y } => two(b'm', x.to_be_bytes(), y.to_be_bytes()),
            Ask::Button(b, down) => {
                let n = match b {
                    Button::Left => 0,
                    Button::Right => 1,
                    Button::Middle => 2,
                };
                [b'b', u8::from(down), n, 0, 0, 0]
            }
            Ask::Scroll { dx, dy } => [b's', 0, dx as u8, dy as u8, 0, 0],
            Ask::Key(k, down) => {
                let [a, b] = k.to_be_bytes();
                [b'k', u8::from(down), a, b, 0, 0]
            }
            Ask::Char(c, down) => char(b'c', down, c),
            Ask::Type(c) => char(b't', false, c),
        }
    }

    /// None for anything that `write` does not make.
    pub fn read(m: &[u8; ASK]) -> Option<Ask> {
        let down = match m[1] {
            0 => false,
            1 => true,
            _ => return None,
        };
        let [_, _, a, b, c, d] = *m;
        let (first, last) = (u16::from_be_bytes([a, b]), u16::from_be_bytes([c, d]));
        let char = || {
            let c = char::from_u32(u32::from_be_bytes([a, b, c, d]))?;
            // Those are keys, with names of their own.
            (!c.is_control()).then_some(c)
        };
        let ask = match m[0] {
            b'l' => Ask::Look,
            b'm' => Ask::Move { x: first, y: last },
            b'b' => Ask::Button(
                *[Button::Left, Button::Right, Button::Middle].get(usize::from(a))?,
                down,
            ),
            b's' => {
                let (dx, dy) = (a as i8, b as i8);
                if dx.unsigned_abs() > 100 || dy.unsigned_abs() > 100 {
                    return None;
                }
                Ask::Scroll { dx, dy }
            }
            b'k' if vk::is_known(first) => Ask::Key(first, down),
            b'c' => Ask::Char(char()?, down),
            b't' => Ask::Type(char()?),
            _ => return None,
        };
        // What is not used must be empty.
        (ask.write() == *m).then_some(ask)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_survive_the_line() {
        for ask in [
            Ask::Look,
            Ask::Move { x: 0, y: 65535 },
            Ask::Move { x: 513, y: 2 },
            Ask::Button(Button::Left, true),
            Ask::Button(Button::Right, false),
            Ask::Button(Button::Middle, true),
            Ask::Scroll { dx: -100, dy: 100 },
            Ask::Key(vk::ENTER, true),
            Ask::Key(vk::F1 + 23, false),
            Ask::Char('a', true),
            Ask::Char('\u{20ac}', false),
            Ask::Type('\u{1f600}'),
        ] {
            assert_eq!(Ask::read(&ask.write()), Some(ask));
        }
    }

    #[test]
    fn nothing_else_is_a_request() {
        for bad in [
            [0; ASK],
            [0xff; ASK],
            *b"GET / ",
            [b'l', 1, 0, 0, 0, 0],
            [b'l', 0, 0, 0, 0, 1],
            [b'm', 1, 0, 0, 0, 0],
            [b'b', 2, 0, 0, 0, 0],
            [b'b', 1, 3, 0, 0, 0],
            [b'b', 1, 0, 1, 0, 0],
            [b's', 0, 101, 0, 0, 0],
            [b's', 0, 0, 0x80, 0, 0],
            [b's', 0, 1, 1, 1, 0],
            // No key, a letter by its number, and one past F24.
            [b'k', 1, 0, 0, 0, 0],
            [b'k', 1, 0, b'A', 0, 0],
            [b'k', 1, 0, 0x88, 0, 0],
            [b'k', 1, 1, 0x0d, 0, 0],
            // F8, pressed and let go.
            [b'k', 1, 0, 0x77, 0, 0],
            [b'k', 0, 0, 0x77, 0, 0],
            [b'k', 1, 0, 0x0d, 0, 1],
            // Half of a character, too large for one, and a control character.
            [b'c', 1, 0, 0, 0xd8, 0],
            [b'c', 1, 0, 0x11, 0, 0],
            [b'c', 1, 0, 0, 0, 0],
            [b't', 0, 0, 0, 0, b'\n'],
            [b't', 1, 0, 0, 0, b'a'],
        ] {
            assert_eq!(Ask::read(&bad), None, "{bad:?}");
        }
    }

    /// Whatever arrives is refused or means exactly one thing.
    #[test]
    fn no_request_has_two_spellings() {
        let mut seed = 1u64;
        for _ in 0..200_000 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let mut m: [u8; ASK] = seed.to_be_bytes()[..ASK].try_into().unwrap();
            m[0] = b"lmbskct"[usize::from(m[0]) % 7];
            m[1] %= 3;
            if let Some(ask) = Ask::read(&m) {
                assert_eq!(ask.write(), m);
            }
        }
    }

    #[test]
    fn a_picture_has_limits() {
        assert_eq!(picture_size(1920, 1080), Some(1920 * 1080 * 4));
        assert_eq!(picture_size(16384, 4096), Some(256 << 20));
        for (w, h) in [
            (0, 5),
            (5, 0),
            (16385, 1),
            (1, 16385),
            (16384, 4097),
            (u32::MAX, u32::MAX),
        ] {
            assert_eq!(picture_size(w, h), None, "{w}x{h}");
        }
    }
}
