mod admin;
#[cfg(windows)]
mod app;
mod client;
mod config;
mod desktop;
mod door;
mod files;
mod group;
mod host;
mod limits;
mod links;
#[cfg(any(windows, test))]
mod lockscreen;
mod net;
mod ops;
mod owner;
mod pass;
#[cfg(windows)]
mod popup;
mod private;
mod proto;
mod router;
mod service;
mod skill;
mod status;
mod term;
mod tree;
mod tty;
mod update;
mod view;
mod vnet;
mod window;

use std::{
    io::{BufRead, Read},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use proto::*;
use serde::{Deserialize, Serialize};

/// Control another computer: commands, files, ports and its desktop.
///
/// On the computer to control:   llmrc up
/// On the one you control from:  llmrc add <code>
#[derive(Parser)]
#[command(version, verbatim_doc_comment)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    // ---- on the computer being controlled ----
    /// Share this computer now and every time you log in, and print a code
    Up {
        #[command(flatten)]
        grant: Grant,
    },
    /// Stop sharing this computer and do not start again at login
    Down,
    /// Share this computer until this window is closed
    Host {
        /// Started by itself, so do not print a code nobody asked for
        #[arg(long, hide = true)]
        service: bool,
        /// End when standard input is closed, as whoever started it has ended
        #[arg(long, hide = true)]
        tied: bool,
    },
    /// Print a one-time code that lets one more computer in
    Pair {
        #[command(flatten)]
        grant: Grant,
    },
    /// List the computers allowed to control this one
    Devices,
    /// Let another of your computers control this one
    Allow {
        computer: String,
        /// Limit what it may do (default: everything)
        #[arg(long, value_enum, value_delimiter = ',')]
        only: Vec<Scope>,
    },
    /// Stop a computer from controlling this one, at once
    Revoke { device: String },
    /// Emergency stop: cut everyone off, end their commands, let nobody in
    Stop,
    /// Allow access again after `stop`
    Resume,
    /// Use a relay when nothing else works: none, default (iroh's public ones)
    /// or a URL
    Relay { relay: Option<String> },
    /// A private address for this computer that any program can use: on or off
    Network {
        #[command(subcommand)]
        what: vnet::Network,
    },
    /// Whether this computer can also be seen and used while it is locked: on or
    /// off
    #[cfg(windows)]
    Lockscreen {
        #[command(subcommand)]
        what: lockscreen::Lockscreen,
    },
    /// Looks after the private network card. The system starts this
    #[command(hide = true)]
    Netd {
        #[arg(long)]
        user: String,
    },

    /// Whether to ask your router to let your other computers in, so that you
    /// need not open a port yourself (UPnP, NAT-PMP or PCP)
    Router { setting: OnOff },

    // ---- on the computer you control from ----
    /// Add a computer using the code it printed. Use `-` to type or pipe the
    /// code in, so that other users of this computer cannot see it
    Add {
        code: String,
        #[arg(long)]
        name: Option<String>,
        /// It is your own: it joins your group, without asking
        #[arg(long)]
        mine: bool,
        /// It is somebody else's: control it, but tell it nothing of your
        /// other computers
        #[arg(long, conflicts_with = "mine")]
        not_mine: bool,
    },
    /// Take a lost or old computer out of your group, everywhere and for good
    Remove { computer: String },
    /// Take this computer out of the group and give it a fresh identity
    Leave,
    /// Forget somebody else's computer
    Forget { host: String },
    /// Check that a computer answers, and how it is reached
    Ping { host: String },
    /// Run a command. One quoted argument goes to the remote shell; several run
    /// exactly as given
    Exec(ExecArgs),
    /// Rejoin a command by its id, list commands, or stop one
    Op {
        host: String,
        op: Option<String>,
        /// Stop it instead of following it
        #[arg(long)]
        kill: bool,
    },
    /// Open a terminal that survives dropped connections (Ctrl+] to leave)
    Shell {
        host: String,
        #[arg(long, default_value = "main")]
        session: String,
    },
    /// Copy one file: `cp a.txt office:Desktop/` or `cp office:b.txt .`
    Cp { from: String, to: String },
    /// Reach a port on or through that computer: 5432, 8080:80 or 8080:nas:80
    Forward { host: String, port: String },
    /// Watch the desktop live in a browser, and take control if needed
    View {
        host: String,
        /// Largest picture width
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 30)]
        fps: u32,
        /// Only print the address
        #[arg(long)]
        no_open: bool,
    },
    /// Save a picture of the screen
    Shot {
        host: String,
        #[command(flatten)]
        shot: ShotArgs,
    },
    /// Click at a position in the last picture
    Click {
        host: String,
        x: f64,
        y: f64,
        #[arg(long, value_enum, default_value = "left")]
        button: Button,
        #[arg(long)]
        double: bool,
        #[command(flatten)]
        after: After,
    },
    /// Move the mouse to a position in the last picture
    Move {
        host: String,
        x: f64,
        y: f64,
        #[command(flatten)]
        after: After,
    },
    /// Drag from one position to another
    Drag {
        host: String,
        x: f64,
        y: f64,
        x2: f64,
        y2: f64,
        #[command(flatten)]
        after: After,
    },
    /// Scroll at a position. Positive is down and right
    #[command(allow_negative_numbers = true)]
    Scroll {
        host: String,
        x: f64,
        y: f64,
        down: i32,
        #[arg(default_value_t = 0)]
        right: i32,
        #[command(flatten)]
        after: After,
    },
    /// Type text. Use `-` to read it from standard input
    Type {
        host: String,
        text: String,
        #[command(flatten)]
        after: After,
    },
    /// Press a key or shortcut such as enter or ctrl+shift+t
    Key {
        host: String,
        keys: String,
        #[command(flatten)]
        after: After,
    },
    /// Do several actions in one go, one per line on standard input
    Do {
        host: String,
        #[command(flatten)]
        after: After,
    },
    /// Do the everyday things by clicking. Opens a window on Windows; elsewhere
    /// prints an address to open
    Window {
        /// Only print the address
        #[arg(long)]
        no_open: bool,
        /// Started by this process, which shows the window and the icon
        #[cfg(windows)]
        #[arg(long, hide = true)]
        app: Option<u32>,
    },
    /// Put the newest version on this computer, from another one of yours
    Update(update::Update),
    /// What the Windows installer needs done
    #[command(hide = true)]
    Installer {
        #[command(subcommand)]
        what: window::Installer,
    },
    /// Print the guide for AI agents
    Skill,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Args)]
struct Grant {
    /// For somebody else's computer: limit what it may do. It will not see your
    /// other computers. (Default: everything, for a computer of your own)
    #[arg(long, value_enum, value_delimiter = ',')]
    allow: Vec<Scope>,
}

#[derive(Args)]
struct ExecArgs {
    host: String,
    /// Stop the command after this many seconds
    #[arg(long)]
    timeout: Option<u64>,
    /// Folder to run in (default: home)
    #[arg(long)]
    cwd: Option<String>,
    /// Start it and return its id without waiting
    #[arg(long)]
    detach: bool,
    /// Pass standard input to the command
    #[arg(long)]
    stdin: bool,
    /// Keep trying to reconnect for this many seconds, up to 1800
    // The host forgets a command an hour after it ends; stay well below that.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(..=1800))]
    patience: u64,
    #[arg(trailing_var_arg = true, required = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Args)]
struct ShotArgs {
    /// Where to save it; .png or .jpg
    #[arg(short, long)]
    out: Option<PathBuf>,
    /// Largest width of the picture
    #[arg(long, default_value_t = 1280)]
    width: u32,
    /// Zoom in on x,y,width,height, measured in the last full picture
    #[arg(long, value_delimiter = ',')]
    region: Option<Vec<f64>>,
}

#[derive(Args)]
struct After {
    /// Then wait for the screen to settle and take a picture
    #[arg(long)]
    shot: bool,
    /// Where to save that picture
    #[arg(short, long, requires = "shot")]
    out: Option<PathBuf>,
}

pub fn random_id() -> String {
    let k = iroh::SecretKey::generate().to_bytes();
    data_encoding::BASE32_NOPAD.encode(&k[..10]).to_lowercase()
}

fn main() -> ExitCode {
    // First, while there is one thread.
    #[cfg(unix)]
    files::learn_mask();
    #[cfg(windows)]
    desktop::prepare();
    let cli = Cli::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    let code = rt
        .block_on(async { run(cli.cmd).await })
        .unwrap_or_else(|e| {
            eprintln!("error: {}", told(&e));
            1
        });
    // Do not wait for a keyboard read that will never finish.
    rt.shutdown_background();
    let byte = exit_byte(code);
    if i32::from(byte) != code {
        eprintln!("llmrc: the exit code was {code}, which does not fit here; using {byte}");
    }
    ExitCode::from(byte)
}

/// Windows programs use exit codes that do not fit in a byte. A failure must
/// never be cut down to 0, which means success.
fn exit_byte(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}

async fn run(cmd: Option<Cmd>) -> Result<i32> {
    match cmd {
        None => status::print().await?,
        Some(Cmd::Up { grant }) => {
            let note = owner::share().await?;
            println!(
                "This computer is now shared, and will be each time you log in. Undo with: llmrc down"
            );
            if let Some(n) = note {
                println!("{n}.");
            }
            pair(&grant)?;
        }
        Some(Cmd::Down) => {
            let (started_itself, was_running) = owner::stop_sharing().await?;
            println!(
                "{}",
                if started_itself {
                    "No longer starts by itself."
                } else {
                    "It was not set to start by itself."
                }
            );
            if was_running {
                println!("This computer is no longer shared.");
            }
        }
        Some(Cmd::Host { service, tied }) => {
            let first_time = config::peers()?.is_empty();
            let ready = || {
                if first_time && !service {
                    pair(&Grant { allow: vec![] })
                } else {
                    Ok(())
                }
            };
            host::run(ready, tied).await?;
        }
        Some(Cmd::Pair { grant }) => pair(&grant)?,
        Some(Cmd::Devices) => {
            let all = owner::devices()?;
            if all.is_empty() {
                println!("No devices are allowed in.");
            }
            for (id, name, may) in all {
                println!("{name}  {}  {}", &id[..10], scopes(&may));
            }
        }
        Some(Cmd::Revoke { device }) => {
            println!("Removed {}.", owner::revoke(&device)?);
        }
        Some(Cmd::Stop) => {
            config::set_stopped(true)?;
            println!("Stopped. Nobody can connect until you run: llmrc resume");
        }
        Some(Cmd::Resume) => {
            config::set_stopped(false)?;
            println!("Computers you allowed can connect again.");
        }
        Some(Cmd::Relay { relay: None }) => println!("{}", config::relay()?),
        Some(Cmd::Relay { relay: Some(r) }) => {
            config::set_relay(&r)?;
            println!(
                "Saved. Restart llmrc here (llmrc down, then llmrc up), and choose the same on your other computers. Guests need a new code."
            );
        }
        Some(Cmd::Router { setting }) => {
            config::set_router_off(setting == OnOff::Off)?;
            println!("Saved. Restart llmrc here for it to take effect: llmrc down, then llmrc up.");
        }
        Some(Cmd::Allow { computer, only }) => {
            let scopes = owner::everything_or(&only);
            let by = owner::allow(&computer, scopes.clone())?;
            println!(
                "{computer} may now control this computer: {}. Undo with: llmrc revoke {computer}",
                self::scopes(&scopes)
            );
            if let Some(by) = by {
                println!("It was not added here, but introduced by {by}.");
            }
        }
        Some(Cmd::Remove { computer }) => {
            let done = owner::remove(&computer).await?;
            if !done.twins.is_empty() {
                println!(
                    "{} went with it: the same computer under another name.",
                    done.twins.join(", ")
                );
            }
            if !done.brought.is_empty() {
                println!("{computer} had introduced others. Take out each one you do not know:");
                for name in &done.brought {
                    println!("  llmrc remove {name}");
                }
            }
            if done.only_here {
                println!(
                    "Removed {computer} from this computer only. This one was itself removed from the group, so the others do not listen to it: run the same there. To join them again, first run here: llmrc leave"
                );
                return Ok(0);
            }
            println!(
                "Removed {computer}. Your other computers will hear of it, now or when they are next on."
            );
            if !done.missed.is_empty() {
                println!(
                    "Not reached yet: {}. They hear it from the others, or when you next use them from here.",
                    done.missed.join(", ")
                );
            }
        }
        Some(Cmd::Leave) => {
            let missed = owner::leave().await?;
            println!(
                "This computer has left the group. To the others it is now a stranger. Guests need a new code from it, and it needs a new code for every computer it controlled."
            );
            if !missed.is_empty() {
                println!(
                    "Not reached: {}. If no other computer tells them, run there: llmrc remove {}",
                    missed.join(", "),
                    config::computer_name()
                );
            }
            if cfg!(windows) {
                println!("To share this computer again: llmrc up");
            }
        }
        Some(Cmd::Add {
            code,
            name,
            mine,
            not_mine,
        }) => add(&code, name, (mine || not_mine).then_some(mine)).await?,
        Some(Cmd::Network { what }) => vnet::command(what)?,
        #[cfg(windows)]
        Some(Cmd::Lockscreen { what }) => lockscreen::command(what)?,
        Some(Cmd::Netd { user }) => vnet::helper::run(&user).await?,
        Some(Cmd::Forget { host }) => {
            if owner::in_group(&host).is_ok() {
                bail!("{host} is one of your group. To take it out: llmrc remove {host}");
            }
            if !config::forget_host(&host)? {
                bail!("no computer called {host:?}");
            }
            println!(
                "Forgot {host}. To also remove this device over there: llmrc revoke {}",
                config::computer_name()
            );
        }
        Some(Cmd::Ping { host }) => {
            let link = net::Link::to(&host).await?;
            // Give a direct path a moment to take over.
            for _ in 0..15 {
                if link.route().starts_with("direct") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            println!(
                "{host}  {}  {}  may: {}",
                link.welcome.os,
                link.route(),
                scopes(&link.welcome.scopes)
            );
            link.close().await;
        }
        Some(Cmd::Exec(a)) => return exec(a).await,
        Some(Cmd::Op {
            host,
            op: None,
            kill: false,
        }) => {
            let all = client::ops(&host).await?;
            if all.is_empty() {
                println!("No commands in the last hour.");
            }
            for o in all {
                let mut state = o
                    .exit
                    .map_or("running".into(), |e| format!("exit {}", e.code));
                if o.left {
                    state += ", left something running";
                }
                println!(
                    "{}  {state}  {}  started {}s ago",
                    o.op,
                    o.label,
                    config::now().saturating_sub(o.started)
                );
            }
        }
        Some(Cmd::Op { op: None, .. }) => bail!("say which command to stop"),
        Some(Cmd::Op {
            host,
            op: Some(op),
            kill: true,
        }) => {
            println!(
                "{}",
                match client::kill(&host, &op).await? {
                    Some(Killed::Stopped) => format!("Stopped {op}."),
                    Some(Killed::Nothing) =>
                        format!("{op} had already ended, and left nothing running."),
                    Some(Killed::StillRunning) => return Err(client::not_stopped(&host, &op)),
                    None => format!("Asked {host} to stop {op}. See: llmrc op {host}"),
                }
            );
        }
        Some(Cmd::Op {
            host,
            op: Some(op),
            kill: false,
        }) => {
            return client::follow(&host, &op, None, Duration::from_secs(60)).await;
        }
        Some(Cmd::Shell { host, session }) => return client::shell(&host, &session).await,
        Some(Cmd::Cp { from, to }) => println!("{}", client::copy(&from, &to).await?),
        Some(Cmd::Forward { host, port }) => client::forward(&host, &port).await?,
        Some(Cmd::View {
            host,
            width,
            fps,
            no_open,
        }) => view::run(&host, width, fps, !no_open).await?,
        Some(Cmd::Shot { host, shot }) => {
            let region = match &shot.region {
                None => [0.0, 0.0, 1.0, 1.0],
                Some(r) => {
                    let [x, y, w, h] = r[..] else {
                        bail!("a region is four numbers: x,y,width,height");
                    };
                    let last = LastShot::load(&host)?;
                    [
                        x / last.width,
                        y / last.height,
                        w / last.width,
                        h / last.height,
                    ]
                }
            };
            picture(&host, vec![], shot.out, shot.width, region, 0).await?;
        }
        Some(Cmd::Click {
            host,
            x,
            y,
            button,
            double,
            after,
        }) => {
            let (x, y) = LastShot::load(&host)?.at(x, y)?;
            act(
                &host,
                vec![Event::Click {
                    x,
                    y,
                    button,
                    count: 1 + u8::from(double),
                }],
                after,
            )
            .await?;
        }
        Some(Cmd::Move { host, x, y, after }) => {
            let (x, y) = LastShot::load(&host)?.at(x, y)?;
            act(&host, vec![Event::Move { x, y }], after).await?;
        }
        Some(Cmd::Drag {
            host,
            x,
            y,
            x2,
            y2,
            after,
        }) => {
            let last = LastShot::load(&host)?;
            let ((x, y), (x2, y2)) = (last.at(x, y)?, last.at(x2, y2)?);
            act(&host, vec![Event::Drag { x, y, x2, y2 }], after).await?;
        }
        Some(Cmd::Scroll {
            host,
            x,
            y,
            down,
            right,
            after,
        }) => {
            let (x, y) = LastShot::load(&host)?.at(x, y)?;
            act(
                &host,
                vec![Event::Scroll {
                    x,
                    y,
                    dx: right,
                    dy: down,
                }],
                after,
            )
            .await?;
        }
        Some(Cmd::Type { host, text, after }) => {
            let text = if text == "-" { script_input()? } else { text };
            act(&host, vec![Event::Text(text)], after).await?;
        }
        Some(Cmd::Key { host, keys, after }) => {
            desktop::parse_combo(&keys)?;
            act(&host, vec![Event::Key(keys)], after).await?;
        }
        Some(Cmd::Do { host, after }) => {
            let events = script(&script_input()?, || LastShot::load(&host))?;
            act(&host, events, after).await?;
        }
        #[cfg(windows)]
        Some(Cmd::Window { app: Some(by), .. }) => window::run_app(by).await?,
        Some(Cmd::Window { no_open, .. }) => window::run(!no_open).await?,
        Some(Cmd::Installer { what }) => return window::installer(what).await,
        Some(Cmd::Update(u)) => update::command(u).await?,
        Some(Cmd::Skill) => print!("{}", skill::GUIDE),
    }
    Ok(0)
}

/// Everything up to `mb` megabytes, or an error if there is more.
fn read_all(from: impl Read, mb: u64) -> Result<Vec<u8>> {
    let mut b = vec![];
    from.take((mb << 20) + 1).read_to_end(&mut b)?;
    if b.len() as u64 > mb << 20 {
        bail!("standard input is limited to {mb} MB here; use `llmrc cp` for files");
    }
    Ok(b)
}

fn script_input() -> Result<String> {
    String::from_utf8(read_all(std::io::stdin(), 1)?).context("standard input is not plain text")
}

fn scopes(s: &[Scope]) -> String {
    if ALL_SCOPES.iter().all(|a| s.contains(a)) {
        return "everything".into();
    }
    s.iter()
        .map(|s| format!("{s:?}").to_lowercase())
        .collect::<Vec<_>>()
        .join(",")
}

fn pair(grant: &Grant) -> Result<()> {
    let ticket = owner::new_code(&grant.allow)?;
    println!("\nOn the computer you want to control this one from, run:\n\n  llmrc add {ticket}\n");
    println!(
        "The code works once, for 10 minutes, and allows: {}.",
        scopes(&owner::everything_or(&grant.allow))
    );
    println!(
        "Never give it to someone who called, messaged or emailed you: it lets them use this computer."
    );
    if grant.allow.is_empty() {
        println!(
            "The two computers will also see your other ones. For somebody else's computer, use: llmrc pair --allow view"
        );
    }
    if !host::running()? && !std::env::args().any(|a| a == "host" || a == "up") {
        println!("This computer is not being shared yet. Start with: llmrc up");
    }
    Ok(())
}

/// The code cannot tell whose the computer is: whoever made it may lie.
fn is_mine() -> Result<bool> {
    use std::io::IsTerminal;
    let mut input = std::io::stdin().lock();
    if !input.is_terminal() {
        return Err(fail(
            "WHOSE",
            "is that computer the owner's own? If so, run this again with --mine: it joins their group, and all of them see each other. If it is somebody else's, use --not-mine",
        ));
    }
    loop {
        print!(
            "Is that computer your own? If so it joins your group, and all your computers see each other. [y/n] "
        );
        std::io::Write::flush(&mut std::io::stdout())?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            bail!("no answer");
        }
        match line.trim().to_lowercase().as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => {}
        }
    }
}

async fn add(code: &str, name: Option<String>, mine: Option<bool>) -> Result<()> {
    let mut line = String::new();
    let code = if code == "-" {
        std::io::stdin()
            .lock()
            .take(64 * 1024)
            .read_line(&mut line)?;
        &line
    } else {
        code
    };
    let a = owner::add(code, name.as_deref(), mine, is_mine).await?;
    let name = a.name;
    println!(
        "Added {name} ({}). You may use: {}.",
        a.os,
        scopes(&a.scopes)
    );
    if let Some(relay) = a.other_relay {
        println!(
            "It uses another relay setting than this computer. To make them the same, run here: llmrc relay {relay}"
        );
    }
    if a.ours {
        if a.cut_short {
            println!(
                "The link broke before it could say which other computers you have. Run any command to try again."
            );
        }
        if a.others > 1 {
            println!(
                "Your group now has {} computers. See them all with: llmrc",
                a.others + 1
            );
        }
        println!(
            "{name} cannot control this computer. If you want that, run here: llmrc allow {name}"
        );
        if net::own_host()?.is_none() {
            println!("To keep in touch with your other computers all the time, run here: llmrc up");
        }
    }
    println!("Try: llmrc exec {name} hostname");
    Ok(())
}

async fn exec(a: ExecArgs) -> Result<i32> {
    let stdin = if a.stdin {
        Some(read_all(std::io::stdin(), 4)?)
    } else {
        None
    };
    let op = random_id()[..8].to_string();
    let spawn = Spawn {
        cmd: a.command,
        cwd: a.cwd,
        timeout: a.timeout,
        stdin,
    };
    if a.detach {
        client::start(&a.host, &op, spawn).await?;
        println!(
            "started: {op}\nfollow: llmrc op {} {op}\nstop: llmrc op {} {op} --kill",
            a.host, a.host
        );
        return Ok(0);
    }
    client::follow(&a.host, &op, Some(spawn), Duration::from_secs(a.patience)).await
}

// ---- pictures and positions ----

/// The size of the last full picture, so positions read off it can be turned
/// into places on the real screen.
#[derive(Serialize, Deserialize)]
struct LastShot {
    width: f64,
    height: f64,
}

impl LastShot {
    fn path(host: &str) -> Result<PathBuf> {
        let dir = config::dir()?.join("shots");
        config::create_private_dir(&dir)?;
        Ok(dir.join(format!("{}.json", config::clean_name(host))))
    }

    fn load(host: &str) -> Result<Self> {
        let b = std::fs::read(Self::path(host)?).map_err(|_| {
            fail(
                "NO_PICTURE",
                format!(
                    "positions are measured in the last picture. Take one first: llmrc shot {host}"
                ),
            )
        })?;
        Ok(serde_json::from_slice(&b)?)
    }

    fn at(&self, x: f64, y: f64) -> Result<(f64, f64)> {
        if !(0.0..self.width).contains(&x) || !(0.0..self.height).contains(&y) {
            return Err(fail(
                "OFF_SCREEN",
                format!(
                    "the last picture is {}x{}; {x},{y} is outside it",
                    self.width, self.height
                ),
            ));
        }
        // Aim for the middle of the pixel.
        Ok(((x + 0.5) / self.width, (y + 0.5) / self.height))
    }
}

async fn act(host: &str, events: Vec<Event>, after: After) -> Result<()> {
    if after.shot {
        return picture(host, events, after.out, 1280, [0.0, 0.0, 1.0, 1.0], 3000).await;
    }
    let (acted, _) = client::act(host, events, None).await?;
    println!(
        "done: {} (sent to the screen; use --shot to see the result)",
        acted.done
    );
    Ok(())
}

async fn picture(
    host: &str,
    events: Vec<Event>,
    out: Option<PathBuf>,
    width: u32,
    region: [f64; 4],
    settle_ms: u64,
) -> Result<()> {
    let out = match out {
        Some(p) => p,
        None => LastShot::path(host)?.with_extension("png"),
    };
    let ext = out
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let jpeg = match ext.as_str() {
        "png" => false,
        "jpg" | "jpeg" => true,
        _ => bail!("the picture name must end in .png or .jpg"),
    };
    let shot = Shot {
        max_width: width,
        region,
        jpeg,
        settle_ms,
    };
    let (acted, bytes) = client::act(host, events, Some(shot)).await?;
    let info = acted.shot.context("no picture arrived")?;
    std::io::Write::write_all(&mut config::private_file(&out, false)?, &bytes)?;
    let full = region == [0.0, 0.0, 1.0, 1.0];
    if full {
        let last = LastShot {
            width: info.width.into(),
            height: info.height.into(),
        };
        std::io::Write::write_all(
            &mut config::private_file(&LastShot::path(host)?, false)?,
            &serde_json::to_vec(&last)?,
        )?;
    }
    if acted.done > 0 {
        println!("done: {}", acted.done);
    }
    if let Some(c) = info.changed {
        println!("screen changed: {}", if c { "yes" } else { "no" });
    }
    if !info.settled {
        println!("still moving: yes");
    }
    println!("picture: {}", std::path::absolute(&out)?.display());
    println!(
        "size: {}x{} (screen {}x{})",
        info.width, info.height, info.screen.0, info.screen.1
    );
    if !full {
        println!("note: zoomed in. Positions still use the last full picture");
    }
    Ok(())
}

/// One action per line, for `llmrc do`. Checked in full before any runs.
fn script(text: &str, last: impl Fn() -> Result<LastShot>) -> Result<Vec<Event>> {
    let mut out = vec![];
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_start();
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let (verb, rest) = line.split_once(' ').unwrap_or((line.trim_end(), ""));
        let event = || -> Result<Event> {
            let nums = || {
                rest.split_whitespace()
                    .map(|n| n.parse::<f64>().ok().filter(|n| n.is_finite()))
                    .collect::<Option<Vec<_>>>()
                    .context("expected numbers")
            };
            let click = |button, count| {
                let n = nums()?;
                let [x, y] = n[..] else {
                    bail!("expected: x y")
                };
                let (x, y) = last()?.at(x, y)?;
                Ok(Event::Click {
                    x,
                    y,
                    button,
                    count,
                })
            };
            Ok(match verb {
                "click" => click(Button::Left, 1)?,
                "doubleclick" => click(Button::Left, 2)?,
                "rightclick" => click(Button::Right, 1)?,
                "move" => {
                    let n = nums()?;
                    let [x, y] = n[..] else {
                        bail!("expected: x y")
                    };
                    let (x, y) = last()?.at(x, y)?;
                    Event::Move { x, y }
                }
                "drag" => {
                    let n = nums()?;
                    let [x, y, x2, y2] = n[..] else {
                        bail!("expected: x y x2 y2")
                    };
                    let l = last()?;
                    let ((x, y), (x2, y2)) = (l.at(x, y)?, l.at(x2, y2)?);
                    Event::Drag { x, y, x2, y2 }
                }
                "scroll" => {
                    let n = nums()?;
                    let [x, y, down] = n[..] else {
                        bail!("expected: x y down")
                    };
                    let (x, y) = last()?.at(x, y)?;
                    Event::Scroll {
                        x,
                        y,
                        dx: 0,
                        dy: down as i32,
                    }
                }
                "type" => Event::Text(rest.into()),
                "key" => {
                    let k = rest.trim();
                    desktop::parse_combo(k)?;
                    Event::Key(k.into())
                }
                "wait" => Event::Wait(rest.trim().parse().context("expected milliseconds")?),
                _ => bail!(
                    "unknown action {verb:?}. Use click, doubleclick, rightclick, move, drag, scroll, type, key or wait"
                ),
            })
        };
        out.push(event().with_context(|| format!("line {}; nothing was done", i + 1))?);
    }
    if out.is_empty() {
        bail!("no actions given");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn last() -> Result<LastShot> {
        Ok(LastShot {
            width: 100.0,
            height: 50.0,
        })
    }

    #[test]
    fn scripts() {
        let got = script(
            "click 10 5\n# note\n\ntype  hi there\nkey ctrl+s\nwait 50",
            last,
        )
        .unwrap();
        assert_eq!(
            got,
            [
                Event::Click {
                    x: 0.105,
                    y: 0.11,
                    button: Button::Left,
                    count: 1
                },
                Event::Text(" hi there".into()),
                Event::Key("ctrl+s".into()),
                Event::Wait(50),
            ]
        );
        for bad in [
            "",
            "click 1",
            "click 100 0",
            "click -1 0",
            "key nope",
            "jump",
            "click a b",
            "click NaN 1",
        ] {
            assert!(script(bad, last).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_failure_never_becomes_success() {
        for (code, byte) in [(0, 0), (7, 7), (255, 255), (256, 1), (-1, 1), (i32::MIN, 1)] {
            assert_eq!(exit_byte(code), byte, "{code}");
        }
    }

    #[test]
    fn long_input_is_refused_not_cut() {
        let input = |n: usize| std::io::Cursor::new(vec![b'x'; n]);
        assert_eq!(read_all(input(1 << 20), 1).unwrap().len(), 1 << 20);
        assert!(read_all(input((1 << 20) + 1), 1).is_err());
    }

    #[test]
    fn command_line_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
