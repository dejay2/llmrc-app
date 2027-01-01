//! The line on Windows between a helper that runs as the system and the programs
//! of the one user that it serves.

use std::{
    cell::Cell,
    fs::File,
    io,
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr::null_mut,
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_BUSY, LocalFree},
    Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        },
        IsWellKnownSid, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    },
    Storage::FileSystem::SECURITY_IDENTIFICATION,
};

use super::{Part, system::wide, wait};

/// Reading and writing, but not adding another pipe with this name: the usual
/// "write" would include that.
const ACCESS: u32 = 0x0012_019b;

/// Seeing whose it is.
const ABOUT: u32 = 0x0012_0080;

/// Who has the pipe with this name.
enum Has {
    Nobody,
    /// A part of llmrc, or another program of the system.
    Us,
    Somebody,
    /// It is in use, so it does not say.
    Unknown,
}

fn who_has(name: &str) -> Has {
    let f = std::fs::OpenOptions::new()
        .access_mode(ABOUT)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name);
    match f {
        Ok(f) if made_by_system(&f).unwrap_or(false) => Has::Us,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Has::Nobody,
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => Has::Unknown,
        // One of ours lets an administrator see this.
        _ => Has::Somebody,
    }
}

/// Waits until the helper that was just started listens. Only for an
/// administrator.
pub fn started(name: &str, part: &Part) -> Result<()> {
    let (stranger, in_use, row) = (Cell::new(false), Cell::new(false), Cell::new(0));
    let done = wait(|| match who_has(name) {
        Has::Us => true,
        Has::Nobody => false,
        Has::Somebody => {
            stranger.set(true);
            true
        }
        // Somebody was quicker than we are. Our helper ends at once if the name
        // is not free, and is then started again each minute. So it is ours once
        // the helper has run for three seconds without a break.
        Has::Unknown => {
            in_use.set(true);
            row.set(if part.runs() { row.get() + 1 } else { 0 });
            row.get() > 30
        }
    });
    if stranger.get() || done.is_err() && in_use.get() {
        bail!(
            "another program on this computer has taken the name that {} needs. Restart the computer and try again. If it happens again, look for a program that does not belong there",
            part.what
        );
    }
    done.with_context(|| format!("{} does not start", part.what))
}

/// Makes a pipe that only this user, on this computer, can connect to.
pub fn only_for<T>(user: &str, make: impl FnOnce(&mut SECURITY_ATTRIBUTES) -> T) -> Result<T> {
    // Owned by the administrators, which is how the other side knows us.
    // Nobody over the network, everything for the system. Administrators may
    // see whose it is, which `started` needs.
    let rules =
        format!("O:BAD:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;{ABOUT:#x};;;BA)(A;;{ACCESS:#x};;;{user})");
    let mut sd = null_mut();
    // SAFETY: the text is zero-terminated. Windows allocates `sd`, which is
    // freed below, after its last use.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(&rules).as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("cannot limit who may connect");
        }
        let made = make(&mut SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        });
        LocalFree(sd);
        Ok(made)
    }
}

pub fn open(name: &str, flags: u32) -> io::Result<File> {
    let f = std::fs::OpenOptions::new()
        .access_mode(ACCESS)
        .share_mode(0)
        // The other side may learn who we are, not act as us.
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .custom_flags(flags)
        .open(name)?;
    if !made_by_system(&f)? {
        return Err(io::Error::other(
            "another program is pretending to be this helper of llmrc",
        ));
    }
    Ok(f)
}

/// Only an administrator can create a pipe that belongs to one of these.
fn made_by_system(f: &File) -> io::Result<bool> {
    let (mut owner, mut sd) = (null_mut(), null_mut());
    // SAFETY: the handle is open. `owner` points into `sd`, which is freed after
    // its last use.
    unsafe {
        let e = GetSecurityInfo(
            f.as_raw_handle(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        );
        if e != 0 {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
        let ok = !owner.is_null()
            && (IsWellKnownSid(owner, WinLocalSystemSid) != 0
                || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0);
        LocalFree(sd);
        Ok(ok)
    }
}
