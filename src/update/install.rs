//! Replacing llmrc on Windows while it runs.
//!
//! Windows cannot replace a program that runs, so the installer ends all of
//! llmrc first, also the window in which the owner pressed Update. So a copy of
//! this program, in llmrc's own folder, runs the installer. It waits for the end,
//! makes sure that llmrc works and is shared as before, writes down how it went,
//! and opens the window again.

use std::{
    fs::File,
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::{
    Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
    Storage::FileSystem::FILE_SHARE_READ,
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW},
    },
};

use super::{
    REPORT, Report, ready_to_install,
    seal::{self, Version, WINDOWS},
    store, turn, version_of,
};
use crate::{config, host, proto::*, service, window};

/// Far longer than it takes. What happens then is not known.
const TO_INSTALL: Duration = Duration::from_secs(600);

pub fn no_window(c: &mut Command) {
    c.creation_flags(CREATE_NO_WINDOW);
}

fn write(r: Report) -> Result<()> {
    config::update(REPORT, |old: &mut Report| {
        *old = Report {
            at: config::now(),
            ..r
        };
        Ok(())
    })
}

/// The copy that does it, which is also what goes back if it fails, and the small
/// program that opens the window.
fn copies() -> Result<[PathBuf; 2]> {
    let dir = store::folder()?;
    Ok(["updater.exe", "old-window.exe"].map(|n| dir.join(n)))
}

fn launcher(program: &Path) -> PathBuf {
    program.with_file_name("llmrc-window.exe")
}

/// Starts the copy. It goes on whatever becomes of this program.
pub async fn start(version: Version, window: bool) -> Result<Child> {
    ready_to_install()?;
    // Held until the copy has a lock of its own, so that nobody deletes it or
    // starts another one meanwhile.
    let _lock = turn::patiently(turn::claim, 2).await?;
    let program = std::env::current_exe()?;
    let [updater, old_window] = copies()?;
    std::fs::copy(&program, &updater).context("cannot prepare the update")?;
    std::fs::copy(launcher(&program), &old_window).context("cannot prepare the update")?;
    write(Report {
        version: version.to_string(),
        error: Some("it was broken off before the end".into()),
        ..Report::default()
    })?;
    let child = start_copy(&updater, &program, version, window).await;
    if child.is_err() {
        // Nothing was begun, so nothing was broken off.
        write(Report::default())?;
    }
    child
}

async fn start_copy(
    updater: &Path,
    program: &Path,
    version: Version,
    window: bool,
) -> Result<Child> {
    // Whoever reads our output must not wait for the copy.
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: takes numbers. It fails if there is none, which is fine.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
    let run = |flags| {
        let mut c = Command::new(updater);
        c.args(["update", "install", "--version", &version.to_string()])
            .arg("--program")
            .arg(program)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW | flags);
        if window {
            c.arg("--window");
        }
        c.spawn()
    };
    // What runs here for another computer is ended together with the host, which
    // the installer ends. So step out of that. Not every job allows it, but that
    // of the host does.
    let child = run(CREATE_BREAKAWAY_FROM_JOB).or_else(|_| run(0));
    let mut child = child.context("cannot start the update")?;
    for _ in 0..600 {
        if turn::copy_has_it()? || child.try_wait()?.is_some() {
            return Ok(child);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    child.kill()?;
    child.wait()?;
    Err(fail(
        "UPDATE_NOT_STARTED",
        "the update did not start within a minute, so nothing was changed",
    ))
}

/// Deletes the copies once nobody needs them.
pub fn tidy() {
    if let Ok(Some(_lock)) = turn::keep_out()
        && let Ok(all) = copies()
    {
        for file in all {
            // It may be gone, or just ending. Then the next window does it.
            let _ = std::fs::remove_file(file);
        }
    }
}

/// What the copy does.
pub async fn run(program: &Path, version: &str, window: bool) -> Result<()> {
    let lock = turn::patiently(turn::claim_as_copy, 5).await?;
    let shared = host::running();
    let mut error = None;
    if let Err(e) = replace(program, version).await {
        let mut why = told(&e);
        if Fail::code_of(&e) != Some("UNKNOWN")
            && let Err(e) = put_back(program).await
        {
            why += &format!(
                ". The old version could not be put back either: {}. Run llmrc-setup.exe again",
                told(&e)
            );
        }
        error = Some(why);
    }
    let mut note = None;
    if !matches!(shared, Ok(false)) && !share_again(program).await {
        let what = "This computer is not shared again yet. Choose Share this computer";
        match &mut error {
            Some(e) => *e += &format!(". {what}"),
            None => note = Some(what.into()),
        }
    }
    let wrote = write(Report {
        version: version.into(),
        error,
        note,
        ..Report::default()
    });
    drop(lock);
    // If the installer never got to closing it, it is still there.
    if window && !window::is_open().unwrap_or(false) {
        Command::new(launcher(program)).spawn()?;
    }
    wrote
}

/// Until what this returns is dropped, nobody can change, replace, rename or
/// delete that file, nor the folder it is in. Others can still read and run it.
fn hold_still(file: &Path) -> std::io::Result<File> {
    let mut o = File::options();
    o.read(true).share_mode(FILE_SHARE_READ).open(file)
}

/// Checks the update that is run next, and holds on to it.
fn hold(version: &str) -> Result<File> {
    let f = hold_still(&store::file()?).context("cannot open the update")?;
    let seal = seal::check(&store::read(&f)?)?;
    if seal.platform != WINDOWS {
        bail!("that update is for {}", seal.platform);
    }
    if seal.version <= Version::own()? || seal.version.to_string() != version {
        bail!(
            "that update is {}, which is not what was asked for",
            seal.version
        );
    }
    Ok(f)
}

async fn replace(program: &Path, version: &str) -> Result<()> {
    let held = hold(version)?;
    let log = store::folder()?.join("install.log");
    let mut child = tokio::process::Command::new(store::file()?)
        .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
        .arg(format!("/LOG={}", log.display()))
        .spawn()
        .context("Windows does not start the installer")?;
    let Ok(ended) = tokio::time::timeout(TO_INSTALL, child.wait()).await else {
        return Err(fail(
            "UNKNOWN",
            "the installer did not end within 10 minutes, so it is not known what it did",
        ));
    };
    let code = ended?.code().unwrap_or(-1);
    drop(held);
    match code {
        0 => {}
        // What `PrepareToInstall` says.
        7 => bail!(
            "llmrc is still running and could not be closed. Close its windows, also the small one on the taskbar, and try again"
        ),
        _ => bail!(
            "the installer stopped with code {code}. The details are in {}",
            log.display()
        ),
    }
    let now = version_of(program).context("the new version does not start")?;
    if now.to_string() != version {
        bail!("the installer ended well, but this is still version {now}");
    }
    Ok(())
}

/// If the installer stopped halfway, it may have replaced a part.
async fn put_back(program: &Path) -> Result<()> {
    let same = |a: &Path, b: &Path| -> std::io::Result<bool> {
        Ok(std::fs::read(a)? == std::fs::read(b)?)
    };
    let [old, old_window] = copies()?;
    let both = [
        (&*old, program.to_path_buf()),
        (&*old_window, launcher(program)),
    ];
    // One that cannot be read is not as it was.
    if both.iter().all(|(a, b)| same(a, b).unwrap_or(false)) {
        return Ok(());
    }
    window::close_all().await?;
    host::quit().await?;
    for (from, to) in both {
        let mut tries = 0;
        while let Err(e) = std::fs::copy(from, &to) {
            tries += 1;
            if tries > 50 {
                return Err(e).with_context(|| format!("cannot write {}", to.display()));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    Ok(())
}

/// The installer does this too, unless it was broken off. Returns whether this
/// computer is shared.
async fn share_again(program: &Path) -> bool {
    let shared = async |seconds: u32| {
        for _ in 0..seconds * 5 {
            if host::running().unwrap_or(false) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        false
    };
    if shared(5).await {
        return true;
    }
    // Shared by hand, so only by hand again.
    if !service::installed().unwrap_or(false) {
        return false;
    }
    let mut c = Command::new(program);
    c.args(["installer", "start"]);
    no_window(&mut c);
    match c.status() {
        Ok(s) if s.success() => shared(20).await,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn what_was_checked_cannot_be_swapped() {
        let dir = std::env::temp_dir().join(format!("llmrc-hold-{}", crate::random_id()));
        fs::create_dir(&dir).unwrap();
        let (file, other) = (dir.join("a.exe"), dir.join("b.exe"));
        let system = std::env::var("SystemRoot").unwrap();
        fs::copy(format!(r"{system}\System32\hostname.exe"), &file).unwrap();
        fs::write(&other, "bad").unwrap();
        let change = || {
            [
                File::options().write(true).open(&file).is_ok(),
                fs::rename(&other, &file).is_ok(),
                fs::rename(&file, dir.join("c.exe")).is_ok(),
                fs::rename(&dir, dir.with_extension("away")).is_ok(),
                fs::remove_file(&file).is_ok(),
            ]
        };
        let held = hold_still(&file).unwrap();
        assert_eq!(change(), [false; 5]);
        assert!(Command::new(&file).output().unwrap().status.success());
        drop(held);
        assert!(change()[0]);
        for d in [&dir, &dir.with_extension("away")] {
            let _ = fs::remove_dir_all(d);
        }
    }
}
