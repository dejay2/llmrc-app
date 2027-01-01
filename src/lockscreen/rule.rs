//! What may be seen and used, and through whom. Only decisions: what they are
//! based on is looked up in `facts`.

/// Who is signed in, in the session on the computer's own screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Who {
    Nobody,
    /// The one that the helper was installed for.
    Owner,
    Other,
    Unknown,
}

/// What Windows says about that session at this moment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Seen {
    pub who: Who,
    /// None if Windows does not know.
    pub locked: Option<bool>,
    /// The program that draws the lock screen runs there, as the system.
    pub lock_screen: bool,
    /// A program runs there that asks for a permission or a password for
    /// something else than signing in.
    pub prompt: bool,
}

/// Why not. The numbers go over the line, so they never change their meaning.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum No {
    /// Windows is changing from one session to another.
    Changing = 1,
    OtherUser = 2,
    Unlocked = 3,
    Prompt = 4,
    /// Windows gave no clear answer.
    Unsure = 5,
    /// Something else than the lock screen has the screen and the keyboard.
    NotShown = 6,
    Blank = 7,
    /// Windows refused the key press or mouse movement.
    NotDone = 8,
    BadRequest = 9,
    /// The program for the session could not be started.
    NotStarted = 10,
    /// Something is held down, or was until just now.
    Pressed = 11,
}

impl No {
    pub fn read(n: u8) -> No {
        use No::*;
        *[
            Changing, OtherUser, Unlocked, Prompt, Unsure, NotShown, Blank, NotDone, BadRequest,
            NotStarted, Pressed,
        ]
        .iter()
        .find(|no| **no as u8 == n)
        // From a newer helper: a refusal all the same.
        .unwrap_or(&Unsure)
    }

    /// It can be over in a moment.
    pub fn passes(self) -> bool {
        !matches!(self, No::OtherUser | No::BadRequest)
    }

    pub fn why(self) -> &'static str {
        match self {
            No::Changing => "Windows is switching screens",
            No::OtherUser => "somebody else is signed in at this computer",
            No::Unlocked => "it is not locked any more",
            No::Prompt => {
                "Windows is asking for a permission, which llmrc may not see or answer. It goes away by itself after about two minutes"
            }
            No::Unsure => "Windows does not say whether it is locked",
            No::NotShown => "Windows is not showing its lock screen",
            No::Blank => "Windows gives no picture of the lock screen",
            No::NotDone => "Windows did not accept the keys or mouse",
            No::BadRequest => "its helper did not understand llmrc",
            No::Pressed => {
                "a key or mouse button is down there, or the mouse moves. llmrc gives no picture then, as that can make Windows show a password"
            }
            No::NotStarted => "its helper could not start. Try again, or: llmrc lockscreen on",
        }
    }
}

/// May the owner's programs see and use this session through the helper? Only if
/// anybody who stands at the computer could do the same without a password.
///
/// A permission prompt ("Do you want to allow this app...") is on the same
/// desktop as the lock screen. Answering one would give a program of the owner
/// administrator rights, so nothing is allowed while there is one, also when
/// the lock screen covers it.
pub fn may(s: &Seen) -> Result<(), No> {
    match s.who {
        Who::Other => return Err(No::OtherUser),
        Who::Unknown => return Err(No::Unsure),
        Who::Nobody | Who::Owner => {}
    }
    if s.prompt {
        return Err(No::Prompt);
    }
    match (s.who, s.locked) {
        // There is nothing to lock.
        (Who::Nobody, _) => Ok(()),
        (_, Some(false)) => Err(No::Unlocked),
        // Two signs, as one alone could be late or wrong.
        (_, Some(true)) if s.lock_screen => Ok(()),
        _ => Err(No::Unsure),
    }
}

/// Which way the normal llmrc sees and uses the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Seat {
    /// By itself, as any program can.
    Ours,
    /// Only the helper can: it is locked.
    Locked,
    /// Only the helper can: our session is not on any screen.
    Away,
    /// Nobody can: unlocked, but Windows keeps the screen for itself.
    Prompt,
}

/// `connected`: our session is on a screen, here or through Remote Desktop.
/// `reachable`: Windows lets us use what is on it now. That is also so for the
/// picture with the clock in front of the lock screen of Windows 10 and 11.
pub fn seat(connected: Option<bool>, locked: Option<bool>, reachable: bool) -> Seat {
    match (connected, reachable, locked) {
        (Some(false), ..) => Seat::Away,
        (_, true, _) => Seat::Ours,
        (_, _, Some(false)) => Seat::Prompt,
        _ => Seat::Locked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every combination there is, against the rule in other words.
    #[test]
    fn only_a_lock_screen_or_a_login_screen_is_served() {
        let yes_no = [false, true];
        let mut served = vec![];
        for who in [Who::Nobody, Who::Owner, Who::Other, Who::Unknown] {
            for locked in [None, Some(false), Some(true)] {
                for lock_screen in yes_no {
                    for prompt in yes_no {
                        let s = Seen {
                            who,
                            locked,
                            lock_screen,
                            prompt,
                        };
                        if may(&s).is_ok() {
                            served.push(s);
                        }
                    }
                }
            }
        }
        assert!(served.iter().all(|s| !s.prompt), "{served:?}");
        let (nobody, rest): (Vec<Seen>, Vec<Seen>) =
            served.into_iter().partition(|s| s.who == Who::Nobody);
        // All three states of the lock, with and without that program.
        assert_eq!(nobody.len(), 6);
        assert_eq!(
            rest,
            [Seen {
                who: Who::Owner,
                locked: Some(true),
                lock_screen: true,
                prompt: false
            }]
        );
    }

    #[test]
    fn a_refusal_says_why() {
        let s = Seen {
            who: Who::Owner,
            locked: Some(true),
            lock_screen: true,
            prompt: false,
        };
        for (s, no) in [
            (
                Seen {
                    who: Who::Other,
                    ..s
                },
                No::OtherUser,
            ),
            (
                Seen {
                    who: Who::Unknown,
                    ..s
                },
                No::Unsure,
            ),
            (
                Seen {
                    locked: Some(false),
                    ..s
                },
                No::Unlocked,
            ),
            (Seen { locked: None, ..s }, No::Unsure),
            (
                Seen {
                    lock_screen: false,
                    ..s
                },
                No::Unsure,
            ),
            (Seen { prompt: true, ..s }, No::Prompt),
            (
                Seen {
                    who: Who::Nobody,
                    prompt: true,
                    ..s
                },
                No::Prompt,
            ),
        ] {
            assert_eq!(may(&s), Err(no), "{s:?}");
        }
    }

    #[test]
    fn refusals_survive_the_line() {
        for n in 1..=11 {
            assert_eq!(No::read(n) as u8, n);
        }
        for n in [0, 12, 255] {
            assert_eq!(No::read(n), No::Unsure);
        }
    }

    #[test]
    fn the_way_to_the_screen() {
        let (yes, no) = (Some(true), Some(false));
        for (connected, locked, reachable, want) in [
            (yes, no, true, Seat::Ours),
            // The clock in front of the lock screen.
            (yes, yes, true, Seat::Ours),
            (yes, None, true, Seat::Ours),
            (None, None, true, Seat::Ours),
            (yes, yes, false, Seat::Locked),
            (yes, None, false, Seat::Locked),
            (None, None, false, Seat::Locked),
            (yes, no, false, Seat::Prompt),
            (None, no, false, Seat::Prompt),
            // Remote Desktop was closed. What we can still reach is not shown.
            (no, yes, true, Seat::Away),
            (no, yes, false, Seat::Away),
            (no, no, true, Seat::Away),
            (no, None, false, Seat::Away),
        ] {
            assert_eq!(
                seat(connected, locked, reachable),
                want,
                "{connected:?} {locked:?} {reachable}"
            );
        }
    }
}
