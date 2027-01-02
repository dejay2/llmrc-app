//! Starting by itself when the user logs in. Never as administrator or root.

use std::{path::PathBuf, process::Command};

use anyhow::{Context, Result, bail};

fn run(program: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        bail!(
            "{program} failed: {}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(unix)]
pub fn exe() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.canonicalize()?)
}

/// Without the sign that Windows puts before a full name, which not every
/// program understands.
#[cfg(windows)]
pub fn exe() -> Result<PathBuf> {
    Ok(plain(std::env::current_exe()?.canonicalize()?))
}

#[cfg(windows)]
fn plain(full: PathBuf) -> PathBuf {
    let Some(name) = full.to_str().and_then(|f| f.strip_prefix(r"\\?\")) else {
        return full;
    };
    if let Some(share) = name.strip_prefix(r"UNC\") {
        return format!(r"\\{share}").into();
    }
    // Others, such as one without a drive letter, mean something only in full.
    if name.as_bytes().get(1) == Some(&b':') {
        return name.into();
    }
    full
}

/// Tells one build of this program from another.
fn program() -> Result<String> {
    let exe = exe()?;
    let about = exe.metadata()?;
    Ok(format!(
        "{} {} {:?}",
        exe.display(),
        about.len(),
        about.modified()?
    ))
}

const PROGRAM: &str = "program.json";

/// The host writes down which build it is, for `is_current`.
pub fn note_program() -> Result<()> {
    let me = program()?;
    crate::config::update(PROGRAM, |p: &mut String| {
        *p = me;
        Ok(())
    })
}

/// This computer is shared, by the same build of llmrc as this one. To start it
/// again would change nothing, and end what others are running here.
#[cfg(unix)]
fn is_current() -> Result<bool> {
    Ok(crate::host::running()? && crate::config::load::<String>(PROGRAM)? == program()?)
}

/// Writes the file that makes the system start llmrc, then does `start`. If that
/// fails, the file is again as it was.
#[cfg(unix)]
fn set_up(path: &std::path::Path, text: &str, start: impl FnOnce() -> Result<()>) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("no folder")?)?;
    let before = std::fs::read(path).ok();
    std::fs::write(path, text)?;
    start().map_err(|e| {
        let undone = match before {
            Some(old) => std::fs::write(path, old),
            None => std::fs::remove_file(path),
        };
        let left = undone.err().map(|e| format!(". {} is left behind: {e}", path.display()));
        anyhow::anyhow!(
            "llmrc cannot start by itself on this computer: {e:#}{}. To share it until you close the terminal, run: llmrc host",
            left.unwrap_or_default()
        )
    })
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    fn unit() -> Result<PathBuf> {
        Ok(crate::config::user_home()?.join(".config/systemd/user/llmrc.service"))
    }

    pub fn install() -> Result<Option<String>> {
        let path = unit()?;
        let exe = exe()?;
        let exe = exe.to_str().context("the program path is not plain text")?;
        if exe.contains(['"', '\\', '%', '$', '\n']) {
            bail!("move llmrc to a folder with a simple name first");
        }
        let text = format!(
            "[Unit]\nDescription=llmrc remote access\n\n\
             [Service]\nExecStart=\"{exe}\" host --service\nRestart=on-failure\nRestartSec=5\n\n\
             [Install]\nWantedBy=default.target\n"
        );
        let same = std::fs::read_to_string(&path).is_ok_and(|old| old == text);
        // `start` leaves one that runs alone.
        let how = if same && is_current()? {
            "start"
        } else {
            "restart"
        };
        set_up(&path, &text, || {
            run("systemctl", &["--user", "daemon-reload"])?;
            let done = run("systemctl", &["--user", "enable", "llmrc"])
                .and_then(|_| run("systemctl", &["--user", how, "llmrc"]));
            if done.is_err() && !same {
                let _ = run("systemctl", &["--user", "disable", "llmrc"]);
            }
            done
        })?;
        // Lets it start at power-on, before anyone logs in.
        Ok(run("loginctl", &["enable-linger"]).err().map(|_| {
            "It will start when you log in. To start at power-on too: sudo loginctl enable-linger $USER".into()
        }))
    }

    pub fn installed() -> Result<bool> {
        Ok(unit()?.exists())
    }

    pub fn remove() -> Result<bool> {
        let path = unit()?;
        if !path.exists() {
            return Ok(false);
        }
        // Without systemd's help, do what it would. The caller ends the host.
        if run("systemctl", &["--user", "disable", "--now", "llmrc"]).is_err() {
            let link = path.with_file_name("default.target.wants/llmrc.service");
            match std::fs::remove_file(link) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        std::fs::remove_file(path)?;
        // It reads its files again at the next login anyway.
        let _ = run("systemctl", &["--user", "daemon-reload"]);
        Ok(true)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    const LABEL: &str = "dev.llmrc.host";

    fn plist() -> Result<PathBuf> {
        Ok(crate::config::user_home()?.join(format!("Library/LaunchAgents/{LABEL}.plist")))
    }

    pub fn install() -> Result<Option<String>> {
        let path = plist()?;
        let exe = exe()?;
        let exe = exe
            .to_str()
            .context("the program path is not plain text")?
            .replace('&', "&amp;")
            .replace('<', "&lt;");
        let text = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{LABEL}</string>
<key>ProgramArguments</key><array><string>{exe}</string><string>host</string><string>--service</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict></plist>
"#
        );
        let p = path.to_str().context("odd home folder name")?;
        let same = std::fs::read_to_string(&path).is_ok_and(|old| old == text);
        if !(same && is_current()? && run("launchctl", &["list", LABEL]).is_ok()) {
            set_up(&path, &text, || {
                // Fails when it was not loaded yet, which is fine.
                let _ = run("launchctl", &["unload", p]);
                run("launchctl", &["load", "-w", p])
            })?;
        }
        Ok(Some("To share the screen, open System Settings > Privacy & Security and allow llmrc under Screen Recording and Accessibility".into()))
    }

    pub fn installed() -> Result<bool> {
        Ok(plist()?.exists())
    }

    pub fn remove() -> Result<bool> {
        let path = plist()?;
        if !path.exists() {
            return Ok(false);
        }
        // Fails when it was not loaded. The caller ends the host.
        let p = path.to_str().context("odd home folder name")?;
        let _ = run("launchctl", &["unload", "-w", p]);
        std::fs::remove_file(path)?;
        Ok(true)
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::app;

    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    pub fn install() -> Result<Option<String>> {
        let exe = exe()?;
        let exe = exe.to_str().context("the program path is not plain text")?;
        // The owner can always see that this computer is being shared: by the icon,
        // or else by a minimised window, which stays on the taskbar.
        let app = app::program()?;
        if let Some(app) = &app {
            let app_text = app.to_str().context("the program path is not plain text")?;
            run(
                "reg",
                &[
                    "add",
                    KEY,
                    "/v",
                    "llmrc",
                    "/t",
                    "REG_SZ",
                    "/d",
                    &format!("\"{app_text}\" --tray"),
                    "/f",
                ],
            )?;
            if !crate::host::running()? {
                app::start(app, &["--tray"])?;
            }
            return Ok(Some(
                "llmrc shows as an icon next to the clock. To quit it there stops sharing until you next log in".into(),
            ));
        }
        let line = format!(
            "cmd /c start \"llmrc: this computer is shared\" /min \"{exe}\" host --service"
        );
        run(
            "reg",
            &["add", KEY, "/v", "llmrc", "/t", "REG_SZ", "/d", &line, "/f"],
        )?;
        if !crate::host::running()? {
            use std::os::windows::process::CommandExt;
            // It outlives us, so it must not hold on to our output: whoever
            // reads that would wait for as long as this computer is shared.
            let nothing = std::process::Stdio::null;
            Command::new("cmd")
                .raw_arg(line.trim_start_matches("cmd "))
                .stdin(nothing())
                .stdout(nothing())
                .stderr(nothing())
                .spawn()?
                .wait()?;
        }
        Ok(Some(
            "llmrc shows as a small window on the taskbar. Closing it stops sharing".into(),
        ))
    }

    pub fn installed() -> Result<bool> {
        use windows_sys::{
            Win32::{
                Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
                System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW},
            },
            w,
        };
        // The window asks every few seconds, too often to start `reg` for it.
        // SAFETY: both names are constant and end in a zero. Nothing is written,
        // as there is nowhere to write to.
        let found = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
                w!("llmrc"),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        match found {
            ERROR_SUCCESS => Ok(true),
            ERROR_FILE_NOT_FOUND => Ok(false),
            e => Err(std::io::Error::from_raw_os_error(e as i32).into()),
        }
    }

    pub fn remove() -> Result<bool> {
        if !installed()? {
            return Ok(false);
        }
        run("reg", &["delete", KEY, "/v", "llmrc", "/f"])?;
        Ok(true)
    }
}

pub use imp::*;

#[cfg(all(test, windows))]
mod tests {
    #[test]
    fn full_names_stay_usable() {
        for (full, want) in [
            (r"\\?\C:\a b\llmrc.exe", r"C:\a b\llmrc.exe"),
            (
                r"\\?\UNC\server\share\llmrc.exe",
                r"\\server\share\llmrc.exe",
            ),
            (r"\\?\Volume{1}\llmrc.exe", r"\\?\Volume{1}\llmrc.exe"),
            (r"D:\llmrc.exe", r"D:\llmrc.exe"),
        ] {
            assert_eq!(super::plain(full.into()), std::path::Path::new(want));
        }
    }
}
