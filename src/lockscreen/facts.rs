//! Asks Windows what `rule` needs to know.

use std::{
    io,
    os::windows::io::{FromRawHandle, OwnedHandle},
    ptr::null_mut,
};

use anyhow::{Result, bail};
use windows_sys::Win32::{
    Foundation::ERROR_NO_TOKEN,
    Security::{IsWellKnownSid, WinLocalSystemSid},
    System::{
        RemoteDesktop::{
            ProcessIdToSessionId, WTS_CONNECTSTATE_CLASS, WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION, WTS_INFO_CLASS, WTS_PROCESS_INFOW, WTS_SESSIONSTATE_LOCK,
            WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSConnectState, WTSDisconnected,
            WTSEnumerateProcessesW, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW,
            WTSQuerySessionInformationW, WTSQueryUserToken, WTSSessionInfoEx,
        },
        StationsAndDesktops::{
            CloseDesktop, DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, OpenInputDesktop,
        },
        Threading::GetCurrentProcessId,
    },
};

use super::rule::{No, Seat, Seen, Who, may, seat};
use crate::admin::system;

/// Draws the lock screen and the login screen.
const LOCK_SCREEN: &str = "LogonUI.exe";
/// Ask for a permission or a password on the same desktop.
const PROMPTS: [&str; 2] = ["consent.exe", "CredentialUIBroker.exe"];

/// The session that is on the computer's own screen, if there is one now.
pub fn console() -> Option<u32> {
    // SAFETY: only returns a number.
    let n = unsafe { WTSGetActiveConsoleSessionId() };
    (n != u32::MAX).then_some(n)
}

pub fn our_session() -> Result<u32> {
    let mut n = 0;
    // SAFETY: writes one number.
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut n) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(n)
}

/// Lets `read` look at what Windows knows about a session.
fn ask<T, R>(session: u32, what: WTS_INFO_CLASS, read: impl FnOnce(&T) -> R) -> io::Result<R> {
    let (mut p, mut len) = (null_mut(), 0);
    // SAFETY: Windows allocates the answer, which is freed once, after its last
    // use. It is read only if it is large enough, and Windows aligns it for any
    // type.
    unsafe {
        if WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, session, what, &mut p, &mut len)
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        let out = if (len as usize) < size_of::<T>() {
            Err(io::ErrorKind::UnexpectedEof.into())
        } else {
            Ok(read(&*p.cast::<T>()))
        };
        WTSFreeMemory(p.cast());
        out
    }
}

/// Whether a session is locked, and whether it has a user's name.
fn session(n: u32) -> Result<(Option<bool>, bool)> {
    let found = ask(n, WTSSessionInfoEx, |i: &WTSINFOEXW| {
        // SAFETY: any numbers will do for what is read here, and the answer is
        // large enough. What they mean is known for level 1 only.
        (i.Level == 1).then_some(unsafe { i.Data.WTSInfoExLevel1 })
    })?;
    let Some(i) = found else {
        bail!("Windows describes the session in an unknown way");
    };
    // Windows 7 had these two the wrong way round. This program does not start
    // there, and `rule` also wants to see the lock screen itself.
    let locked = match i.SessionFlags as u32 {
        WTS_SESSIONSTATE_LOCK => Some(true),
        WTS_SESSIONSTATE_UNLOCK => Some(false),
        _ => None,
    };
    Ok((locked, i.UserName[0] != 0))
}

/// Only works for the system.
fn who(n: u32, named: bool, owner: &str) -> Result<Who> {
    let mut t = null_mut();
    // SAFETY: what Windows hands out is ours, and is closed once.
    let token = unsafe {
        if WTSQueryUserToken(n, &mut t) == 0 {
            let none = io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_TOKEN as i32);
            // Both must say so: somebody may just be signing in or out.
            return Ok(if none && !named {
                Who::Nobody
            } else {
                Who::Unknown
            });
        }
        OwnedHandle::from_raw_handle(t)
    };
    Ok(if system::user_of(&token)? == owner {
        Who::Owner
    } else {
        Who::Other
    })
}

/// Whether the lock screen and a prompt run in that session.
fn programs(n: u32) -> Result<(bool, bool)> {
    let (mut all, mut count): (*mut WTS_PROCESS_INFOW, u32) = (null_mut(), 0);
    let (mut lock_screen, mut prompt) = (false, false);
    // SAFETY: Windows allocates the list and says how long it is. Its names end
    // in a zero. It is freed once, after its last use.
    unsafe {
        if WTSEnumerateProcessesW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut all, &mut count) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        for p in std::slice::from_raw_parts(all, count as usize) {
            if p.SessionId != n || p.pProcessName.is_null() {
                continue;
            }
            let name = system::text(p.pProcessName);
            // Anybody can name a program like that, but not run it as the system.
            lock_screen |= name.eq_ignore_ascii_case(LOCK_SCREEN)
                && !p.pUserSid.is_null()
                && IsWellKnownSid(p.pUserSid, WinLocalSystemSid) != 0;
            prompt |= PROMPTS.iter().any(|p| name.eq_ignore_ascii_case(p));
        }
        WTSFreeMemory(all.cast());
    }
    Ok((lock_screen, prompt))
}

/// May the programs of `owner` use this session now? Only works for the system.
pub fn check(n: u32, owner: &str) -> Result<(), No> {
    let look = || {
        let (locked, named) = session(n)?;
        let who = who(n, named, owner)?;
        // Last, as a prompt can come up at any moment.
        let (lock_screen, prompt) = programs(n)?;
        anyhow::Ok(Seen {
            who,
            locked,
            lock_screen,
            prompt,
        })
    };
    if console() != Some(n) {
        return Err(No::Changing);
    }
    // Whatever cannot be found out counts as a no.
    may(&look().map_err(|_| No::Unsure)?)
}

/// How this program, in the owner's own session, gets at the screen now.
pub fn our_seat() -> Seat {
    let connected = ask(
        WTS_CURRENT_SESSION,
        WTSConnectState,
        |s: &WTS_CONNECTSTATE_CLASS| match *s {
            s if s == WTSActive => Some(true),
            s if s == WTSDisconnected => Some(false),
            _ => None,
        },
    );
    // SAFETY: only asks, and closes what it was given.
    let reachable = unsafe {
        let d = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS);
        !d.is_null() && {
            CloseDesktop(d);
            true
        }
    };
    let locked = session(WTS_CURRENT_SESSION).ok().and_then(|(l, _)| l);
    seat(connected.ok().flatten(), locked, reachable)
}
