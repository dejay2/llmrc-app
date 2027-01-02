//! Updates, from the owner's own computers and nowhere else.
//!
//! One of them holds the new Windows installer with the owner's seal on it, and
//! gives it to any other that asks. As the seal is checked where it is installed,
//! it does not matter who gives it. Nothing is installed until the owner says so.

#[cfg(windows)]
mod install;
mod seal;
mod store;
mod turn;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, Semaphore, watch},
    task::JoinSet,
};

#[cfg(windows)]
use crate::lockscreen;
use crate::{config, host, net::Link, proto::*, service, vnet};
use seal::{MAX, TRAILER, Version, WINDOWS};
use store::{Held, Pace};
pub use store::{forget, keep_file, offer, send};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Update {
    #[command(subcommand)]
    what: Option<What>,
    /// Only say whether there is a newer version
    #[arg(long)]
    check: bool,
    /// Only take the newer version in, so that this computer can give it to
    /// others, and install nothing
    #[arg(long, conflicts_with = "check")]
    fetch: bool,
}

#[derive(Subcommand)]
enum What {
    /// Give this installer to your other computers when they ask for an update
    Offer { file: PathBuf },
    /// The part that goes on while llmrc itself is replaced
    #[command(hide = true)]
    Install {
        #[arg(long)]
        program: PathBuf,
        #[arg(long)]
        version: String,
        /// Open the llmrc window again afterwards
        #[arg(long)]
        window: bool,
    },
}

/// How many computers to ask at once, and how long to wait for each.
const AT_ONCE: usize = 8;
const TO_ANSWER: Duration = Duration::from_secs(20);
const BETWEEN_CHECKS: Duration = Duration::from_secs(4 * 3600);

// ---- asking the other computers ----

enum Answer {
    Silent,
    /// Its version has never heard of updates.
    Old,
    Holds(Option<Version>),
}

async fn ask(name: &str) -> Answer {
    let work = async {
        let link = Link::to(name).await?;
        let question = async {
            let (_s, mut r) = link.request(&Req::Update).await?;
            read_json::<Reply<Option<Held>>>(&mut r, 4096).await
        };
        let got = question.await;
        link.close().await;
        got
    };
    match tokio::time::timeout(TO_ANSWER, work).await {
        Ok(Ok(Ok(held))) => {
            let fits = held.filter(|h| h.platform == WINDOWS);
            Answer::Holds(fits.and_then(|h| h.version.parse().ok()))
        }
        Ok(Ok(Err(no))) if no.code == "BAD_REQUEST" => Answer::Old,
        _ => Answer::Silent,
    }
}

/// Another computer. Its id is its key, which it cannot change as it likes.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Source {
    name: String,
    id: String,
}

/// A version newer than this program, and who says to hold it.
#[derive(Clone, Debug, PartialEq)]
struct Newer {
    version: Version,
    from: Vec<Source>,
    /// This computer has it already.
    here: bool,
}

/// The ids of those that said to hold an update and did not give it. They are
/// passed over, whatever they say next, or one could hide every real update behind
/// a higher version that it never sends.
#[derive(Default)]
struct Bad {
    /// Did not send it, or not in time. That can happen to anybody.
    failed: HashSet<String>,
    /// Sent something else.
    lied: HashSet<String>,
}

impl Bad {
    fn has(&self, s: &Source) -> bool {
        self.failed.contains(&s.id) || self.lied.contains(&s.id)
    }
}

#[derive(Default)]
struct Known {
    /// What this computer holds itself.
    here: Option<Version>,
    others: Vec<(Source, Version)>,
    /// Who answered, and who did but knows nothing of updates.
    knows: Vec<String>,
    old: Vec<String>,
    /// Passed over, so not asked.
    bad: Vec<String>,
    asked: usize,
}

impl Known {
    fn newest(&self, own: Version, bad: &Bad) -> Option<Newer> {
        let others = || self.others.iter().filter(|(s, _)| !bad.has(s));
        let all = others().map(|(_, v)| *v).chain(self.here);
        let version = all.filter(|v| *v > own).max()?;
        let from = others().filter(|(_, v)| *v == version);
        Some(Newer {
            version,
            from: from.map(|(s, _)| s.clone()).collect(),
            here: self.here == Some(version),
        })
    }
}

/// Asks every computer that this one can connect to.
async fn check(bad: &Bad) -> Result<Known> {
    let me = config::key("host")?.public().to_string();
    let hosts = config::hosts()?;
    let all = hosts.into_iter().map(|(name, h)| Source { name, id: h.id });
    let (passed, ask_these): (Vec<_>, Vec<_>) =
        all.filter(|s| s.id != me).partition(|s| bad.has(s));
    let mut known = Known {
        here: store::held()?.map(|s| s.version),
        bad: passed.into_iter().map(|s| s.name).collect(),
        asked: ask_these.len(),
        ..Known::default()
    };
    let places = Arc::new(Semaphore::new(AT_ONCE));
    let mut all = JoinSet::new();
    for source in ask_these {
        let places = places.clone();
        all.spawn(async move {
            let _place = places.acquire().await;
            let answer = ask(&source.name).await;
            (source, answer)
        });
    }
    while let Some(done) = all.join_next().await {
        match done? {
            (_, Answer::Silent) => {}
            (s, Answer::Old) => known.old.push(s.name),
            (s, Answer::Holds(v)) => {
                known.knows.push(s.name.clone());
                known.others.extend(v.map(|v| (s, v)));
            }
        }
    }
    known.old.sort();
    known.knows.sort();
    known.others.sort();
    Ok(known)
}

// ---- taking it in ----

/// Shown while an update comes in: bytes so far, and all of them.
type Progress<'a> = &'a (dyn Fn(u64, u64) + Sync);

fn lied(name: &str, what: &str) -> anyhow::Error {
    fail(
        "NOT_GENUINE",
        format!("{name} sent something that is not the genuine update, so it is not used: {what}"),
    )
}

async fn fetch(name: &str, version: Version, tell: Progress<'_>) -> Result<Vec<u8>> {
    let late = |_| {
        fail(
            "CUT_SHORT",
            format!("{name} stopped sending the update, or is too slow"),
        )
    };
    // On the heap, as Windows gives the main thread only a small stack.
    let begin = Box::pin(async {
        let link = Link::to(name).await?;
        let version = version.to_string();
        let (s, mut r) = link.request(&Req::SendUpdate { version }).await?;
        let size = read_json::<Reply<u64>>(&mut r, 4096).await?;
        anyhow::Ok((link, s, r, size))
    });
    let work = async {
        let (link, _s, mut r, size) = tokio::time::timeout(TO_ANSWER, begin)
            .await
            .map_err(late)??;
        let rest = async {
            let size = size?;
            if size > MAX || size < TRAILER as u64 {
                return Err(lied(name, "it has an impossible size"));
            }
            let mut got = vec![];
            let mut part = vec![0; 256 * 1024];
            let mut pace = Pace::start();
            loop {
                match pace.keep(r.read(&mut part)).await.map_err(late)?? {
                    Some(n) if (got.len() + n) as u64 > size => {
                        return Err(lied(name, "it is longer than was said"));
                    }
                    Some(n) => {
                        got.extend_from_slice(&part[..n]);
                        pace.moved(n);
                    }
                    None if (got.len() as u64) < size => {
                        return Err(lied(name, "it is shorter than was said"));
                    }
                    None => return Ok(got),
                }
                tell(got.len() as u64, size);
            }
        };
        let got = rest.await;
        link.close().await;
        got
    };
    let out: Result<_> = work.await;
    out.map_err(|e| {
        if e.is::<Fail>() {
            return e;
        }
        fail(
            "CUT_SHORT",
            format!("the link to {name} broke ({})", told(&e)),
        )
    })
}

/// Takes in the version that was asked for, from whoever has it, and keeps it only
/// if it is genuine. The inner errors say why each of them did not give it; they
/// are `bad` from then on. The outer one is the fault of this computer.
async fn get(
    newer: &Newer,
    bad: &mut Bad,
    tell: Progress<'_>,
) -> Result<Result<(), Vec<anyhow::Error>>> {
    let version = newer.version;
    let mut why = vec![];
    if newer.here {
        if tokio::task::spawn_blocking(move || store::has(version)).await?? {
            return Ok(Ok(()));
        }
        why.push(fail(
            "NO_UPDATE",
            format!("the copy of {version} on this computer is gone or was damaged"),
        ));
    }
    for s in &newer.from {
        let name = &s.name;
        let got = match Box::pin(fetch(name, version, tell)).await {
            Ok(b) => tokio::task::spawn_blocking(move || {
                let seal = seal::check(&b)?;
                if seal.version != version || seal.platform != WINDOWS {
                    bail!("it is {} for {}", seal.version, seal.platform);
                }
                Ok(b)
            })
            .await?
            .map_err(|e| lied(name, &Fail::from_error(e).msg)),
            Err(e) => Err(e),
        };
        match got {
            Ok(b) => {
                tokio::task::spawn_blocking(move || store::keep(&b)).await??;
                return Ok(Ok(()));
            }
            Err(e) => {
                let list = if Fail::code_of(&e) == Some("NOT_GENUINE") {
                    &mut bad.lied
                } else {
                    &mut bad.failed
                };
                list.insert(s.id.clone());
                why.push(e);
            }
        }
    }
    Ok(Err(why))
}

/// The one to tell, if there is place for one: a false update matters most.
fn worst(mut all: Vec<anyhow::Error>) -> anyhow::Error {
    let lied = |e: &anyhow::Error| Fail::code_of(e) == Some("NOT_GENUINE");
    match all.iter().position(lied) {
        Some(at) => all.swap_remove(at),
        None => all
            .pop()
            .unwrap_or_else(|| fail("NO_UPDATE", "nobody has that update any more")),
    }
}

// ---- installing ----

/// Why this computer cannot install an update by itself. Empty: it can.
fn by_hand() -> &'static str {
    if !cfg!(all(windows, target_arch = "x86_64")) {
        return "system";
    }
    let beside = std::env::current_exe().map(|p| p.with_file_name("unins000.exe"));
    match beside {
        Ok(p) if p.exists() => "",
        _ => "not installed",
    }
}

fn no_installing() -> Result<()> {
    match by_hand() {
        "" => Ok(()),
        "system" => Err(fail(
            "BY_HAND",
            "only llmrc on Windows updates itself. On this computer, put the new version in place by hand",
        )),
        _ => Err(fail(
            "BY_HAND",
            "this llmrc was not installed with llmrc-setup.exe, so it cannot update itself. Run that once, and it can",
        )),
    }
}

/// Before anything is fetched, and again before it is started.
fn ready_to_install() -> Result<()> {
    no_installing()?;
    // It is ended for the update, and only the owner can start it again: whoever
    // asked for this from another computer would be locked out.
    if host::running()? && !service::installed()? {
        return Err(fail(
            "SHARED_BY_HAND",
            "this computer is shared by hand, with llmrc host, so after an update it would not be shared again. First let it start by itself: llmrc up",
        ));
    }
    Ok(())
}

/// How the last update went, for the window that opens after it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(default)]
struct Report {
    version: String,
    /// What went wrong. Already filled in at the start, in case nobody gets to
    /// write the end.
    error: Option<String>,
    /// What the owner should know about one that worked.
    note: Option<String>,
    at: u64,
    /// It is not over yet, so the rest says nothing. Only `report` sets this.
    going: bool,
}

const REPORT: &str = "update.json";

/// Only while it says something new: a failure until that version is there, and
/// success for a while.
fn report() -> Result<Option<Report>> {
    // Before and after, as it may begin or end in between.
    let before = turn::busy()?;
    let r: Report = config::load(REPORT)?;
    let Ok(version) = r.version.parse::<Version>() else {
        return Ok(None);
    };
    if before || turn::busy()? {
        return Ok(Some(Report {
            version: r.version,
            going: true,
            ..Report::default()
        }));
    }
    let news = match r.error {
        Some(_) => version > Version::own()?,
        None => version == Version::own()? && config::now().saturating_sub(r.at) < 600,
    };
    Ok(news.then_some(r))
}

/// What a copy of llmrc says it is.
fn version_of(program: &Path) -> Result<Version> {
    let mut c = std::process::Command::new(program);
    c.arg("--version").stdin(std::process::Stdio::null());
    #[cfg(windows)]
    install::no_window(&mut c);
    let out = c.output()?;
    let said = String::from_utf8_lossy(&out.stdout);
    let version = said.trim().strip_prefix("llmrc ");
    version.context("it does not say its version")?.parse()
}

// ---- helpers that run as administrator ----

/// A part of llmrc that the owner switched on and that runs as administrator. It
/// is a copy of the program, so an update does not reach it.
struct Helper {
    name: &'static str,
    what: &'static str,
    /// Renews it on the command line.
    command: &'static str,
    is_on: fn() -> Result<bool>,
    program: fn() -> Result<PathBuf>,
    renew: fn() -> Result<()>,
}

const HELPERS: &[Helper] = &[
    Helper {
        name: "network",
        what: "private network",
        command: "llmrc network on",
        is_on: || vnet::PART.is_on_for_us(),
        program: || vnet::PART.program(),
        renew: || vnet::command(vnet::Network::On),
    },
    #[cfg(windows)]
    Helper {
        name: "lockscreen",
        what: "lock screen",
        command: "llmrc lockscreen on",
        is_on: || lockscreen::PART.is_on_for_us(),
        program: || lockscreen::PART.program(),
        renew: || lockscreen::command(lockscreen::Lockscreen::On),
    },
];

/// One that is older than this program.
#[derive(Serialize, Clone, PartialEq)]
struct Stale {
    name: &'static str,
    what: &'static str,
    command: &'static str,
    version: String,
}

fn stale() -> Result<Vec<Stale>> {
    Ok(older(HELPERS, Version::own()?))
}

/// One that cannot be asked does not hide the others, nor stop an update.
fn older(helpers: &[Helper], own: Version) -> Vec<Stale> {
    let version = |h: &Helper| match (h.is_on)()? {
        true => version_of(&(h.program)()?).map(Some),
        false => Ok(None),
    };
    let mut out = vec![];
    for h in helpers {
        match version(h) {
            Ok(Some(version)) if version < own => out.push(Stale {
                name: h.name,
                what: h.what,
                command: h.command,
                version: version.to_string(),
            }),
            Ok(_) => {}
            Err(e) => eprintln!(
                "cannot tell the version of the helper of the {}: {e:#}",
                h.what
            ),
        }
    }
    out
}

pub fn renew(name: &str) -> Result<()> {
    let helper = HELPERS.iter().find(|h| h.name == name);
    // Elsewhere it asks for a password in the terminal, and a page has none.
    if !cfg!(windows) {
        return Err(fail("BY_HAND", "renew that helper in a terminal"));
    }
    (helper.context("there is no such helper")?.renew)()
}

// ---- the window ----

/// What the window shows about updates.
#[derive(Serialize, Clone, PartialEq, Default)]
struct Shown {
    version: &'static str,
    by_hand: &'static str,
    /// "", "checking", "fetching" or "installing"
    doing: &'static str,
    percent: u64,
    /// Somebody was asked since the window was opened.
    checked: bool,
    newer: Option<String>,
    from: Vec<String>,
    here: bool,
    knows: Vec<String>,
    old: Vec<String>,
    bad: Vec<String>,
    asked: usize,
    last: Option<Report>,
    stale: Vec<Stale>,
}

pub struct Updates {
    shown: watch::Sender<Shown>,
    /// One check or update at a time.
    one: Mutex<Found>,
}

#[derive(Default)]
struct Found {
    newer: Option<Newer>,
    bad: Bad,
}

impl Updates {
    pub fn new() -> Updates {
        let shown = Shown {
            version: env!("CARGO_PKG_VERSION"),
            by_hand: by_hand(),
            last: last(),
            ..Shown::default()
        };
        Updates {
            shown: watch::Sender::new(shown),
            one: Mutex::default(),
        }
    }

    /// For a page: what to show now, and then each change.
    pub fn changes(&self) -> Changes {
        let mut of = self.shown.subscribe();
        of.mark_changed();
        Changes(of)
    }

    fn show(&self, f: impl FnOnce(&mut Shown)) {
        self.shown.send_if_modified(|s| {
            let before = s.clone();
            f(s);
            *s != before
        });
    }

    async fn look(&self, found: &mut Found) -> Result<()> {
        self.show(|s| s.doing = "checking");
        let known = check(&found.bad).await;
        self.show(|s| s.doing = "");
        let known = known?;
        found.newer = known.newest(Version::own()?, &found.bad);
        let newer = found.newer.as_ref();
        self.show(|s| {
            s.checked = true;
            s.newer = newer.map(|n| n.version.to_string());
            s.from = newer
                .iter()
                .flat_map(|n| n.from.iter().map(|s| s.name.clone()))
                .collect();
            s.here = newer.is_some_and(|n| n.here);
            (s.knows, s.old) = (known.knows, known.old);
            (s.bad, s.asked) = (known.bad, known.asked);
        });
        Ok(())
    }

    /// Because the owner asked for it. So whoever only failed gets another chance,
    /// but not who sent something false.
    pub async fn check(&self) -> Result<()> {
        let found = &mut *self.one.lock().await;
        found.bad.failed.clear();
        self.look(found).await
    }

    /// Looks for updates for as long as the window is open. Never ends.
    pub async fn run(&self) {
        // One that somebody else started, perhaps from another computer.
        while self.shown.borrow().last.as_ref().is_some_and(|r| r.going) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.show(|s| s.last = last());
        }
        self.look_at_helpers().await;
        loop {
            let looked = self.look(&mut *self.one.lock().await).await;
            if let Err(e) = looked {
                eprintln!("cannot check for updates: {e:#}");
            }
            #[cfg(windows)]
            install::tidy();
            tokio::time::sleep(BETWEEN_CHECKS).await;
        }
    }

    pub async fn look_at_helpers(&self) {
        let found = tokio::task::spawn_blocking(stale).await;
        match found.map_err(Into::into).flatten() {
            Ok(stale) => self.show(|s| s.stale = stale),
            Err(e) => eprintln!("{e:#}"),
        }
    }

    /// Installs the version that the person saw on the button, and no other. If
    /// nobody can give that one, the button then offers the next best. Unless it
    /// fails, this whole program is ended meanwhile, and another window opens.
    pub async fn install(&self, version: &str) -> Result<()> {
        ready_to_install()?;
        let found = &mut *self.one.lock().await;
        let newer = found.newer.clone();
        let Some(newer) = newer.filter(|n| n.version.to_string() == version) else {
            return Err(fail("NO_UPDATE", "check for updates again first"));
        };
        self.show(|s| (s.doing, s.percent) = ("fetching", 0));
        let tell = |got: u64, all: u64| self.show(|s| s.percent = got * 100 / all.max(1));
        let got = get(&newer, &mut found.bad, &tell).await;
        let done = match got {
            Ok(Ok(())) => {
                self.show(|s| s.doing = "installing");
                install(newer.version, true).await
            }
            Ok(Err(all)) => {
                if let Err(e) = self.look(found).await {
                    eprintln!("cannot check for updates: {e:#}");
                }
                let why = worst(all);
                let other = found.newer.as_ref().filter(|n| n.version != newer.version);
                Err(match (Fail::from_error(why), other) {
                    (Fail { code, msg }, Some(n)) => fail(
                        &code,
                        format!("{msg}. You can still update to {}", n.version),
                    ),
                    (why, None) => why.into(),
                })
            }
            Err(e) => Err(e),
        };
        self.show(|s| s.doing = "");
        done
    }
}

/// For the window, which is of use without knowing this.
fn last() -> Option<Report> {
    report().unwrap_or_else(|e| {
        eprintln!("how the last update went is not known: {e:#}");
        None
    })
}

pub struct Changes(watch::Receiver<Shown>);

impl Changes {
    pub async fn next(&mut self) -> Result<serde_json::Value> {
        self.0.changed().await?;
        Ok(serde_json::to_value(&*self.0.borrow_and_update())?)
    }
}

/// Starts the installer, apart from this program, and waits for it. If it works,
/// it ends this program before that.
#[cfg(windows)]
async fn install(version: Version, window: bool) -> Result<()> {
    let mut child = install::start(version, window).await?;
    tokio::task::spawn_blocking(move || child.wait()).await??;
    let r: Report = config::load(REPORT)?;
    match r.error {
        Some(e) => Err(fail("UPDATE_FAILED", e)),
        None => Ok(()),
    }
}

#[cfg(not(windows))]
async fn install(_: Version, _: bool) -> Result<()> {
    no_installing()
}

// ---- the command line ----

pub async fn command(u: Update) -> Result<()> {
    match u.what {
        Some(What::Offer { file }) => return offer_file(&file),
        #[cfg(windows)]
        Some(What::Install {
            program,
            version,
            window,
        }) => return install::run(&program, &version, window).await,
        #[cfg(not(windows))]
        Some(What::Install { .. }) => return no_installing(),
        None => {}
    }
    println!("This is llmrc {}.", env!("CARGO_PKG_VERSION"));
    match report()? {
        Some(r) if r.going => {
            println!("{} is being installed now.", r.version);
            if !u.check && !u.fetch {
                return Err(fail("BUSY", "an update is being installed already"));
            }
        }
        Some(Report {
            version,
            error: Some(e),
            ..
        }) => println!("The last update, to {version}, did not work: {e}"),
        _ => {}
    }
    for h in stale()? {
        println!(
            "The helper of the {} is still from version {}. Renew it with: {}",
            h.what, h.version, h.command
        );
    }
    let (own, mut bad) = (Version::own()?, Bad::default());
    // Asked only once: each of them has one chance, so this ends.
    let mut known = check(&bad).await?;
    let mut newer = known.newest(own, &bad);
    println!("{}", summary(&known, newer.as_ref()));
    if u.check || newer.is_none() {
        return Ok(());
    }
    if !u.fetch {
        if by_hand() == "system" {
            return Ok(()); // `summary` has said so
        }
        ready_to_install()?;
    }
    let mut why = vec![];
    while let Some(n) = newer {
        match Box::pin(get(&n, &mut bad, &|_, _| {})).await? {
            Ok(()) if u.fetch => {
                println!(
                    "{} is here now, for your other computers to take.",
                    n.version
                );
                return Ok(());
            }
            Ok(()) => {
                #[cfg(windows)]
                install::start(n.version, crate::window::is_shown()?).await?;
                println!(
                    "Installing {}. It goes on by itself, and ends what llmrc does on this computer for a moment. See how it went with: llmrc update --check",
                    n.version
                );
                return Ok(());
            }
            Err(all) => {
                for e in &all {
                    eprintln!("{}", told(e));
                }
                why.extend(all);
            }
        }
        if n.here {
            known.here = None;
        }
        newer = known.newest(own, &bad);
        if let Some(n) = &newer {
            println!("Trying {} instead.", n.version);
        }
    }
    let why = worst(why);
    Err(fail(
        Fail::code_of(&why).unwrap_or("FAILED"),
        "there is no newer version that could be had, so nothing was changed",
    ))
}

fn summary(known: &Known, newer: Option<&Newer>) -> String {
    if let Some(n) = newer {
        let names: Vec<_> = n.from.iter().map(|s| s.name.as_str()).collect();
        let from = match &names[..] {
            [] => "already on this computer".into(),
            names => format!("from {}", names.join(", ")),
        };
        let how = match by_hand() {
            "system" => {
                ". That is a Windows installer. On this computer, put the new version in place by hand"
            }
            _ => "",
        };
        return format!("There is a newer version: {} ({from}){how}.", n.version);
    }
    if !known.knows.is_empty() {
        let know = match &known.knows[..] {
            [one] => format!("{one} knows"),
            all => format!("{} know", all.join(", ")),
        };
        return format!("Up to date as far as {know}.");
    }
    if !known.old.is_empty() {
        let old = known.old.join(", ");
        return format!("No newer version found. Too old to know of updates: {old}.");
    }
    if known.asked == 0 {
        return "There are no other computers to ask.".into();
    }
    "Could not reach any of your computers.".into()
}

fn offer_file(file: &Path) -> Result<()> {
    let (seal, kept) = keep_file(file)?;
    if !kept {
        let now = store::held()?.context("the update is gone")?.version;
        println!("This computer already offers {now}, so nothing changed.");
        return Ok(());
    }
    println!(
        "This computer now offers llmrc {} to your other computers. There, choose Update in the llmrc window.",
        seal.version
    );
    if !host::running()? {
        println!("They cannot reach it until you share this computer: llmrc up");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        s.parse().unwrap()
    }

    fn known(here: &str, others: &[(&str, &str)]) -> Known {
        let source = |n: &str| Source {
            name: n.into(),
            id: format!("id of {n}"),
        };
        Known {
            here: Some(v(here)),
            others: others.iter().map(|(n, s)| (source(n), v(s))).collect(),
            ..Known::default()
        }
    }

    #[test]
    fn only_something_newer_counts() {
        let own = v("0.4.0");
        for old in ["0.4.0", "0.3.9", "0.0.1"] {
            let known = known(old, &[("a", old)]);
            assert_eq!(known.newest(own, &Bad::default()), None);
        }
        let mut all = known(
            "0.5.0",
            &[
                ("a", "0.4.1"),
                ("b", "0.10.0"),
                ("c", "0.10.0"),
                ("d", "0.3.0"),
            ],
        );
        let mut bad = Bad::default();
        let n = all.newest(own, &bad).unwrap();
        assert_eq!((n.version, n.here), (v("0.10.0"), false));
        let names: Vec<_> = n.from.iter().map(|s| &s.name).collect();
        assert_eq!(names, ["b", "c"]);
        // One that lied and one that failed do not hide the rest, whatever they
        // say next and whatever they are called here.
        bad.lied.insert("id of b".into());
        bad.failed.insert("id of c".into());
        for (s, version) in &mut all.others[1..3] {
            s.name += "-2";
            *version = v("0.11.0");
        }
        let n = all.newest(own, &bad).unwrap();
        assert_eq!((n.version, n.here), (v("0.5.0"), true));
        assert!(n.from.is_empty());
    }

    /// Each of these once stopped an update.
    #[cfg(unix)]
    #[test]
    fn helpers_that_cannot_be_asked_hide_nothing() {
        use std::os::unix::fs::PermissionsExt;
        fn old() -> PathBuf {
            std::env::temp_dir().join(format!("llmrc-old-helper-{}", std::process::id()))
        }
        std::fs::write(old(), "#!/bin/sh\necho llmrc 0.0.1\n").unwrap();
        std::fs::set_permissions(old(), PermissionsExt::from_mode(0o755)).unwrap();
        let helper = |name, is_on, program| Helper {
            name,
            what: name,
            command: name,
            is_on,
            program,
            renew: || Ok(()),
        };
        let all = [
            helper("unknown", || bail!("no"), || Ok(old())),
            helper("gone", || Ok(true), || Ok("/no/such/file".into())),
            helper("odd", || Ok(true), || Ok("/bin/echo".into())),
            helper("off", || Ok(false), || Ok(old())),
            helper("old", || Ok(true), || Ok(old())),
        ];
        let found = older(&all, v("0.4.0"));
        let names: Vec<_> = found.iter().map(|h| h.name).collect();
        assert_eq!(names, ["old"]);
        std::fs::remove_file(old()).unwrap();
    }

    #[test]
    fn it_claims_no_more_than_it_knows() {
        let said = |knows: &[&str], old: &[&str], asked| {
            let all = |l: &[&str]| l.iter().map(|s| s.to_string()).collect();
            let (knows, old) = (all(knows), all(old));
            let known = Known {
                knows,
                old,
                asked,
                ..Known::default()
            };
            summary(&known, None)
        };
        assert!(said(&[], &[], 2).starts_with("Could not reach any"));
        assert!(said(&["a", "b"], &["c"], 3).contains("as far as a, b know"));
        assert!(!said(&[], &["c"], 3).contains("p to date"));
        assert!(said(&[], &[], 0).contains("no other computers"));
    }
}
