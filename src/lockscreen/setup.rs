//! Switching it on and off. Like the private network, but a program of its own
//! in a folder of its own: either can be switched, updated or removed without
//! the other noticing.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Subcommand;

use super::{client::NAME, serve, show, wire::VERSION};
use crate::admin::{self, Part, elevate, pipe, retry, system, task};

pub const PART: Part = Part {
    command: "lockscreen",
    what: "the lock screen helper",
    folder,
};

const TASK: &str = "llmrc-lockscreen";

#[derive(Subcommand)]
pub enum Lockscreen {
    /// Let those who may see or control this computer also do so while it is
    /// locked
    On,
    /// Undo that
    Off,
    /// The part of `on` that runs as administrator
    #[command(hide = true)]
    Install {
        #[arg(long)]
        user: String,
        /// It has a window of its own: keep that open after an error
        #[arg(long)]
        window: bool,
    },
    /// The part of `off` that runs as administrator
    #[command(hide = true)]
    Remove {
        #[arg(long)]
        window: bool,
    },
    /// The helper itself
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        user: String,
    },
    /// What the helper starts for each connection
    #[command(hide = true)]
    Show {
        #[arg(long)]
        user: String,
    },
}

pub fn command(what: Lockscreen) -> Result<()> {
    match what {
        Lockscreen::On => turn_on(),
        Lockscreen::Off => turn_off(),
        Lockscreen::Install { user, window } => admin::show_error(install(&user), window),
        Lockscreen::Remove { window } => admin::show_error(remove(), window),
        Lockscreen::Serve { user } => serve::run(&user),
        Lockscreen::Show { user } => show::run(&user),
    }
}

/// As the window shows it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Off,
    On,
    /// On, but this llmrc no longer understands it.
    Old,
    /// On for another user of this computer.
    Other,
}

pub fn state() -> Result<State> {
    Ok(match PART.owner()? {
        None => State::Off,
        Some(who) if who != system::user()? => State::Other,
        // One without a version was not installed completely.
        Some(_) => match std::fs::read_to_string(version_file()?) {
            Ok(v) if v == VERSION.to_string() => State::On,
            Ok(_) => State::Old,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::Old,
            Err(e) => return Err(e).context("cannot tell which lock screen helper is on"),
        },
    })
}

fn folder() -> Result<PathBuf> {
    Ok(system::program_files()?.join("llmrc-lockscreen"))
}

fn version_file() -> Result<PathBuf> {
    Ok(folder()?.join("version"))
}

fn turn_on() -> Result<()> {
    println!(
        "This lets the computers that may see or control this one also do so while it is locked, and when nobody is signed in.\n\
         Windows shows its lock screen only to programs of its own, so a small helper is installed that starts with the computer. That takes administrator rights, this one time."
    );
    if system::is_admin()? {
        install(&system::user()?)?;
    } else {
        elevate(&["lockscreen", "install", "--user", &system::user()?])?;
    }
    println!(
        "This computer can now also be used while it is locked. Undo with: llmrc lockscreen off"
    );
    Ok(())
}

fn turn_off() -> Result<()> {
    // Also looks for what an interrupted `on` may have left.
    if !folder()?.exists() && !task::registered(TASK) {
        println!("The lock screen helper was not on.");
        return Ok(());
    }
    println!("This removes the lock screen helper. That takes administrator rights.");
    if system::is_admin()? {
        remove()?;
    } else {
        elevate(&["lockscreen", "remove"])?;
    }
    println!("This computer can no longer be seen or used while it is locked.");
    Ok(())
}

fn install(user: &str) -> Result<()> {
    PART.check(user)?;
    if let Err(e) = try_install(user) {
        // Half of it is of no use to anyone.
        return Err(match remove() {
            Ok(()) => e,
            Err(left) => e.context(format!("some parts are left behind ({left:#}), because")),
        });
    }
    Ok(())
}

fn stop() -> Result<()> {
    task::stop(TASK, &PART).context("the lock screen helper does not stop")
}

fn try_install(user: &str) -> Result<()> {
    stop()?;
    PART.copy(user)?;
    system::put(&version_file()?, VERSION.to_string().as_bytes(), false)?;
    let what = "llmrc on the lock screen";
    task::start(
        TASK,
        &PART,
        what,
        &format!("lockscreen serve --user {user}"),
    )?;
    // It is only on when the helper really runs.
    pipe::started(NAME, &PART)
}

fn remove() -> Result<()> {
    if !system::is_admin()? {
        anyhow::bail!("this needs administrator rights. Use: llmrc lockscreen off");
    }
    stop()?;
    task::forget(TASK)?;
    retry(|| system::remove_folder(&folder()?))
}
