//! The normal llmrc's end of the line to the helper.

use std::{
    fs::File,
    io::{self, ErrorKind, Read, Write},
    os::windows::io::AsRawHandle,
    ptr::null_mut,
    time::{Duration, Instant},
};

use windows_sys::Win32::{Foundation::ERROR_PIPE_BUSY, System::Pipes::PeekNamedPipe};

use super::{
    PART,
    rule::No,
    wire::{Ask, VERSION, picture_size},
};
use crate::admin::pipe;

pub const NAME: &str = r"\\.\pipe\llmrc-lockscreen";

/// Why there is no picture, or a key was not pressed.
pub enum Trouble {
    /// The owner has not switched it on.
    Off,
    /// It may be over in a moment.
    Passing(String),
    /// So will this, but somebody decides when.
    Pressed(String),
    Lasting(String),
}

impl From<No> for Trouble {
    fn from(no: No) -> Self {
        if no == No::Pressed {
            Trouble::Pressed(no.why().into())
        } else if no.passes() {
            Trouble::Passing(no.why().into())
        } else {
            Trouble::Lasting(no.why().into())
        }
    }
}

impl From<io::Error> for Trouble {
    fn from(e: io::Error) -> Self {
        Trouble::Passing(format!("the link to the lock screen helper ended ({e})"))
    }
}

/// Blue first, four bytes for each pixel.
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

/// One program of the helper, in the session that was on the screen when this
/// was opened. It lets go of all keys when this is dropped.
pub struct Line(File);

impl Line {
    pub fn open() -> Result<Line, Trouble> {
        let start = Instant::now();
        let mut f = loop {
            match pipe::open(NAME, 0) {
                Ok(f) => break f,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    if start.elapsed() > Duration::from_secs(2) {
                        return Err(Trouble::Passing(
                            "too many are looking at the lock screen at once".into(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(if PART.is_on() {
                        Trouble::Passing(
                            "the lock screen helper is not running. Try: llmrc lockscreen on"
                                .into(),
                        )
                    } else {
                        Trouble::Off
                    });
                }
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    return Err(Trouble::Lasting(
                        "the lock screen helper is switched on for another user of this computer"
                            .into(),
                    ));
                }
                Err(e) => {
                    return Err(Trouble::Lasting(format!(
                        "cannot reach the lock screen helper: {e}"
                    )));
                }
            }
        };
        let mut hello = [0; 2];
        f.read_exact(&mut hello)?;
        match hello {
            [VERSION, 0] => Ok(Line(f)),
            [VERSION, no] => Err(No::read(no).into()),
            _ => Err(Trouble::Lasting(
                "its lock screen helper is another version. Update it with: llmrc lockscreen on"
                    .into(),
            )),
        }
    }

    /// Nobody has hung up, as far as can be told without asking for anything.
    pub fn is_open(&self) -> bool {
        // SAFETY: the handle is open, and nothing is written.
        unsafe {
            PeekNamedPipe(
                self.0.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
            ) != 0
        }
    }

    pub fn ask(&mut self, what: Ask) -> Result<(), Trouble> {
        self.0.write_all(&what.write())?;
        let mut no = [0];
        self.0.read_exact(&mut no)?;
        match no {
            [0] => Ok(()),
            [no] => Err(No::read(no).into()),
        }
    }

    pub fn look(&mut self) -> Result<Picture, Trouble> {
        self.ask(Ask::Look)?;
        let mut size = [0; 8];
        self.0.read_exact(&mut size)?;
        let [w, h] = [0, 4].map(|i| u32::from_be_bytes([0, 1, 2, 3].map(|n| size[i + n])));
        let len = picture_size(w, h).ok_or_else(|| Trouble::from(No::Blank))?;
        let mut data = vec![0; len];
        self.0.read_exact(&mut data)?;
        Ok(Picture {
            width: w as usize,
            height: h as usize,
            data,
        })
    }
}
