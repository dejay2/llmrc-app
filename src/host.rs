//! The side being controlled: lets devices in, checks every request, does it.

use std::{
    collections::HashMap,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointId, PublicKey, Signature,
    endpoint::{
        Accepting, Connection, IncomingAddr, ReadError, ReadExactError, RecvStream, SendStream,
        WriteError,
    },
};
use tokio::sync::mpsc;

use crate::{
    config,
    desktop::{self, video},
    files, group,
    limits::{Devices, Held, Notes, Place, Porch, Source, Use},
    links::Links,
    net,
    ops::Ops,
    owner,
    proto::*,
    service,
    term::{Terms, without_questions},
    update,
};

struct Live {
    device: String,
    /// What it was allowed when it logged in.
    scopes: Vec<Scope>,
    conn: Connection,
}

struct Host {
    ep: Endpoint,
    links: Arc<Links>,
    ops: Ops,
    terms: Terms,
    live: Mutex<HashMap<usize, Live>>,
    /// The viewer whose person has taken the mouse and keyboard; 0 for none.
    pilot: Arc<AtomicU64>,
    next_viewer: AtomicU64,
    /// Different each time the host starts.
    run: String,
    /// The key this computer's own commands log in with.
    own: String,
    porch: Arc<Porch>,
    devices: Devices,
    notes: Notes,
}

/// A device that has logged in, over one connection.
struct Caller {
    device: String,
    name: String,
    /// What it was allowed when it logged in. It is cut off if that changes.
    scopes: Vec<Scope>,
    /// It may do more here than look.
    strong: bool,
    /// Packets for other computers arrive over this connection.
    passing: AtomicBool,
    refused: AtomicU32,
}

/// More than any real script needs, and a limit on what one request can hold.
const MAX_EVENTS: usize = 1000;
/// The most bytes of actions in one message from the live view.
const MAX_ACTIONS: usize = 1 << 20;
/// Refusals one link may collect before it is closed, so that a device cannot
/// fill the activity log with requests it is not allowed to make.
const MAX_REFUSED: u32 = 20;
/// The longest request that needs no second look.
const SMALL: usize = 64 << 10;
/// Typing 1 MB of text that has to be written in the longest way.
const MAX_ACT: usize = 8 << 20;
/// How long a caller gets to make a connection, and then to say who it is.
const TO_CONNECT: Duration = Duration::from_secs(10);
const TO_LOG_IN: Duration = Duration::from_secs(5);

fn taken_over() -> anyhow::Error {
    fail(
        "HUMAN_IN_CONTROL",
        "a person is using the mouse and keyboard. Wait until they are done, and take a new picture before going on",
    )
}

/// Something in the live view was skipped; control goes on.
fn not_done(msg: &str) -> Fail {
    Fail {
        code: "NOT_DONE".into(),
        msg: msg.into(),
    }
}

/// What to tell the caller, and what to note here instead. Only messages
/// written for them leave this computer; the rest could reveal file names.
fn split(e: anyhow::Error) -> (Fail, Option<String>) {
    match e.downcast::<Fail>() {
        Ok(f) => (f, None),
        Err(e) => {
            let msg = "something went wrong on that computer. Its owner can see the details in error.log in its llmrc folder";
            let f = Fail {
                code: "FAILED".into(),
                msg: msg.into(),
            };
            (f, Some(cut(&format!("{e:#}"), 1000)))
        }
    }
}

pub fn outward(e: anyhow::Error) -> Fail {
    let (f, detail) = split(e);
    if let Some(d) = detail {
        eprintln!("error: {}", clean_text(&d));
        append("error.log", &format!("{} {d:?}\n", config::now()));
    }
    f
}

/// The caller hung up or the link broke: routine, and nobody left to tell.
fn hung_up(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.is::<ReadError>() || c.is::<ReadExactError>() || c.is::<WriteError>())
}

/// Who is calling, if they can prove it for this exact connection.
fn caller(
    host: &EndpointId,
    from: &EndpointId,
    binding: &[u8; 32],
    h: &Hello,
) -> Option<PublicKey> {
    let device: PublicKey = h.device.parse().ok()?;
    // One spelling of the id only, or revoking one could miss the other.
    let good = h.device == device.to_string()
        && verify(&device, &auth_message(host, from, binding), &h.sig);
    good.then_some(device)
}

fn lock_file() -> Result<std::fs::File> {
    config::private_file(&config::dir()?.join("host.lock"), true)
}

/// Is this computer being shared? Any number can ask at the same moment.
pub fn running() -> Result<bool> {
    match lock_file()?.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

/// Held for as long as the host runs, so only one can.
fn claim() -> Result<Option<std::fs::File>> {
    let f = lock_file()?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// To start sharing. Others take the lock for a moment to see whether anybody
/// holds it, which must not keep this computer from being shared.
async fn claim_to_run() -> Result<Option<std::fs::File>> {
    for _ in 0..10 {
        if let Some(lock) = claim()? {
            return Ok(Some(lock));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(None)
}

/// Exists while somebody waits for the host to end.
const QUIT: &str = "quit";

/// Ask the running host to end, and wait for it. Returns whether there was one.
pub async fn quit() -> Result<bool> {
    if !running()? {
        return Ok(false);
    }
    let ended = || Ok(!running()?);
    if !config::ask_to_end(QUIT, ended).await? {
        bail!(
            "llmrc is still sharing this computer. It may be an older version: close its window on the taskbar, choose Quit at its icon next to the clock, or end it where it was started"
        );
    }
    Ok(true)
}

/// `ready` runs once others can reach us. `tied`: ends with whoever started us.
pub async fn run(ready: impl FnOnce() -> Result<()>, tied: bool) -> Result<()> {
    let Some(_lock) = claim_to_run().await? else {
        bail!("llmrc is already sharing this computer");
    };
    // Left behind by somebody who did not wait for the end.
    config::delete(&[QUIT])?;
    service::note_program()?;
    let relay = config::relay()?;
    let (ep, hub) = net::host_endpoint(&relay).await?;
    // Before anything is printed, so that codes carry an address.
    group::introduce(ep.addr().ip_addrs().copied().collect())?;
    let host = Arc::new(Host {
        links: Links::start(ep.clone(), hub),
        ep,
        ops: Ops::new(config::dir()?.join("ops"))?,
        terms: Terms::default(),
        live: Mutex::default(),
        pilot: Arc::default(),
        next_viewer: AtomicU64::new(1),
        run: crate::random_id(),
        own: config::key("device")?.public().to_string(),
        porch: Arc::default(),
        devices: Devices::default(),
        notes: Notes::default(),
    });
    let first = net::for_strangers(&host.ep)?;
    ready()?;
    println!("Sharing this computer. Press Ctrl+C to stop.");
    tokio::spawn(watch_files(host.clone()));

    let accept = async {
        while let Some(incoming) = host.ep.accept().await {
            let addr = incoming.remote_addr();
            let from = Source::of(&addr);
            let proven = incoming.remote_addr_validated();
            let slot = match host.porch.enter(from, proven, Instant::now()) {
                Place::Free(slot) => slot,
                Place::Prove => {
                    // Fails only for one that is proven.
                    let _ = incoming.retry();
                    continue;
                }
                Place::Full => {
                    incoming.refuse();
                    continue;
                }
            };
            let Ok(coming) = incoming.accept_with(first.clone()) else {
                continue;
            };
            let host = host.clone();
            tokio::spawn(async move {
                let entered = tokio::select! {
                    r = tokio::time::timeout(Duration::from_secs(20), host.welcome(coming, addr)) => r,
                    _ = slot.lost() => return,
                };
                drop(slot);
                if let Ok(Ok(Some((conn, caller, held)))) = entered {
                    host.porch.logged_in(&caller.device, from);
                    host.serve(conn, caller, held).await;
                }
            });
        }
    };
    let replaced = tokio::select! {
        _ = accept => false,
        _ = shutdown() => false,
        _ = config::asked_to_end(QUIT) => false,
        () = input_closed(), if tied => false,
        _ = new_identity(host.ep.id()) => true,
    };
    // Commands get two seconds to end by themselves before they are forced.
    let end = async { tokio::join!(host.terms.end(), host.ops.end()) };
    if tokio::time::timeout(Duration::from_secs(8), end)
        .await
        .is_err()
    {
        eprintln!("some commands could not be stopped and may still be running");
    }
    host.tell_counted(true);
    host.ep.close().await;
    if replaced {
        // As a failure, so that the system starts it again with the new keys.
        bail!("this computer left its group and has a new identity. Start sharing again");
    }
    println!("Stopped sharing.");
    Ok(())
}

/// Returns when `llmrc leave` has replaced this computer's keys.
async fn new_identity(old: EndpointId) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if config::key("host").is_ok_and(|k| k.public() != old) {
            return;
        }
    }
}

async fn input_closed() {
    let (say, closed) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        // Nobody writes there, and an error means that it is gone too.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        drop(say);
    });
    let _ = closed.await;
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    // Closing the window, logging off and switching the computer off.
    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_logoff, ctrl_shutdown};
        if let (Ok(mut a), Ok(mut b), Ok(mut c), Ok(mut d)) =
            (ctrl_break(), ctrl_close(), ctrl_logoff(), ctrl_shutdown())
        {
            tokio::select! {
                _ = a.recv() => {}
                _ = b.recv() => {}
                _ = c.recv() => {}
                _ = d.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Cutting off what goes on already cannot be undone, so give a file that
/// cannot be read half a second, whatever the reason.
async fn patiently<T>(read: impl Fn() -> Result<T>) -> Result<T> {
    for _ in 0..10 {
        if let Ok(got) = read() {
            return Ok(got);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    read()
}

/// `llmrc revoke` and `llmrc stop` only edit files; act on them here.
async fn watch_files(host: Arc<Host>) {
    let mut every = tokio::time::interval(Duration::from_millis(500));
    loop {
        every.tick().await;
        // If the list still cannot be read after a few tries, nobody can be
        // shown to be allowed.
        let (peers, group) = tokio::join!(patiently(config::peers), patiently(group::load));
        let (peers, group) = (peers.unwrap_or_default(), group.unwrap_or_default());
        let stopped = config::stopped().unwrap_or(true);
        let gone = |device: &str| {
            stopped
                || peers
                    .get(device)
                    .is_none_or(|p| !p.scopes.contains(&Scope::Shell))
        };
        host.live.lock().unwrap().retain(|_, l| {
            // Less than before also counts: it may be watching or copying.
            let now = known_in(&peers, &group, &l.device);
            let out = stopped || now.is_none_or(|p| p.scopes != l.scopes);
            if out {
                l.conn.close(1u32.into(), b"access removed");
            }
            !out
        });
        host.ops.kill_where(gone);
        host.terms.kill_where(gone);
        host.ops.tidy();
        host.tell_counted(false);
        let places = |n: &group::Note| {
            let key = n.id.parse().ok().map(Source::Key);
            let addrs: Vec<_> = n.addrs.iter().map(|a| Source::ip(a.ip())).collect();
            addrs.into_iter().chain(key)
        };
        let ours = group.others("").flat_map(places).collect();
        let known = |device: &str| known_in(&peers, &group, device).is_some();
        host.porch.refresh(ours, known);
    }
}

pub fn audit(device: &str, what: &str) {
    append("audit.log", &format!("{} {device} {what}\n", config::now()));
}

/// A log of this size, in bytes, is set aside as `<name>.old`, in place of the
/// one before. So the last of it is always there, and it never fills the disk.
const MAX_LOG: u64 = 10 << 20;

fn append(log: &str, line: &str) {
    let done = config::dir().and_then(|d| append_to(&d.join(log), line, MAX_LOG));
    if let Err(e) = done {
        eprintln!("cannot write to {log}: {e:#}");
    }
}

fn append_to(log: &std::path::Path, line: &str, most: u64) -> Result<()> {
    // Or two at once could both set it aside, and lose the old one.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    if std::fs::metadata(log).is_ok_and(|m| m.len() >= most) {
        let mut old = log.as_os_str().to_owned();
        old.push(".old");
        // Windows refuses while somebody reads it. Then the next line tries.
        if let Err(e) = std::fs::rename(log, old) {
            eprintln!("cannot set {} aside: {e}", log.display());
        }
    }
    config::private_file(log, true)?.write_all(line.as_bytes())?;
    Ok(())
}

fn verify(key: &PublicKey, msg: &[u8], sig: &str) -> bool {
    data_encoding::HEXLOWER
        .decode(sig.as_bytes())
        .ok()
        .and_then(|b| <[u8; Signature::LENGTH]>::try_from(b).ok())
        .is_some_and(|b| key.verify(msg, &Signature::from_bytes(&b)).is_ok())
}

/// What a device may do here. Others in the group may log in to help each other
/// find a way, but that alone allows them nothing.
fn known(device: &str) -> Result<Option<config::Peer>> {
    let peers = config::peers()?;
    // Those allowed in do not depend on the group.
    let group = match peers.contains_key(device) {
        true => group::Group::default(),
        false => group::load()?,
    };
    Ok(known_in(&peers, &group, device))
}

fn known_in(peers: &config::Peers, group: &group::Group, device: &str) -> Option<config::Peer> {
    let member = || {
        group.by_device(device).map(|n| config::Peer {
            name: n.name.clone(),
            scopes: vec![],
            added: 0,
        })
    };
    peers.get(device).cloned().or_else(member)
}

fn not_stopped() -> Result<()> {
    if config::stopped()? {
        return Err(fail(
            "STOPPED",
            "remote access is switched off there. Its owner can run `llmrc resume`",
        ));
    }
    Ok(())
}

impl Host {
    /// None for a link, which needs no login: its key is in the group.
    async fn welcome(
        &self,
        coming: Accepting,
        addr: IncomingAddr,
    ) -> Result<Option<(Connection, Caller, Held)>> {
        let from = match addr {
            IncomingAddr::Ip(a) => Some(a),
            _ => None,
        };
        let conn = tokio::time::timeout(TO_CONNECT, coming).await??;
        if conn.alpn() == LINK {
            self.links.clone().adopt(conn, false);
            return Ok(None);
        }
        if conn.alpn() == WHERE {
            self.links.say_where(conn, from).await?;
            return Ok(None);
        }
        tokio::select! {
            r = self.log_in(&conn) => {
                let (caller, held) = r?;
                Ok(Some((conn, caller, held)))
            }
            _ = throw_away(&conn) => Ok(None),
        }
    }

    async fn log_in(&self, conn: &Connection) -> Result<(Caller, Held)> {
        let hello = async {
            let (s, mut r) = conn.accept_bi().await?;
            anyhow::Ok((s, read_json::<Hello>(&mut r, 32 * 1024).await?))
        };
        let (mut s, hello) = tokio::time::timeout(TO_LOG_IN, hello).await??;
        let checked = self.check(conn, &hello).and_then(|p| {
            let strong = hello.device == self.own || p.scopes.iter().any(|s| *s != Scope::View);
            let held = self.devices.take(&hello.device, Use::Link, strong);
            Ok((p, strong, held.map_err(outward)?))
        });
        let reply: Reply<Welcome> = match &checked {
            Ok((peer, ..)) => Ok(Welcome {
                name: config::computer_name(),
                os: std::env::consts::OS.into(),
                run: self.run.clone(),
                scopes: peer.scopes.clone(),
                addrs: self.ep.addr().ip_addrs().copied().collect(),
                group: group::load()
                    .ok()
                    .filter(|g| g.by_device(&hello.device).is_some())
                    .map(|g| g.digest()),
            }),
            Err(e) => Err(e.clone()),
        };
        if let Ok((_, strong, _)) = &checked {
            net::let_in(conn, *strong);
        }
        write_json(&mut s, &reply).await?;
        s.finish()?;
        match checked {
            Ok((p, strong, held)) => {
                let caller = Caller {
                    device: hello.device,
                    name: p.name,
                    scopes: p.scopes,
                    strong,
                    passing: AtomicBool::new(false),
                    refused: AtomicU32::new(0),
                };
                Ok((caller, held))
            }
            Err(e) => {
                // Wait for the answer to arrive; closing now would discard it.
                let _ = tokio::time::timeout(Duration::from_secs(2), s.stopped()).await;
                conn.close(1u32.into(), b"not allowed");
                Err(e.into())
            }
        }
    }

    fn check(&self, conn: &Connection, hello: &Hello) -> Reply<config::Peer> {
        self.check_inner(conn, hello).map_err(outward)
    }

    fn check_inner(&self, conn: &Connection, hello: &Hello) -> Result<config::Peer> {
        let not_paired = || {
            fail(
                "NOT_PAIRED",
                "that computer does not know this one. Run `llmrc pair` there, then `llmrc add <code>` here",
            )
        };
        let (me, from, binding) = (self.ep.id(), conn.remote_id(), net::binding(conn)?);
        caller(&me, &from, &binding, hello).ok_or_else(not_paired)?;
        if let Some(sig) = &hello.pair_sig {
            let msg = auth_message(&me, &from, &binding);
            let name = config::clean_name(&hello.name);
            let ok = |check: &str| {
                check
                    .parse::<PublicKey>()
                    .is_ok_and(|k| verify(&k, &msg, sig))
            };
            let me = me.to_string();
            let join = hello.join.as_ref();
            let valid = |p: &config::Pending| {
                if !p.check.as_deref().is_some_and(ok) {
                    return Ok(false);
                }
                // Only somebody with a good code gets to hear why not. The code
                // is not used up, as the owner may want to try again.
                not_stopped()?;
                if group::load()?.was_removed(&hello.device) {
                    return Err(group::removed_before());
                }
                if let Some(j) = join.filter(|_| !p.guest) {
                    may_join(&me, hello, j)?;
                }
                Ok(true)
            };
            return match config::redeem(&hello.device, &name, valid)? {
                Some((p, guest)) => {
                    if let Some(j) = join.filter(|_| !guest)
                        && let Err(e) = group::admit(&me, j.note.clone())
                    {
                        // They are told it failed, so it must have.
                        config::revoke_device(&hello.device)?;
                        return Err(e);
                    }
                    let shown = owner::name_of(&hello.device)?.unwrap_or(name.clone());
                    println!("New device allowed in: {shown}. To remove it: llmrc revoke {shown}");
                    audit(&hello.device, &format!("paired as {name}"));
                    Ok(p)
                }
                None => Err(fail(
                    "BAD_CODE",
                    "that code is wrong, already used or more than 10 minutes old. Run `llmrc pair` there for a new one",
                )),
            };
        }
        let peer = known(&hello.device)?.ok_or_else(not_paired)?;
        // Strangers do not get to hear this.
        not_stopped()?;
        Ok(peer)
    }

    /// Notes what a device asked, or counts it if that is too much to list.
    fn note(&self, who: &Caller, what: &str) {
        let line = format!("({}) {what}", who.name);
        // With a shell it could change the log itself.
        let free = who.scopes.contains(&Scope::Shell);
        if self.notes.now(&who.device, &line, free, Instant::now()) {
            audit(&who.device, &line);
        }
    }

    /// Notes how much there was of what was only counted.
    fn tell_counted(&self, all: bool) {
        for (device, line) in self.notes.due(all, Instant::now()) {
            audit(&device, &line);
        }
    }

    /// `_held` is its place among the connections of this device.
    async fn serve(self: Arc<Self>, conn: Connection, who: Caller, _held: Held) {
        let id = conn.stable_id();
        self.live.lock().unwrap().insert(
            id,
            Live {
                device: who.device.clone(),
                scopes: who.scopes.clone(),
                conn: conn.clone(),
            },
        );
        let who = Arc::new(who);
        loop {
            let (s, r) = tokio::select! {
                x = conn.accept_bi() => match x {
                    Ok(x) => x,
                    Err(_) => break,
                },
                // Nobody reads these, so they would only fill memory.
                x = conn.read_datagram(), if !who.passing.load(Relaxed) => match x {
                    Ok(_) => continue,
                    Err(_) => break,
                },
            };
            let held = self.devices.take(&who.device, Use::Request, who.strong);
            let (host, conn, who) = (self.clone(), conn.clone(), who.clone());
            tokio::spawn(async move { host.request(conn, &who, held, s, r).await });
        }
        self.live.lock().unwrap().remove(&id);
    }

    /// Reads what is asked. How much it may send depends on what it may do.
    async fn read_request(&self, who: &Caller, r: &mut RecvStream) -> Result<Req> {
        let late = |_| fail("TOO_SLOW", "the request did not arrive in time");
        let len = tokio::time::timeout(Duration::from_secs(15), frame_len(r))
            .await
            .map_err(late)??;
        let len = len.context("nothing was asked")?;
        if len > MAX_FRAME {
            bail!("the other side sent a message that is too large");
        }
        let may = |s| who.scopes.contains(&s);
        let most = if len <= SMALL {
            SMALL
        } else if may(Scope::Shell) {
            MAX_FRAME // input for a command
        } else if may(Scope::Control) {
            MAX_ACT
        } else if group::load()?.by_device(&who.device).is_some() {
            MAX_NEWS
        } else {
            SMALL
        };
        let _held = if len > SMALL && !may(Scope::Shell) {
            Some(self.devices.take(&who.device, Use::Long, who.strong)?)
        } else {
            None
        };
        let rest = async {
            if len > most {
                skip_rest(r, len).await?;
                return Err(fail(
                    "NOT_ALLOWED",
                    "this computer was not given a permission that lets it send that much at once",
                ));
            }
            read_rest(r, len).await
        };
        // Slower than the slowest relay.
        let limit = Duration::from_secs(30 + len as u64 / 8000);
        let b = tokio::time::timeout(limit, rest).await.map_err(late)??;
        let req = serde_json::from_slice(&b)?;
        if matches!(req, Req::News(_)) && len > MAX_NEWS {
            return Err(fail("TOO_LARGE", "that is too much news about the group"));
        }
        Ok(req)
    }

    /// `held` is its place among the requests of this device, if there was one.
    async fn request(
        &self,
        conn: Connection,
        who: &Caller,
        held: Result<Held>,
        mut s: SendStream,
        mut r: RecvStream,
    ) {
        let done = async {
            let refuse = |what: &str| {
                if who.refused.fetch_add(1, Relaxed) < MAX_REFUSED {
                    self.note(who, &format!("refused {what}"));
                } else {
                    conn.close(1u32.into(), b"too many refused requests");
                }
            };
            let _held = held.inspect_err(|_| refuse("one request too many"))?;
            let req = match self.read_request(who, &mut r).await {
                Err(e) if e.is::<Fail>() => {
                    refuse("a request that was too long or too slow");
                    return Err(e);
                }
                Err(e) if !hung_up(&e) => {
                    refuse("a request it did not understand");
                    return Err(fail(
                        "BAD_REQUEST",
                        "that computer did not understand the request; are both on the same llmrc version?",
                    ));
                }
                req => req?,
            };
            let may = if req.member() {
                self.member(&who.device, &req)
            } else {
                self.allowed(&who.device, &req.scopes())
            };
            may.inspect_err(|_| refuse(&req.summary()))?;
            // Routine, and happens with every command to any computer, or
            // whenever a window is opened on one.
            if !req.member() && !matches!(req, Req::Update) {
                self.note(who, &req.summary());
            }
            let acting = matches!(req, Req::Act { .. });
            let done = self.handle(req, &conn, who, &mut s, &mut r).await;
            done.map_err(|e| {
                if hung_up(&e) {
                    return e;
                }
                let f = outward(e);
                if acting {
                    self.note(who, &format!("act failed: {}", cut(&f.to_string(), 500)));
                }
                f.into()
            })
        }
        .await;
        if let Err(e) = done
            && !hung_up(&e)
        {
            let _ = write_json(&mut s, &Reply::<()>::Err(outward(e))).await;
        }
        let _ = s.finish();
    }

    fn member(&self, device: &str, req: &Req) -> Result<()> {
        not_stopped()?;
        // Only for `llmrc` on this computer itself.
        if matches!(req, Req::Online) && device != self.own {
            return Err(fail(
                "NOT_ALLOWED",
                "only this computer itself may ask that",
            ));
        }
        if group::load()?.by_device(device).is_none() {
            return Err(fail(
                "NOT_ALLOWED",
                "only computers in the group may ask this",
            ));
        }
        Ok(())
    }

    /// Read from disk each time, so changes apply at once.
    fn allowed(&self, device: &str, need: &[Scope]) -> Result<()> {
        not_stopped()?;
        let peers = config::peers()?;
        if need.is_empty() && known(device)?.is_none() {
            return Err(fail("NOT_PAIRED", "this computer no longer knows that one"));
        }
        let have = peers
            .get(device)
            .map(|p| p.scopes.as_slice())
            .unwrap_or(&[]);
        match need.iter().find(|n| !have.contains(n)) {
            None => Ok(()),
            Some(n) => {
                let n = format!("{n:?}").to_lowercase();
                // By the name it has there, which the owner must type.
                let note = group::load()?.by_device(device).map(|n| n.id.clone());
                let hosts = config::hosts()?;
                let name = note.and_then(|id| hosts.into_iter().find(|(_, h)| h.id == id));
                let how = match name {
                    Some((name, _)) => format!("llmrc allow {name}"),
                    None => "llmrc pair --allow ... (for a new code)".into(),
                };
                Err(fail(
                    "NOT_ALLOWED",
                    format!(
                        "this computer was not given the {n} permission. Its owner can run this over there: {how}"
                    ),
                ))
            }
        }
    }

    async fn handle(
        &self,
        req: Req,
        conn: &Connection,
        who: &Caller,
        s: &mut SendStream,
        r: &mut RecvStream,
    ) -> Result<()> {
        let device = who.device.as_str();
        match req {
            Req::Exec { op, spawn, from } => {
                let op = match spawn {
                    Some(sp) => self.ops.start(&op, device, sp)?,
                    None => self.ops.get(&op, device)?,
                };
                write_json(s, &Reply::Ok(())).await?;
                let mut state = op.watch();
                let mut at = from;
                loop {
                    let now = state.borrow_and_update().clone();
                    while at < now.len {
                        let part = op.read(at, 256 * 1024)?;
                        write_frame(s, &[b"d", &part]).await?;
                        at += part.len() as u64;
                    }
                    if let Some(exit) = now.exit {
                        write_frame(s, &[b"x", &serde_json::to_vec(&exit)?]).await?;
                        return Ok(());
                    }
                    tokio::select! {
                        c = state.changed() => c?,
                        _ = conn.closed() => return Ok(()),
                    }
                }
            }
            Req::Kill { op } => {
                let op = self.ops.get(&op, device)?;
                // Asked before anything else, as the caller may not stay.
                let end = op.stop();
                write_json(s, &Reply::Ok(())).await?;
                write_json(s, &end.await).await
            }
            Req::Ops => write_json(s, &Reply::Ok(self.ops.list(device))).await,
            Req::Shell {
                session,
                cols,
                rows,
                from,
            } => {
                let t = self.terms.open(device, &session, cols, rows)?;
                write_json(s, &Reply::Ok(())).await?;
                let mut state = t.watch();
                let mut at = from.unwrap_or(0);
                let input = async {
                    while let Some(f) = read_frame(r, 1 << 20).await? {
                        match f.split_first() {
                            Some((b'i', data)) => {
                                let (t, data) = (t.clone(), data.to_vec());
                                tokio::task::spawn_blocking(move || t.write(&data)).await??;
                            }
                            Some((b'r', data)) => {
                                let (c, r): (u16, u16) = serde_json::from_slice(data)?;
                                t.resize(c, r)?;
                            }
                            _ => bail!("unexpected message"),
                        }
                    }
                    anyhow::Ok(())
                };
                let output = async {
                    let mut again = from.is_none();
                    loop {
                        let (end, exit) = *state.borrow_and_update();
                        if at < end || from.is_some_and(|f| f > end) {
                            let (start, mut data) = t.read(at);
                            at = start + data.len() as u64;
                            if std::mem::take(&mut again) {
                                data = without_questions(&data);
                            }
                            write_frame(s, &[b"o", &at.to_be_bytes(), &data]).await?;
                        }
                        if let Some(code) = exit {
                            write_frame(
                                s,
                                &[b"x", &serde_json::to_vec(&Exit { code, note: None })?],
                            )
                            .await?;
                            return anyhow::Ok(());
                        }
                        state.changed().await?;
                    }
                };
                tokio::select! { x = input => x, x = output => x }
            }
            Req::Put {
                path,
                name,
                size,
                mode,
            } => {
                let to = files::target(files::expand(&path)?, &path, &name)?;
                files::guard(&to)?;
                files::receive(r, &to, size, mode).await?;
                write_json(s, &Reply::Ok(to.display().to_string())).await
            }
            Req::Get { path } => {
                let from = files::expand(&path)?;
                files::guard(&from)?;
                let (f, info) = files::open(&from).await?;
                let size = info.size;
                write_json(s, &Reply::Ok(info)).await?;
                files::send(f, size, s).await
            }
            Req::Forward { host, port } => {
                let dial = tokio::net::TcpStream::connect((host.as_str(), port));
                let tcp = tokio::time::timeout(Duration::from_secs(10), dial)
                    .await
                    .map_err(|_| fail("PORT_CLOSED", format!("{host}:{port} did not answer")))?
                    .map_err(|e| fail("PORT_CLOSED", format!("{host}:{port}: {e}")))?;
                write_json(s, &Reply::Ok(())).await?;
                // A program hanging up is routine here, and has been passed on.
                let _ = pipe(tcp, s, r).await;
                Ok(())
            }
            Req::Act { events, shot } => {
                if events.len() > MAX_EVENTS {
                    return Err(fail(
                        "BAD_REQUEST",
                        format!("at most {MAX_EVENTS} actions at once"),
                    ));
                }
                let _held = self.devices.take(device, Use::Act, who.strong)?;
                let (link, pilot) = (conn.clone(), self.pilot.clone());
                let halt = move || {
                    if pilot.load(Relaxed) != 0 {
                        return Err(taken_over());
                    }
                    if link.close_reason().is_some() {
                        return Err(fail("LINK_LOST", "the link closed"));
                    }
                    Ok(())
                };
                let (acted, picture) = tokio::task::spawn_blocking(move || {
                    desktop::act(&events, shot.as_ref(), &halt)
                })
                .await??;
                write_json(s, &Reply::Ok(acted)).await?;
                write_frame(s, &[&picture]).await
            }
            Req::View { max_width, fps } => {
                let _held = self.devices.take(device, Use::View, who.strong)?;
                self.view(max_width, fps, conn, device, s, r).await
            }
            Req::News(news) => {
                let from = group::load()?.by_device(device).map(|n| n.id.clone());
                let from = from.unwrap_or_default();
                self.links
                    .note(&from, group::learn(&self.ep.id().to_string(), &from, news));
                write_json(s, &Reply::Ok(group::load()?.news())).await
            }
            Req::Online => write_json(s, &Reply::Ok(self.links.state())).await,
            Req::Update => write_json(s, &Reply::Ok(update::offer()?)).await,
            Req::SendUpdate { version } => {
                let _held = self.devices.take(device, Use::Update, who.strong)?;
                update::send(&version, s).await
            }
            Req::Pass => {
                who.passing.store(true, Relaxed);
                let line = self.links.hub.add_user(conn.clone());
                write_json(s, &Reply::Ok(())).await?;
                while let Ok(m) = conn.read_datagram().await {
                    self.links.hub.take(&line, true, m);
                }
                self.links.hub.drop_user(&line);
                Ok(())
            }
        }
    }

    async fn view(
        &self,
        max_width: u32,
        fps: u32,
        conn: &Connection,
        device: &str,
        s: &mut SendStream,
        r: &mut RecvStream,
    ) -> Result<()> {
        let flow = Arc::new(video::Flow::default());
        let (tx, mut frames) = mpsc::channel(2);
        let f = flow.clone();
        let mut camera =
            tokio::task::spawn_blocking(move || video::stream(max_width, fps, &f, &tx));
        // Report a missing desktop as a plain error before going live.
        let first = tokio::select! {
            m = frames.recv() => m,
            _ = conn.closed() => None,
        };
        let Some(first) = first else {
            flow.stop.store(true, Relaxed);
            (&mut camera).await??;
            return Err(fail("NO_DESKTOP", "the picture stopped before it started"));
        };
        let me = self.next_viewer.fetch_add(1, Relaxed);
        let sent_at = Arc::new(Mutex::new(HashMap::<u32, Instant>::new()));

        let (refuse, mut refusals) = mpsc::channel::<Fail>(4);
        let show = async {
            write_json(s, &Reply::Ok(())).await?;
            let mut next = Some(first);
            while let Some(m) = next {
                let id = u32::from_be_bytes(m[1..5].try_into()?);
                sent_at.lock().unwrap().insert(id, Instant::now());
                write_frame(s, &[&m]).await?;
                let note = flow.note.lock().unwrap().take();
                if let Some(note) = note {
                    write_json(s, &Reply::<()>::Err(not_done(&note))).await?;
                }
                next = loop {
                    tokio::select! {
                        m = frames.recv() => break m,
                        Some(f) = refusals.recv() => write_json(s, &Reply::<()>::Err(f)).await?,
                    }
                };
            }
            anyhow::Ok(())
        };
        // A full queue makes the viewer wait instead of piling up actions.
        let (hands, mut to_do) = mpsc::channel::<Vec<Event>>(256);
        let over = Arc::new(AtomicBool::new(false));
        let (ended, pilot) = (over.clone(), self.pilot.clone());
        let tell = refuse.clone();
        let worker = tokio::task::spawn_blocking(move || {
            // Whatever is still queued is dropped once control has ended.
            let mine = || !ended.load(Relaxed) && pilot.load(Relaxed) == me;
            let halt = || if mine() { Ok(()) } else { Err(taken_over()) };
            // The same trouble again and again, as when a mouse is moved over
            // a locked screen, is told once every few seconds.
            let mut told: Option<(String, Instant)> = None;
            let mut skipped = |e: anyhow::Error| {
                let what = e.to_string();
                if told
                    .as_ref()
                    .is_some_and(|(w, at)| *w == what && at.elapsed() < Duration::from_secs(3))
                {
                    return;
                }
                told = Some((what, Instant::now()));
                let _ = tell.try_send(not_done(&outward(e).msg));
            };
            let mut h: Option<desktop::Hands> = None;
            while let Some(events) = to_do.blocking_recv() {
                if events.is_empty() {
                    h = None; // lets go of everything
                    continue;
                }
                if !mine() {
                    continue;
                }
                if h.is_none() {
                    match desktop::Hands::new() {
                        Ok(new) => h = Some(new),
                        Err(e) => {
                            // They can keep watching.
                            let _ = pilot.compare_exchange(me, 0, Relaxed, Relaxed);
                            let _ = tell.try_send(outward(e));
                            continue;
                        }
                    }
                }
                let Some(h) = &mut h else { continue };
                let mut failed = false;
                for e in &events {
                    // What follows may depend on what failed, such as a click
                    // on a move. But always let go.
                    if failed && !matches!(e, Event::KeyUp(_) | Event::ButtonUp(_)) {
                        continue;
                    }
                    match h.act(e, &halt) {
                        Ok(()) => {}
                        Err(_) if !mine() => break,
                        Err(why) => {
                            failed = true;
                            // These hold things down halfway.
                            if matches!(e, Event::Key(_) | Event::Click { .. } | Event::Drag { .. })
                            {
                                h.release();
                            }
                            skipped(why);
                        }
                    }
                }
            }
        });
        let listen = async {
            while let Some(m) = read_frame_or_skip(r, MAX_ACTIONS).await? {
                let Some(m) = m else {
                    let _ = refuse.try_send(not_done(
                        "that is too much text at once; the most is about 1 MB",
                    ));
                    continue;
                };
                match m.split_first() {
                    Some((b'a', id)) => {
                        let id = u32::from_be_bytes(id.try_into()?);
                        let mut at = sent_at.lock().unwrap();
                        if let Some(t) = at.get(&id) {
                            flow.rtt_ms
                                .store((t.elapsed().as_millis() as u32).min(2000), Relaxed);
                        }
                        at.retain(|k, _| *k > id);
                        flow.acked.store(id, Relaxed);
                    }
                    Some((b'k', _)) => flow.want_key.store(true, Relaxed),
                    Some((b'c', [1])) => {
                        self.allowed(device, &[Scope::Control])?;
                        let got = self.pilot.compare_exchange(0, me, Relaxed, Relaxed);
                        if got.is_err_and(|now| now != me) {
                            // They can keep watching. If the queue is full
                            // they have already been told.
                            let _ = refuse.try_send(Fail {
                                code: "HUMAN_IN_CONTROL".into(),
                                msg: "someone else is already in control".into(),
                            });
                        }
                    }
                    Some((b'c', _)) => {
                        let _ = self.pilot.compare_exchange(me, 0, Relaxed, Relaxed);
                        hands.send(vec![]).await.context("the input stopped")?;
                    }
                    Some((b'e', events)) if self.pilot.load(Relaxed) == me => {
                        let events: Vec<Event> = serde_json::from_slice(events)?;
                        if events.len() > MAX_EVENTS {
                            bail!("too many actions at once");
                        }
                        hands.send(events).await.context("the input stopped")?;
                    }
                    Some((b'e', _)) => {} // sent just before control was given up
                    _ => bail!("unexpected message"),
                }
            }
            anyhow::Ok(())
        };
        let out = tokio::select! {
            x = show => x,
            x = listen => x,
            _ = conn.closed() => Ok(()),
        };
        flow.stop.store(true, Relaxed);
        over.store(true, Relaxed);
        drop(frames);
        drop(hands);
        let _ = self.pilot.compare_exchange(me, 0, Relaxed, Relaxed);
        worker.await?;
        camera.await??;
        out
    }
}

/// Nothing is expected this way from somebody who has not logged in.
async fn throw_away(conn: &Connection) {
    while conn.read_datagram().await.is_ok() {}
    // The connection ended, which the login also notices.
    std::future::pending().await
}

/// Whether a computer that has a good code may also join the group.
fn may_join(me: &str, hello: &Hello, j: &Join) -> Result<()> {
    if j.note.device != hello.device {
        return Err(fail("BAD_REQUEST", "that is a note about another computer"));
    }
    group::load()?.may_admit(me, &j.note)
}

/// Join a program's connection to the other computer. If either side breaks
/// off, so do we on the other: a tidy end would make cut data look complete.
pub async fn pipe(
    mut tcp: tokio::net::TcpStream,
    s: &mut SendStream,
    r: &mut RecvStream,
) -> Result<()> {
    // Until both directions have ended well, closing it is breaking it off,
    // also when this task or the whole program is stopped.
    tcp.set_zero_linger()?;
    let (mut tr, mut tw) = tcp.split();
    let mut all_sent = false;
    let up = async {
        match tokio::io::copy(&mut tr, s).await {
            // Fails only if nobody reads it any more, as below.
            Ok(_) => drop(s.finish()),
            // Nobody reads this any more over there, but what they said
            // before that may still be on its way.
            Err(e) if stopped(&e) => {}
            Err(e) => return Err(e.into()),
        }
        all_sent = true;
        anyhow::Ok(())
    };
    let down = async {
        tokio::io::copy(r, &mut tw).await?;
        tokio::io::AsyncWriteExt::shutdown(&mut tw).await?;
        anyhow::Ok(())
    };
    if let Err(e) = tokio::try_join!(up, down) {
        if !all_sent {
            let _ = s.reset(1u32.into());
        }
        return Err(e);
    }
    // Setting it back to normal cannot make us wait.
    #[allow(deprecated)]
    tcp.set_linger(None)?;
    Ok(())
}

fn stopped(e: &std::io::Error) -> bool {
    let inner = e.get_ref().and_then(|e| e.downcast_ref());
    matches!(inner, Some(WriteError::Stopped(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn a_login_works_for_one_connection_only() {
        let key = SecretKey::generate;
        let (host, from, device) = (key().public(), key().public(), key());
        let hello = |sig: Signature| Hello {
            device: device.public().to_string(),
            name: "x".into(),
            sig: data_encoding::HEXLOWER.encode(&sig.to_bytes()),
            pair_sig: None,
            join: None,
        };
        let msg = auth_message(&host, &from, &[1; 32]);
        let good = hello(device.sign(&msg));
        assert_eq!(caller(&host, &from, &[1; 32], &good), Some(device.public()));
        // Replayed on another connection, from another caller, to another host.
        assert!(caller(&host, &from, &[2; 32], &good).is_none());
        assert!(caller(&host, &key().public(), &[1; 32], &good).is_none());
        assert!(caller(&key().public(), &from, &[1; 32], &good).is_none());
        // Signed by someone else, not signed, or the id spelled another way.
        assert!(caller(&host, &from, &[1; 32], &hello(key().sign(&msg))).is_none());
        let mut bad = hello(device.sign(&msg));
        bad.sig = String::new();
        assert!(caller(&host, &from, &[1; 32], &bad).is_none());
        let mut loud = hello(device.sign(&msg));
        loud.device = loud.device.to_uppercase();
        assert!(caller(&host, &from, &[1; 32], &loud).is_none());
    }

    #[test]
    fn private_details_stay_on_this_computer() {
        let e = anyhow::anyhow!("/home/me/.llmrc/peers.json is damaged");
        let (f, detail) = split(e);
        assert!(!f.to_string().contains("/home"));
        assert!(detail.unwrap().contains("/home"));
        let (f, detail) = split(fail("X", "for them"));
        assert_eq!((f.to_string().as_str(), detail), ("X: for them", None));
    }

    #[test]
    fn a_log_keeps_its_newest_lines_and_no_more() {
        let dir = std::env::temp_dir().join(format!("llmrc-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("audit.log");
        for n in 0..1000 {
            append_to(&log, &format!("{n:03}\n"), 400).unwrap();
        }
        let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap();
        let kept = read("audit.log.old") + &read("audit.log");
        assert!((400..=800).contains(&kept.len()), "{}", kept.len());
        let first = 1000 - kept.len() / 4;
        let want: String = (first..1000).map(|n| format!("{n:03}\n")).collect();
        assert_eq!(kept, want);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
