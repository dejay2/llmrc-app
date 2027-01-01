//! Installing the parts of llmrc that run with administrator rights, and
//! switching them on and off. Each is a copy of this program in a folder of its
//! own, so that one can be changed or removed without touching another.

#[cfg(windows)]
pub mod pipe;
pub mod system;
#[cfg(windows)]
pub mod task;

use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

/// One of them, as it is installed.
pub struct Part {
    /// What switches it on and off, after `llmrc`.
    pub command: &'static str,
    /// As in "... is on".
    pub what: &'static str,
    /// Only administrators can change what is in it.
    pub folder: fn() -> Result<PathBuf>,
}

impl Part {
    pub fn program(&self) -> Result<PathBuf> {
        let name = if cfg!(windows) { "llmrc.exe" } else { "llmrc" };
        Ok((self.folder)()?.join(name))
    }

    /// Holds the id of the user it was installed for.
    fn owner_file(&self) -> Result<PathBuf> {
        Ok((self.folder)()?.join("user"))
    }

    /// Installed, for this user or another one.
    pub fn is_on(&self) -> bool {
        self.program().is_ok_and(|p| p.exists())
    }

    /// Its program runs. Windows lets nobody change one that does, not even an
    /// administrator, who is the only one to ask this.
    #[cfg(windows)]
    fn runs(&self) -> bool {
        const IN_USE: i32 = windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32;
        self.program().is_ok_and(|p| {
            let change = std::fs::OpenOptions::new().write(true).open(p);
            change.is_err_and(|e| e.raw_os_error() == Some(IN_USE))
        })
    }

    /// Who it is installed for, if anybody. An error if that cannot be told.
    pub fn owner(&self) -> Result<Option<String>> {
        match std::fs::read_to_string(self.owner_file()?) {
            Ok(who) => Ok(Some(who)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot tell who {} is on for", self.what)),
        }
    }

    pub fn is_on_for_us(&self) -> Result<bool> {
        Ok(self.owner()? == Some(system::user()?))
    }

    /// Refuses what must not be installed.
    pub fn check(&self, user: &str) -> Result<()> {
        if !system::is_user(user) {
            bail!("{user:?} is not a user");
        }
        if !system::is_admin()? {
            bail!(
                "this needs administrator rights. Use: llmrc {} on",
                self.command
            );
        }
        match self.owner()? {
            Some(other) if other != user => bail!(
                "{} is already on for another user of this computer ({other}). It can serve only one. To free it: llmrc {} off",
                self.what,
                self.command
            ),
            _ => Ok(()),
        }
    }

    /// Puts this program where only administrators can change it.
    pub fn copy(&self, user: &str) -> Result<()> {
        system::own_folder(&(self.folder)()?)?;
        // A copy, because what runs as administrator must not be a file that any
        // program of this user can change. That such a program changes it just
        // before this copy is made cannot be excluded: the user was asked to
        // trust the file as it is now.
        #[cfg(target_os = "linux")]
        // Here it can: this is the very program that is running.
        let from = "/proc/self/exe";
        #[cfg(not(target_os = "linux"))]
        let from = std::env::current_exe()?;
        let from = std::fs::File::open(from).context("cannot read this program")?;
        retry(|| {
            use std::io::Seek;
            (&from).rewind()?;
            system::put(&self.program()?, &from, true)
        })?;
        system::put(&self.owner_file()?, user.as_bytes(), false)
    }
}

/// Keeps a window of its own open after an error, so that it can be read.
pub fn show_error(done: Result<()>, window: bool) -> Result<()> {
    if let Err(e) = &done
        && window
    {
        eprintln!("error: {e:#}\nPress Enter to close this window.");
        std::io::stdin().read_line(&mut String::new())?;
    }
    done
}

pub fn wait(ready: impl Fn() -> bool) -> Result<()> {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(20) {
            bail!("waited 20 seconds");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Windows and macOS need a moment to let go of a program that was stopped.
pub fn retry(what: impl Fn() -> Result<()>) -> Result<()> {
    let start = Instant::now();
    loop {
        match what() {
            Err(_) if start.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(200));
            }
            r => return r,
        }
    }
}

#[cfg(unix)]
pub fn elevate(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    // Uses this terminal, to ask for the password.
    let done = Command::new("sudo").arg("--").arg(&exe).args(args).status();
    match done {
        Ok(s) if s.success() => Ok(()),
        // It has said why.
        Ok(_) => bail!("it did not work, for the reason shown above"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "`sudo` is not installed. As root, run: {} {}",
            exe.display(),
            args.join(" ")
        ),
        Err(e) => Err(e).context("cannot run sudo"),
    }
}

/// Windows shows its own question, and the other program gets its own window.
#[cfg(windows)]
pub fn elevate(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_str().context("the program path is not plain text")?;
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         $p = Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -Wait -PassThru; \
         exit $p.ExitCode",
        quoted(exe),
        quoted(&format!("{} --window", args.join(" ")))
    );
    let s = Command::new(task::powershell()?)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        // A newer PowerShell that llmrc was started from leaves the folders of
        // its own commands there, which this one cannot use.
        .env_remove("PSModulePath")
        .status()
        .context("cannot run PowerShell")?;
    if !s.success() {
        bail!("administrator rights were refused, or it failed for the reason shown in its window");
    }
    Ok(())
}

/// As one piece of text for PowerShell, which also takes curly quotes as quotes.
#[cfg(any(windows, test))]
fn quoted(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out + "'"
}

/// In a settings file made of tags.
#[cfg(any(not(target_os = "linux"), test))]
pub fn escaped(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_stays_text() {
        assert_eq!(quoted("C:\\Jo's\\a.exe"), "'C:\\Jo''s\\a.exe'");
        assert_eq!(quoted("a\u{2019};b"), "'a\u{2019}\u{2019};b'");
        assert_eq!(escaped("a<b>&c"), "a&lt;b&gt;&amp;c");
    }
}
