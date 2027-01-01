//! Copying single files, streamed so size does not matter.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use anyhow::{Context, Result};
use iroh::endpoint::{RecvStream, SendStream};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncWriteExt},
};

use crate::{config, proto::*};

/// `~` and relative paths start from the home folder.
pub fn expand(p: &str) -> Result<PathBuf> {
    let home = config::user_home()?;
    Ok(match p {
        "" | "~" | "." => home,
        _ => match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
            Some(rest) => home.join(rest),
            None => home.join(p),
        },
    })
}

/// Keep other devices out of llmrc's own folder: with its files they could
/// give themselves more permissions or pose as this computer.
pub fn guard(path: &Path) -> Result<()> {
    if inside(path, &config::dir()?) || by_number(path, cfg!(target_os = "macos")) {
        return Err(fail(
            "NO_ACCESS",
            "llmrc's own folder cannot be reached from another computer",
        ));
    }
    Ok(())
}

fn inside(path: &Path, ours: &Path) -> bool {
    // The file may not exist yet, so start from the nearest folder that does.
    // This also sees through links and `..`.
    let real = path.ancestors().find_map(|p| p.canonicalize().ok());
    let Some((real, home)) = real.zip(identity(ours)) else {
        return true;
    };
    if real.ancestors().any(|p| identity(p) == Some(home)) {
        return true;
    }
    // A file can also have names that lead through no folder of ours.
    let asked: Vec<_> = [Some(path), path.parent()]
        .into_iter()
        .flatten()
        .filter_map(identity)
        .collect();
    holds(ours, &asked)
}

/// Whether one of these is somewhere in `dir`. Yes if that cannot be read.
fn holds(dir: &Path, asked: &[Identity]) -> bool {
    let Ok(all) = std::fs::read_dir(dir) else {
        // One of its folders may have been deleted just now.
        return dir.exists();
    };
    all.into_iter().any(|e| {
        let Ok(e) = e else { return true };
        identity(&e.path()).is_some_and(|i| asked.contains(&i))
            || (e.file_type().is_ok_and(|t| t.is_dir()) && holds(&e.path(), asked))
    })
}

/// On a Mac every file is also `/.vol/<disk>/<number>`. Our files get a new number
/// whenever they change, so comparing alone could come too late.
fn by_number(path: &Path, mac: bool) -> bool {
    mac && path
        .components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".vol"))
}

/// The thing itself, as one file or folder can have several names.
#[cfg(unix)]
type Identity = (u64, u64);

#[cfg(unix)]
fn identity(p: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok()
}

#[cfg(windows)]
type Identity = (u32, u32, u32);

#[cfg(windows)]
fn identity(p: &Path) -> Option<Identity> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::*;
    let f = std::fs::File::options()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS) // needed to open folders
        .open(p)
        .ok()?;
    // SAFETY: the handle is open and the call fills the struct we pass.
    unsafe {
        let mut i: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        (GetFileInformationByHandle(f.as_raw_handle(), &mut i) != 0).then_some((
            i.dwVolumeSerialNumber,
            i.nFileIndexHigh,
            i.nFileIndexLow,
        ))
    }
}

fn io_fail(path: &Path, e: std::io::Error) -> anyhow::Error {
    let code = match e.kind() {
        std::io::ErrorKind::NotFound => "NOT_FOUND",
        std::io::ErrorKind::PermissionDenied => "NO_ACCESS",
        _ => "FILE_ERROR",
    };
    fail(code, format!("{}: {e}", path.display()))
}

pub async fn open(path: &Path) -> Result<(File, FileInfo)> {
    // Look before opening: Windows refuses to open a folder with a misleading
    // reason, and opening a named pipe could wait for ever.
    let m = tokio::fs::metadata(path)
        .await
        .map_err(|e| io_fail(path, e))?;
    if !m.is_file() {
        return Err(fail(
            "NOT_A_FILE",
            format!(
                "{} is not a plain file. To copy a folder, pack it first, for example with tar",
                path.display()
            ),
        ));
    }
    let f = File::open(path).await.map_err(|e| io_fail(path, e))?;
    let m = f.metadata().await.map_err(|e| io_fail(path, e))?;
    #[cfg(unix)]
    let mode = std::os::unix::fs::MetadataExt::mode(&m) & 0o777;
    #[cfg(not(unix))]
    let mode = 0;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok((
        f,
        FileInfo {
            name,
            size: m.len(),
            mode,
        },
    ))
}

/// If the file is the problem, the stream is broken off: the other side must not
/// wait for the rest, or take anything else for it.
pub async fn send(mut f: File, size: u64, to: &mut SendStream) -> Result<()> {
    let mut buf = vec![0; 256 * 1024];
    let mut left = size;
    while left > 0 {
        let n = match f.read(&mut buf).await {
            Ok(n @ 1..) => n,
            short => {
                let _ = to.reset(1u32.into());
                short.context("cannot read the file")?;
                return Err(fail("FILE_CHANGED", "the file got shorter while copying"));
            }
        };
        let n = n.min(left as usize);
        to.write_all(&buf[..n]).await?;
        left -= n as u64;
    }
    Ok(())
}

/// Where a file should land: inside `path` if that is a folder.
pub fn target(path: PathBuf, asked: &str, name: &str) -> Result<PathBuf> {
    if path.is_dir() || asked.ends_with('/') || asked.ends_with('\\') {
        if !plain(name, cfg!(windows)) {
            return Err(fail("BAD_NAME", "unsafe file name"));
        }
        return Ok(path.join(name));
    }
    Ok(path)
}

/// Where a file from another computer should land. That computer has no say in
/// the name: it could choose one like `.bashrc`.
pub fn target_here(to: &str, remote: &str) -> Result<PathBuf> {
    let name = remote.rsplit(['/', '\\']).next().unwrap_or_default();
    target(to.into(), to, name).map_err(|_| {
        fail(
            "BAD_NAME",
            format!(
                "give the file a name on this computer too, as in: {}/notes.txt",
                to.trim_end_matches(['/', '\\'])
            ),
        )
    })
}

/// A name that means a file in the folder it is put in, and nothing else.
fn plain(name: &str, windows: bool) -> bool {
    let odd = |c: char| matches!(c, '/' | '\\' | ':') || c.is_control();
    if matches!(name, "" | "." | "..") || name.contains(odd) {
        return false;
    }
    !windows || !(name.ends_with(['.', ' ']) || device(name))
}

/// Names such as `nul` and `com1.txt` mean a device on Windows, in any folder.
fn device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end().to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let port = stem.strip_prefix("COM").or(stem.strip_prefix("LPT"));
    port.is_some_and(|n| {
        let mut n = n.chars();
        matches!(
            (n.next(), n.next()),
            (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
        )
    })
}

/// The permissions that new files here must not have.
#[cfg(unix)]
static MASK: AtomicU32 = AtomicU32::new(0o077);

/// Must run before any threads start: asking for the mask changes it for a moment.
#[cfg(unix)]
pub fn learn_mask() {
    // SAFETY: these cannot fail, and there is one thread.
    let mask = unsafe {
        let mask = libc::umask(0o077);
        libc::umask(mask);
        mask
    };
    MASK.store(mask as u32, Relaxed);
}

/// What the other computer says about a file never lets others here change it,
/// and never more than new files here allow. It says 0 if it runs Windows.
#[cfg(unix)]
fn allowed_mode(theirs: u32) -> u32 {
    let wanted = if theirs == 0 { 0o666 } else { theirs };
    wanted & 0o755 & !MASK.load(Relaxed)
}

/// Removes a file that was not finished, also when we are told to stop.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        // Once the file is complete it has another name, and this finds nothing.
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write beside the target and swap in at the end, so a dropped link never
/// leaves a broken file under the real name.
pub async fn receive(from: &mut RecvStream, target: &Path, size: u64, mode: u32) -> Result<()> {
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.part", crate::random_id()));
    let part = target.with_file_name(name);
    // At once, so that we cannot be told to stop in between.
    let mut o = std::fs::File::options();
    o.write(true).create_new(true);
    // Others here must not read along. Opened once, a file stays open to them.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o.open(&part).map_err(|e| io_fail(&part, e))?;
    let _part = Part(part.clone());
    let mut f = File::from_std(f);
    let mut left = size;
    let mut buf = vec![0; 256 * 1024];
    while left > 0 {
        let want = buf.len().min(left as usize);
        let Some(n) = from.read(&mut buf[..want]).await? else {
            anyhow::bail!("the link closed before the whole file arrived");
        };
        f.write_all(&buf[..n])
            .await
            .map_err(|e| io_fail(&part, e))?;
        left -= n as u64;
    }
    #[cfg(unix)]
    {
        let mode = std::os::unix::fs::PermissionsExt::from_mode(allowed_mode(mode));
        f.set_permissions(mode)
            .await
            .map_err(|e| io_fail(&part, e))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    f.sync_all().await.map_err(|e| io_fail(&part, e))?;
    drop(f);
    tokio::fs::rename(&part, target)
        .await
        .map_err(|e| io_fail(target, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_name_cannot_escape_the_folder() {
        let dir = std::env::temp_dir();
        assert_eq!(target(dir.clone(), "", "a.txt").unwrap(), dir.join("a.txt"));
        for bad in [
            "../a",
            "/etc/passwd",
            "..",
            "",
            "a/b",
            "c:\\x",
            "a\\b",
            "\x1b[2J",
        ] {
            assert!(target(dir.clone(), "", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_copy_is_named_after_what_was_asked_for() {
        let dir = std::env::temp_dir();
        let to = dir.to_str().unwrap();
        for asked in ["a.txt", "~/x/a.txt", "C:\\x\\a.txt", "C:/x/a.txt", "/a.txt"] {
            assert_eq!(target_here(to, asked).unwrap(), dir.join("a.txt"));
        }
        for none in ["", "x/", "x/..", ".", "C:", "C:a.txt", "x/a.txt:b"] {
            let e = target_here(to, none).unwrap_err().to_string();
            assert!(e.contains("give the file a name"), "{none}: {e}");
            // With a name of its own it does not matter.
            let own = dir.join("no-such-file");
            assert_eq!(target_here(own.to_str().unwrap(), none).unwrap(), own);
        }
    }

    #[test]
    fn names_that_windows_takes_for_something_else() {
        for odd in [
            "nul",
            "NUL.txt",
            "con .txt",
            "Com1",
            "lpt\u{b9}.a",
            "conin$",
            "a.",
            "a ",
            "a. .",
        ] {
            assert!(!plain(odd, true), "{odd}");
            assert!(plain(odd, false), "{odd}");
        }
        for fine in ["a.txt", ".bashrc", "console", "com", "com10", "null.txt"] {
            assert!(plain(fine, true), "{fine}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn our_files_are_known_under_any_name() {
        let dir = std::env::temp_dir().join(format!("llmrc-guard-{}", crate::random_id()));
        let (ours, other) = (dir.join("ours"), dir.join("other"));
        std::fs::create_dir_all(ours.join("ops")).unwrap();
        std::fs::create_dir(&other).unwrap();
        let add = |from: PathBuf, to: &str| {
            std::fs::write(&from, "x").unwrap();
            std::fs::hard_link(from, other.join(to)).unwrap();
        };
        add(ours.join("host.key"), "key");
        add(ours.join("ops").join("a"), "op");
        add(dir.join("free"), "free");
        for (name, no) in [("key", true), ("op", true), ("free", false), ("new", false)] {
            assert_eq!(inside(&other.join(name), &ours), no, "{name}");
        }
        assert!(inside(&ours.join("ops").join("new"), &ours));
        assert!(!inside(&ours.join(".."), &ours));
        std::fs::remove_dir_all(dir).unwrap();

        let vol = |p| by_number(Path::new(p), true);
        assert!(vol("/.vol/1/2") && vol("//x/../.VOL/1/2") && !vol("/a.vol/b"));
    }
}
