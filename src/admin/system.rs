//! Who is running this, and folders and programs that only an administrator can
//! change. What runs with those rights must not rely on anything else.

use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, bail};

pub fn run(program: impl AsRef<Path>, args: &[&str]) -> Result<()> {
    let program = program.as_ref();
    let mut c = Command::new(program);
    // Never a program that somebody put in their own folder.
    #[cfg(unix)]
    c.env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin");
    let out = c
        .args(args)
        .output()
        .with_context(|| format!("cannot run {}", program.display()))?;
    if !out.status.success() {
        bail!(
            "{} failed: {} {}",
            program.display(),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Swaps in a new file in a folder that only an administrator can change. An
/// older one is replaced whole, never written through.
pub fn put(path: &Path, mut from: impl Read, program: bool) -> Result<()> {
    let tmp = path.with_extension("new");
    let fail = || format!("cannot write {}", path.display());
    remove_file(&tmp)?;
    // Fails if anything is there, even a link.
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .with_context(fail)?;
    std::io::copy(&mut from, &mut f).with_context(fail)?;
    // Whatever this session's defaults for new files are.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, fchown};
        fchown(&f, Some(0), Some(0)).with_context(fail)?;
        let mode = if program { 0o755 } else { 0o644 };
        f.set_permissions(fs::Permissions::from_mode(mode))
            .with_context(fail)?;
    }
    #[cfg(windows)]
    let _ = program;
    f.flush()?;
    f.sync_all().with_context(fail)?;
    drop(f);
    fs::rename(&tmp, path).with_context(fail)
}

pub fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

pub fn remove_folder(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use super::*;

    pub fn user() -> Result<String> {
        // SAFETY: only returns a number.
        Ok(unsafe { libc::geteuid() }.to_string())
    }

    pub fn is_user(id: &str) -> bool {
        // The largest number means "nobody in particular".
        id.parse::<u32>()
            .is_ok_and(|n| n != u32::MAX && n.to_string() == id)
    }

    pub fn is_admin() -> Result<bool> {
        Ok(user()? == "0")
    }

    /// Creates a folder of root's own, or checks that it is one.
    pub fn own_folder(path: &Path) -> Result<()> {
        let parent = path.parent().context("no folder")?;
        if !parent.exists() {
            own_folder(parent)?;
        }
        // If a normal user could swap a folder on the way, checking the last one
        // would mean nothing. Its group may be allowed to change it: some systems
        // do that for /usr/local, where root's own commands live too, so that
        // group can do anything already. The same is true of whoever owns `/`.
        let parent = parent.canonicalize()?;
        for dir in parent.ancestors().filter(|d| d.parent().is_some()) {
            let m = fs::metadata(dir)?;
            let anybody = m.mode() & 0o1002 == 0o002;
            if m.uid() != 0 || anybody {
                bail!(
                    "{} can be changed by normal users, so it is not safe to install there",
                    dir.display()
                );
            }
        }
        match fs::create_dir(path) {
            Ok(()) => {
                // Whatever this session's defaults for new files are.
                std::os::unix::fs::chown(path, Some(0), Some(0))?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e).with_context(|| format!("cannot create {}", path.display()));
            }
        }
        // Looks at the thing itself, not at where a link leads.
        let m = fs::symlink_metadata(path)?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            bail!(
                "{} is not a folder that only root can change",
                path.display()
            );
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        ffi::OsString,
        io,
        os::windows::{
            ffi::OsStringExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::PathBuf,
        ptr::null_mut,
    };

    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, PSID, TOKEN_ACCESS_MASK,
            TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_QUERY, TOKEN_USER, TokenElevation,
            TokenUser,
        },
        System::{
            Com::CoTaskMemFree,
            SystemInformation::GetSystemDirectoryW,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
        UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath},
    };

    use super::*;

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// # Safety
    /// `p` must point to zero-terminated text.
    pub unsafe fn text(p: *const u16) -> OsString {
        let mut n = 0;
        // SAFETY: stops at the zero that the caller promised.
        unsafe {
            while *p.add(n) != 0 {
                n += 1;
            }
            OsString::from_wide(std::slice::from_raw_parts(p, n))
        }
    }

    /// What Windows knows about a user's rights. In whole numbers, so that
    /// the start is properly aligned. Windows insists on the exact size for
    /// answers that always have the same one.
    fn about(t: &OwnedHandle, what: TOKEN_INFORMATION_CLASS, size: usize) -> io::Result<[u64; 32]> {
        let mut out = [0u64; 32];
        let (size, mut len) = (size.min(size_of_val(&out)) as u32, 0);
        // SAFETY: Windows writes at most the given size into `out`, and the
        // handle is open.
        let ok = unsafe {
            let t = t.as_raw_handle();
            GetTokenInformation(t, what, out.as_mut_ptr().cast(), size, &mut len)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(out)
    }

    /// This program's own rights, to be used for `access`.
    pub fn token(access: TOKEN_ACCESS_MASK) -> io::Result<OwnedHandle> {
        let mut t = null_mut();
        // SAFETY: what Windows hands out is ours, and is closed once.
        unsafe {
            if OpenProcessToken(GetCurrentProcess(), access, &mut t) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(OwnedHandle::from_raw_handle(t))
        }
    }

    pub fn user() -> Result<String> {
        user_of(&token(TOKEN_QUERY)?)
    }

    pub fn user_of(token: &OwnedHandle) -> Result<String> {
        let t = about(token, TokenUser, 256)?;
        // SAFETY: `t` starts with a TOKEN_USER that points into `t` itself.
        unsafe { sid_text((*t.as_ptr().cast::<TOKEN_USER>()).User.Sid) }
    }

    /// # Safety
    /// `sid` must point to a whole SID.
    unsafe fn sid_text(sid: PSID) -> Result<String> {
        let mut p = null_mut();
        // SAFETY: as promised by the caller. The text is copied before it is
        // freed.
        unsafe {
            if ConvertSidToStringSidW(sid, &mut p) == 0 {
                return Err(io::Error::last_os_error()).context("cannot tell who you are");
            }
            let id = text(p);
            LocalFree(p.cast());
            id.into_string().ok().context("cannot tell who you are")
        }
    }

    pub fn is_user(id: &str) -> bool {
        id.strip_prefix("S-1-").is_some_and(|rest| {
            rest.len() < 180
                && rest
                    .split('-')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    }

    pub fn is_admin() -> Result<bool> {
        let t = about(
            &token(TOKEN_QUERY)?,
            TokenElevation,
            size_of::<TOKEN_ELEVATION>(),
        )?;
        // SAFETY: `t` starts with a TOKEN_ELEVATION.
        Ok(unsafe { (*t.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated } != 0)
    }

    /// Asked from Windows itself: a user can change their own %ProgramFiles%.
    pub fn program_files() -> Result<PathBuf> {
        let mut p = null_mut();
        // SAFETY: Windows allocates the text, also on failure, and it is freed
        // after it was copied.
        unsafe {
            let e = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, null_mut(), &mut p);
            let found = (e >= 0).then(|| PathBuf::from(text(p)));
            CoTaskMemFree(p.cast());
            found.context("cannot find the Program Files folder")
        }
    }

    /// The same for the folder with Windows' own programs.
    pub fn system32() -> Result<PathBuf> {
        let mut b = [0u16; 512];
        // SAFETY: the length matches the buffer.
        let n = unsafe { GetSystemDirectoryW(b.as_mut_ptr(), b.len() as u32) } as usize;
        if n == 0 || n >= b.len() {
            bail!("cannot find the Windows folder");
        }
        Ok(OsString::from_wide(&b[..n]).into())
    }

    /// Only administrators can create or change anything in Program Files, and
    /// what is created there gets the same rules.
    pub fn own_folder(path: &Path) -> Result<()> {
        match fs::create_dir(path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                return Err(e).with_context(|| format!("cannot create {}", path.display()));
            }
            _ => {}
        }
        if !fs::symlink_metadata(path)?.is_dir() {
            bail!("{} is not a folder", path.display());
        }
        Ok(())
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_are_checked() {
        let me = user().unwrap();
        assert!(is_user(&me), "{me}");
        for bad in [
            "",
            "-1",
            "+5",
            " 5",
            "05",
            "4294967295",
            "root",
            "S-1-",
            "S-1-5-)(A;;GA;;;WD",
        ] {
            assert!(!is_user(bad), "{bad}");
        }
    }

    /// Runs as a normal user, so everything here belongs to somebody else than
    /// root and must be refused.
    #[cfg(unix)]
    #[test]
    fn folders_of_normal_users_are_refused() {
        if is_admin().unwrap() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("llmrc-own-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let e = own_folder(&dir.join("x")).unwrap_err().to_string();
        assert!(!dir.join("x").exists());
        fs::remove_dir(&dir).unwrap();
        assert!(e.contains("normal users"), "{e}");
        // Not the user's own temporary folder, as macOS has: that is refused before
        // anybody looks at the link.
        let link = Path::new("/tmp").join(format!("llmrc-link-{}", std::process::id()));
        std::os::unix::fs::symlink("/usr", &link).unwrap();
        let e = own_folder(&link).unwrap_err().to_string();
        fs::remove_file(&link).unwrap();
        assert!(e.contains("only root can change"), "{e}");
    }
}
