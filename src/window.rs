//! The llmrc window: the everyday things, by clicking. It is a page, in a window of
//! our own or of the browser, and this program does what its buttons say.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use clap::Subcommand;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    sync::{Mutex, Notify, mpsc},
};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    admin::Part,
    config,
    door::Door,
    group, host, owner,
    proto::*,
    service, skill, status, update,
    view::{self, View},
    vnet,
};

#[cfg(windows)]
use crate::{app, lockscreen};

const PAGE: &str = include_str!("window.html");
/// Held, together with others, by every open window.
const LOCK: &str = "window.lock";
/// Held, together with others, by every open page. The icon next to the clock has
/// the lock above, but not this one.
const PAGE_LOCK: &str = "page.lock";
/// Exists while the installer waits for all windows to close.
const CLOSE: &str = "window.close";
/// More than any request of the page needs.
const MAX_ASK: usize = 16 * 1024;

#[derive(Subcommand)]
pub enum Installer {
    /// End everything that uses the program file. The exit code is 10 if this
    /// computer was shared
    Close,
    /// Share again after an update, if this computer starts sharing by itself
    Start,
    /// Keep this installer for the owner's other computers, if it has a seal
    Keep { file: std::path::PathBuf },
    /// Put the guide for AI agents where Claude Code finds it
    Skill {
        /// Take it away again
        #[arg(long)]
        off: bool,
    },
    /// Undo everything llmrc set up outside its own folders
    Remove,
}

pub async fn installer(what: Installer) -> Result<i32> {
    match what {
        Installer::Close => {
            // First, as sharing may end with the window.
            let shared = host::running()?;
            close_all().await?;
            host::quit().await?;
            return Ok(if shared { 10 } else { 0 });
        }
        Installer::Start => {
            if !service::installed()? {
                bail!("this computer was shared by hand, so it does not start again by itself");
            }
            service::install()?;
        }
        Installer::Keep { file } => {
            update::keep_file(&file)?;
        }
        Installer::Skill { off: false } => skill::add()?,
        Installer::Skill { off: true } => skill::remove()?,
        Installer::Remove => {
            // All of it, even if a part fails.
            let done = [
                close_all().await,
                owner::stop_sharing().await.map(|_| ()),
                remove(&vnet::PART, || vnet::command(vnet::Network::Off)),
                #[cfg(windows)]
                remove(&lockscreen::PART, || {
                    lockscreen::command(lockscreen::Lockscreen::Off)
                }),
                update::forget(),
                skill::remove(),
                #[cfg(windows)]
                app::forget().await,
            ];
            let failed = done.into_iter().filter_map(Result::err);
            let failed: Vec<_> = failed.map(|e| told(&e)).collect();
            if !failed.is_empty() {
                bail!("{}", failed.join("\n"));
            }
        }
    }
    Ok(0)
}

/// Only what this user switched on.
fn remove(part: &Part, off: impl FnOnce() -> Result<()>) -> Result<()> {
    if part.is_on_for_us()? { off() } else { Ok(()) }
}

fn lock_file(name: &str) -> Result<std::fs::File> {
    config::private_file(&config::dir()?.join(name), true)
}

/// Does a window of llmrc run on this computer, or its icon?
fn is_open() -> Result<bool> {
    held(LOCK)
}

/// Can somebody see a window of llmrc on this computer?
#[cfg(windows)]
pub fn is_shown() -> Result<bool> {
    held(PAGE_LOCK)
}

fn held(lock: &str) -> Result<bool> {
    match lock_file(lock)?.try_lock() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

pub async fn close_all() -> Result<()> {
    if !config::ask_to_end(CLOSE, || Ok(!is_open()?)).await? {
        bail!("a window of llmrc does not close");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Ask {
    id: u64,
    #[serde(flatten)]
    what: What,
}

/// What the buttons do.
#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
enum What {
    Share,
    StopSharing,
    /// For one more computer of the owner's own.
    Code,
    Add {
        code: String,
        mine: bool,
    },
    View {
        computer: String,
    },
    Allow {
        computer: String,
        on: bool,
    },
    /// Out of the group, everywhere.
    Remove {
        computer: String,
    },
    /// Somebody else's computer.
    Forget {
        computer: String,
    },
    /// Somebody else's device that may use this computer.
    TurnAway {
        device: String,
    },
    /// Whether this computer can also be used while it is locked.
    #[cfg(windows)]
    Lockscreen {
        on: bool,
    },
    /// After another computer took this one out of the group.
    StartAfresh,
    CheckForUpdates,
    /// To the version on the button.
    Update {
        version: String,
    },
    /// A helper that is older than this program.
    Renew {
        helper: String,
    },
}

struct Window {
    door: Door,
    /// One change at a time, also after a double click. Another window is another
    /// program: as with the command line, only the files are locked against it.
    busy: Mutex<()>,
    changed: Notify,
    /// A copy is held by every open page, running request and live desktop.
    /// Without any, nobody needs this program any more.
    used: Arc<()>,
    /// A page was open at some time, however short.
    opened: AtomicBool,
    updates: update::Updates,
    /// The process that shows our pages in windows of its own.
    app: Option<u32>,
}

pub async fn run(open: bool) -> Result<()> {
    #[cfg(windows)]
    if open && let Some(program) = app::program()? {
        return app::start(&program, &[]);
    }
    serve(open, None).await
}

/// For `llmrc-window.exe`, which has no terminal to show an error in.
#[cfg(windows)]
pub async fn run_app(by: u32) -> Result<()> {
    let done = serve(false, Some(by)).await;
    if let Err(e) = &done {
        crate::popup::complain(&told(e));
    }
    done
}

async fn serve(open: bool, app: Option<u32>) -> Result<()> {
    // Elsewhere other users can see what a browser is started with. Whoever gets
    // in first could give themselves lasting control, and closing the window when
    // the real browser arrives would come too late. So the owner opens it.
    let open = open && cfg!(windows);
    let lock = lock_file(LOCK)?;
    lock.lock_shared()?;
    config::delete(&[CLOSE])?;
    let (door, listener) = Door::open(open).await?;
    let w = Arc::new(Window {
        door,
        busy: Mutex::default(),
        changed: Notify::new(),
        used: Arc::default(),
        opened: AtomicBool::new(false),
        updates: update::Updates::new(),
        app,
    });
    if open {
        open_window(&w.door)?;
    } else if app.is_none() {
        println!("llmrc window: {}", w.door.url());
        println!("Open it on this computer.");
    }
    let accept = async {
        loop {
            let (tcp, _) = listener.accept().await?;
            let w = w.clone();
            tokio::spawn(async move {
                if let Err(e) = page(tcp, w).await {
                    eprintln!("window: {}", told(&e));
                }
            });
        }
    };
    // It ends by itself, unless it is there for the icon next to the clock.
    let unused = async {
        let mut quiet = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            quiet = if Arc::strong_count(&w.used) > 1 {
                0
            } else {
                quiet + 1
            };
            // Time for a browser that still has to start; later for a reload.
            let opened = w.opened.load(Relaxed);
            if quiet >= if opened { 5 } else { 120 } {
                return opened;
            }
        }
    };
    tokio::select! {
        r = accept => r,
        () = w.updates.run() => unreachable!("it never ends"),
        e = w.door.forced("Open llmrc again") => Err(e),
        _ = config::asked_to_end(CLOSE), if app.is_none() => Ok(()),
        r = for_app(&w) => r,
        _ = tokio::signal::ctrl_c() => Ok(()),
        opened = unused, if app.is_none() => if opened || !open {
            Ok(())
        } else {
            Err(fail("NO_BROWSER", "the llmrc window did not open. It needs a web browser, such as Microsoft Edge"))
        },
    }
}

#[cfg(windows)]
async fn for_app(w: &Window) -> Result<()> {
    match w.app {
        Some(by) => app::run(by, &w.door.url(), CLOSE).await,
        None => std::future::pending().await,
    }
}

#[cfg(not(windows))]
async fn for_app(_: &Window) -> Result<()> {
    std::future::pending().await
}

async fn page(tcp: TcpStream, w: Arc<Window>) -> Result<()> {
    let Some(ws) = w.door.enter(tcp, PAGE).await? else {
        return Ok(());
    };
    let shown = lock_file(PAGE_LOCK)?;
    shown.lock_shared()?;
    let _used = w.used.clone();
    w.opened.store(true, Relaxed);
    let (mut out, mut inn) = ws.split();
    let (say, mut said) = mpsc::channel::<Value>(16);
    let send = async {
        while let Some(v) = said.recv().await {
            out.send(Message::text(v.to_string())).await?;
        }
        anyhow::Ok(())
    };
    let watch = async {
        if w.app.is_some() {
            say.send(json!({ "app": true })).await?;
        }
        let mut last = Value::Null;
        loop {
            let now = match status::status().await {
                Ok(s) => json!({ "status": s }),
                // Never an empty list: that would say there is nobody.
                Err(e) => json!({ "broken": told(&e) }),
            };
            if now != last {
                say.send(now.clone()).await?;
                last = now;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                _ = w.changed.notified() => {}
            }
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    };
    let updates = async {
        let mut changes = w.updates.changes();
        loop {
            say.send(json!({ "update": changes.next().await? })).await?;
        }
        #[allow(unreachable_code)]
        anyhow::Ok(())
    };
    let hear = async {
        // An error here only means the window was closed.
        while let Some(Ok(m)) = inn.next().await {
            let Message::Text(t) = m else { continue };
            if t.len() > MAX_ASK {
                bail!("a request is too long");
            }
            let ask: Ask = serde_json::from_str(&t)?;
            let (w, say) = (w.clone(), say.clone());
            tokio::spawn(async move {
                let _used = w.used.clone();
                let answer = match act(&w, ask.what).await {
                    Ok(v) => json!({ "id": ask.id, "ok": v }),
                    Err(e) => json!({ "id": ask.id, "error": Fail::from_error(e) }),
                };
                w.changed.notify_waiters();
                // The window may be closed by now.
                let _ = say.send(answer).await;
            });
        }
        Ok(())
    };
    tokio::select! { r = send => r, r = watch => r, r = updates => r, r = hear => r }
}

async fn act(w: &Arc<Window>, what: What) -> Result<Value> {
    if let What::View { computer } = what {
        let view = View::open(&computer, 1920, 30, true).await?;
        let url = view.show(w.app.is_some())?;
        let used = w.used.clone();
        tokio::spawn(async move {
            let _used = used;
            // Why it ended is shown in its own page.
            if let Err(e) = view::until_closed(view).await {
                eprintln!("viewer: {}", told(&e));
            }
        });
        return Ok(json!({ "url": url }));
    }
    // These take long, and have a lock of their own.
    match what {
        What::CheckForUpdates => return w.updates.check().await.map(|()| Value::Null),
        What::Update { version } => {
            return w.updates.install(&version).await.map(|()| Value::Null);
        }
        _ => {}
    }
    let _one = w.busy.lock().await;
    Ok(match what {
        What::View { .. } | What::CheckForUpdates | What::Update { .. } => {
            unreachable!("handled above")
        }
        What::Renew { helper } => {
            tokio::task::spawn_blocking(move || update::renew(&helper)).await??;
            w.updates.look_at_helpers().await;
            Value::Null
        }
        What::Share => {
            let note = owner::share().await?;
            json!({ "note": note })
        }
        What::StopSharing => {
            owner::stop_sharing().await?;
            Value::Null
        }
        What::Code => {
            if !host::running()? {
                return Err(fail("NOT_SHARED", "share this computer first"));
            }
            let code = owner::new_code(&[])?;
            // By this the page knows it again in what it hears later.
            let key = code.key().public().to_string();
            json!({ "code": code.to_string(), "key": key, "seconds": owner::CODE_LIFE })
        }
        What::Add { code, mine } => {
            // People copy the whole line.
            let mut words = code.split_whitespace();
            let code = words.find(|w| w.starts_with("llmrc-")).unwrap_or(&code);
            let a = owner::add(code, None, Some(mine), || Ok(mine)).await?;
            json!({ "name": a.name, "ours": a.ours, "other_relay": a.other_relay })
        }
        What::Allow { computer, on } => {
            if on {
                owner::allow(&computer, ALL_SCOPES.to_vec())?;
            } else {
                config::revoke_device(&owner::in_group(&computer)?.device)?;
            }
            Value::Null
        }
        What::Remove { computer } => {
            let done = owner::remove(&computer).await?;
            json!({
                "missed": done.missed,
                "only_here": done.only_here,
                "twins": done.twins,
                "brought": done.brought,
            })
        }
        What::Forget { computer } => {
            if owner::in_group(&computer).is_ok() || !config::forget_host(&computer)? {
                bail!("{computer} is not somebody else's computer");
            }
            Value::Null
        }
        What::TurnAway { device } => {
            config::revoke_device(&device)?;
            Value::Null
        }
        #[cfg(windows)]
        What::Lockscreen { on } => {
            let what = if on {
                lockscreen::Lockscreen::On
            } else {
                lockscreen::Lockscreen::Off
            };
            // It waits for the owner's answer to Windows.
            tokio::task::spawn_blocking(|| lockscreen::command(what)).await??;
            Value::Null
        }
        What::StartAfresh => {
            let me = config::key("host")?.public().to_string();
            if !group::load()?.was_removed(&me) {
                bail!("this computer was not removed from its group");
            }
            json!({ "missed": owner::leave().await? })
        }
    })
}

/// Every Windows has Edge, which can show a page in a window of its own,
/// without tabs and an address bar.
fn open_window(door: &Door) -> Result<()> {
    if cfg!(windows) {
        for var in ["ProgramFiles(x86)", "ProgramFiles"] {
            let Some(dir) = std::env::var_os(var) else {
                continue;
            };
            let edge = std::path::Path::new(&dir).join(r"Microsoft\Edge\Application\msedge.exe");
            let started = std::process::Command::new(edge)
                .arg(format!("--app={}", door.first_url()))
                .args(["--window-size=520,760", "--no-first-run"])
                .spawn();
            if started.is_ok() {
                return Ok(());
            }
        }
    }
    door.open_browser()
}
