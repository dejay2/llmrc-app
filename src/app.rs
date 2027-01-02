//! What is behind the window on Windows, and its icon next to the clock.
//!
//! Those are `llmrc-window.exe`, which only shows things. It starts this program
//! without a terminal, and the two talk in lines: it writes what its person wants
//! to our input, and we write what it must show to our output. Everybody else
//! finds us by the lock and the files that every window of llmrc uses.
//!
//! While the icon is there, sharing runs as our child. It ends with us, and we end
//! with the icon, so nobody is ever shared without seeing it.

use std::{
    io::{BufRead, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::{process::Child, sync::mpsc};
use windows_sys::Win32::{
    Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0},
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Threading::{CREATE_NO_WINDOW, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    },
};

use crate::{config, host, owner, popup::complain, proto::told, service};

/// For a host that failed, such as when the network is not there yet.
const AGAIN: Duration = Duration::from_secs(5);

/// The program that shows the window, next to this or another llmrc.
pub fn beside(llmrc: &Path) -> PathBuf {
    llmrc.with_file_name("llmrc-window.exe")
}

/// Nothing, if llmrc was put here as one file, without the installer.
pub fn program() -> Result<Option<PathBuf>> {
    Ok(Some(beside(&service::exe()?)).filter(|p| p.exists()))
}

/// Where the part of Windows that shows pages keeps its own files.
pub fn folder() -> Result<PathBuf> {
    let dir = config::dir()?.join("webview");
    config::create_private_dir(&dir)?;
    Ok(dir)
}

/// It lets go of its files a moment after the last window closed.
pub async fn forget() -> Result<()> {
    let mut tries = 0;
    while let Err(e) = std::fs::remove_dir_all(folder()?) {
        tries += 1;
        if tries > 50 {
            return Err(e).context("cannot delete what the llmrc window kept");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(())
}

/// What we start and leave running must not hold on to our output: whoever reads
/// that would wait for as long as it runs.
pub fn keep_output() {
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: takes numbers. It fails if there is none, which is fine.
        unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
    }
}

/// Starts it, and leaves it running.
pub fn start(program: &Path, args: &[&str]) -> Result<()> {
    keep_output();
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("cannot start {}", program.display()))?;
    Ok(())
}

/// The desktop of another computer, in a window of its own. Returns whether
/// there is a program for that.
// Windows shows the arguments of a program to no other user.
pub fn show_screen(url: &str, name: &str) -> Result<bool> {
    let Some(program) = program()? else {
        return Ok(false);
    };
    let folder = folder()?;
    let folder = folder.to_str().context("the folder name is not text")?;
    start(&program, &["--screen", url, name, folder])?;
    Ok(true)
}

/// To `llmrc-window.exe`. If it is gone, `run` notices.
pub fn tell(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

/// Each line of our input. It closes when whoever started us has ended.
pub fn hear() -> mpsc::UnboundedReceiver<String> {
    let (say, said) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { return };
            if say.send(line).is_err() {
                return;
            }
        }
    });
    said
}

/// Until the person quits, or the installer needs llmrc to end. `url` is the page
/// of the window, and `parent` the process that shows it.
pub async fn run(parent: u32, url: &str, close: &str) -> Result<()> {
    let parent = process(parent);
    keep_output();
    tell(&format!("folder {}", folder()?.display()));
    let mut words = hear();
    let mut sharing = Sharing::default();
    let mut told_shared = None;
    let mut every = tokio::time::interval(Duration::from_secs(1));
    let closing = config::asked_to_end(close);
    tokio::pin!(closing);
    loop {
        let word = tokio::select! {
            w = words.recv() => match w {
                Some(w) => w,
                None => break,
            },
            () = &mut closing => {
                tell("quit");
                break;
            }
            _ = every.tick() => String::new(),
        };
        match &*word {
            "show" => tell(&format!("open {url}")),
            "share" => sharing.wanted = true,
            "stop" => {
                sharing.wanted = false;
                tokio::spawn(async {
                    if let Err(e) = owner::stop_sharing().await {
                        let why = told(&e);
                        tokio::task::spawn_blocking(move || complain(&why));
                    }
                });
            }
            _ => {}
        }
        if let Err(e) = sharing.look() {
            eprintln!("cannot share this computer: {e:#}");
        }
        // If that cannot be told, leave the icon as it is.
        if let Ok(shared) = host::running()
            && told_shared != Some(shared)
        {
            tell(if shared { "shared" } else { "not shared" });
            told_shared = Some(shared);
        }
    }
    sharing.end().await;
    // The installer replaces that program next.
    if let Some(p) = parent {
        // SAFETY: the handle is open for as long as `p` lives, which goes along.
        let gone = move || unsafe { WaitForSingleObject(p.as_raw_handle(), 10_000) };
        if tokio::task::spawn_blocking(gone).await? != WAIT_OBJECT_0 {
            eprintln!("the window does not close");
        }
    }
    Ok(())
}

fn process(id: u32) -> Option<OwnedHandle> {
    // SAFETY: takes numbers, and what it returns is ours to close.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, id);
        (!h.is_null()).then(|| OwnedHandle::from_raw_handle(h))
    }
}

#[derive(Default)]
struct Sharing {
    wanted: bool,
    host: Option<Child>,
    /// When it last failed.
    failed: Option<Instant>,
}

impl Sharing {
    /// Starts it if it should run, also after a failure. It was told to stop if it
    /// ended well, or if it no longer starts at login.
    fn look(&mut self) -> Result<()> {
        if let Some(h) = &mut self.host
            && let Some(ended) = h.try_wait()?
        {
            self.host = None;
            if ended.success() {
                self.wanted = false;
            } else {
                self.failed = Some(Instant::now());
            }
        }
        let wait = self.failed.is_some_and(|at| at.elapsed() < AGAIN);
        if !self.wanted || wait || self.host.is_some() || host::running()? {
            return Ok(());
        }
        if !service::installed()? {
            self.wanted = false;
            return Ok(());
        }
        let mut c = Command::new(service::exe()?);
        c.args(["host", "--service", "--tied"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        // So that one that cannot start is not tried every second.
        self.failed = Some(Instant::now());
        self.host = Some(tokio::process::Command::from(c).spawn()?);
        Ok(())
    }

    async fn end(&mut self) {
        let Some(h) = &mut self.host else { return };
        // It ends once this is closed, and gives commands time to end too.
        drop(h.stdin.take());
        if tokio::time::timeout(Duration::from_secs(12), h.wait())
            .await
            .is_err()
        {
            let _ = h.kill().await;
        }
    }
}
