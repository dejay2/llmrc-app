//! The controlling side of commands, terminals, files and ports.

use std::{
    io::{IsTerminal, Read, Write},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use iroh::endpoint::{RecvStream, WriteError};
use serde::de::DeserializeOwned;

use crate::{files, net::Link, ops, proto::*, tty};

pub const LINK_LOST: i32 = 255;

pub async fn answer<T: DeserializeOwned>(r: &mut RecvStream) -> Result<T> {
    Ok(read_json::<Reply<T>>(r, MAX_FRAME).await??)
}

/// This computer could not show or save the output. Not the link's fault.
#[derive(Debug)]
struct NoOutput(std::io::Error);

impl std::fmt::Display for NoOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot write the output on this computer: {}", self.0)
    }
}
impl std::error::Error for NoOutput {}

fn show(mut to: impl Write, data: &[u8]) -> Result<()> {
    to.write_all(data)
        .and_then(|()| to.flush())
        .map_err(|e| NoOutput(e).into())
}

/// Whether trying again could help, as opposed to a clear "no".
fn may_retry(e: &anyhow::Error) -> bool {
    !e.is::<NoOutput>()
        && e.downcast_ref::<Fail>()
            .is_none_or(|f| f.code == "UNREACHABLE")
}

/// Without the code, which would say more than is known.
fn why(e: anyhow::Error) -> String {
    match e.downcast::<Fail>() {
        Ok(f) => f.msg,
        Err(e) => told(&e),
    }
}

/// What a program stopped with Ctrl+C says.
const INTERRUPTED: i32 = 130;

/// Follow a command to its end, reconnecting as often as needed. It is only
/// ever offered to one run of the host, always under the same id, so it
/// cannot start twice. Who started it also ends it by leaving early; others
/// only stop watching.
pub async fn follow(host: &str, op: &str, spawn: Option<Spawn>, patience: Duration) -> Result<i32> {
    let mut at = 0u64;
    let mut parts = ops::Unpack::default();
    let mut lost: Option<Instant> = None;
    let ours = spawn.is_some();
    let mut started = !ours;
    // From here on it may have started, even if we never heard so.
    let mut sent = !ours;
    let mut asked: Option<String> = None;
    let interrupted = tokio::signal::ctrl_c();
    tokio::pin!(interrupted);
    loop {
        let attempt = async {
            let link = Link::to(host).await?;
            let here = &link.welcome.run;
            let same_run = asked.get_or_insert_with(|| here.clone()) == here;
            let run = async {
                let req = Req::Exec {
                    op: op.into(),
                    spawn: spawn.clone().filter(|_| !started && same_run),
                    from: at,
                };
                sent = true;
                let (_s, mut r) = link.request(&req).await?;
                answer::<()>(&mut r).await?;
                started = true;
                lost = None;
                loop {
                    let f = read_frame(&mut r, MAX_FRAME)
                        .await?
                        .context("link closed")?;
                    match f.split_first() {
                        Some((b'd', data)) => {
                            parts.push(data, |stream, d| {
                                if stream == ops::STDERR {
                                    show(std::io::stderr(), d)
                                } else {
                                    show(std::io::stdout(), d)
                                }
                            })?;
                            at += data.len() as u64;
                        }
                        Some((b'x', data)) => return Ok(serde_json::from_slice::<Exit>(data)?),
                        _ => return Err(refusal(&f)),
                    }
                }
            };
            let out: Result<Exit> = run.await;
            link.close().await;
            out
        };
        let result = tokio::select! {
            r = attempt => r,
            _ = &mut interrupted => {
                if !ours {
                    eprintln!("llmrc: the command carries on over there. To stop it: llmrc op {host} {op} --kill");
                } else if !sent {
                    eprintln!("llmrc: the command did not start");
                } else {
                    stop_ours(host, op, started).await?;
                }
                return Ok(INTERRUPTED);
            }
        };
        match result {
            Ok(exit) => {
                if let Some(n) = exit.note {
                    eprintln!("llmrc: {n}");
                }
                return Ok(exit.code);
            }
            Err(e) if e.is::<NoOutput>() => {
                if e.downcast_ref::<NoOutput>()
                    .is_some_and(|e| e.0.kind() == std::io::ErrorKind::BrokenPipe)
                {
                    // Our reader (such as `head`) has seen enough.
                    if ours {
                        stop_ours(host, op, started).await?;
                    }
                    return Ok(141);
                }
                return Err(fail(
                    "OUTPUT_FAILED",
                    format!(
                        "{e}. The command carries on over there. See its output again with: llmrc op {host} {op}"
                    ),
                ));
            }
            Err(e) if may_retry(&e) => {
                let since = *lost.get_or_insert_with(Instant::now);
                if since.elapsed() >= patience {
                    if !sent {
                        return Err(fail(
                            "UNREACHABLE",
                            format!("{} The command did not start", why(e)),
                        ));
                    }
                    let state = if started {
                        "it was started, and may still be running there"
                    } else {
                        "it may or may not have started"
                    };
                    eprintln!("error: LINK_LOST: {}. Command {op}: {state}", why(e));
                    eprintln!("next: llmrc op {host} {op}");
                    return Ok(LINK_LOST);
                }
                if started {
                    eprintln!("llmrc: link lost, reconnecting...");
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

pub fn not_stopped(host: &str, op: &str) -> anyhow::Error {
    fail(
        "STILL_RUNNING",
        format!("{op} was told to stop, but some of it is still running. See: llmrc op {host}"),
    )
}

/// On the way out. Whoever does not want to wait for it can press Ctrl+C again.
async fn stop_ours(host: &str, op: &str, started: bool) -> Result<()> {
    let unknown = |why: String| {
        let state = if started {
            "was started, and may still be running there"
        } else {
            "may have started, and may be running there"
        };
        eprintln!("llmrc: {why}the command {state}. To stop it: llmrc op {host} {op} --kill");
        Ok(())
    };
    let done = tokio::select! {
        k = kill(host, op) => k,
        _ = tokio::signal::ctrl_c() => return unknown(String::new()),
    };
    let done = match done {
        // Not as an error of its own: UNREACHABLE would say that it never started.
        Err(e) if may_retry(&e) => {
            return unknown(format!("could not stop it: {}\nllmrc: ", why(e)));
        }
        done => done?,
    };
    match done {
        Some(Killed::StillRunning) => return Err(not_stopped(host, op)),
        Some(Killed::Nothing) => eprintln!("llmrc: the command had already ended"),
        Some(Killed::Stopped) => eprintln!("llmrc: stopped the command"),
        None => eprintln!("llmrc: asked the command to stop"),
    }
    Ok(())
}

/// Start a command and return as soon as the host has it.
pub async fn start(host: &str, op: &str, spawn: Spawn) -> Result<()> {
    let link = Link::to(host).await?;
    let req = Req::Exec {
        op: op.into(),
        spawn: Some(spawn),
        from: 0,
    };
    let ask = async {
        let (_s, mut r) = link.request(&req).await?;
        answer::<()>(&mut r).await
    };
    let got = ask.await;
    link.close().await;
    got.map_err(|e| {
        if e.is::<Fail>() {
            return e;
        }
        fail(
            "LINK_LOST",
            format!(
                "{e:#}. The command may or may not have started; look for {op} in: llmrc op {host}"
            ),
        )
    })
}

/// None if it was asked to stop, but what became of that is not known.
pub async fn kill(host: &str, op: &str) -> Result<Option<Killed>> {
    let link = Link::to(host).await?;
    let ask = async {
        let (_s, mut r) = link.request(&Req::Kill { op: op.into() }).await?;
        answer::<()>(&mut r).await?;
        // Version 0.3.0 says no more than that.
        Ok(read_json(&mut r, MAX_FRAME).await.ok())
    };
    let got = ask.await;
    link.close().await;
    got
}

pub async fn ops(host: &str) -> Result<Vec<OpInfo>> {
    let link = Link::to(host).await?;
    let (_s, mut r) = link.request(&Req::Ops).await?;
    let got = answer(&mut r).await;
    link.close().await;
    got
}

/// Ctrl+] leaves the terminal running and returns.
const LEAVE: u8 = 0x1d;
const CTRL_C: u8 = 0x03;

type Keys = tokio::sync::mpsc::Receiver<Vec<u8>>;

/// Whether this key is among the ones typed. A Windows host asks the terminal
/// to describe keys in full, as ESC [ key ; scan ; character ; down ; ... _
fn pressed(typed: &[u8], key: u8) -> bool {
    typed.contains(&key)
        || String::from_utf8_lossy(typed).split("\x1b[").any(|part| {
            let Some((keys, _)) = part.split_once('_') else {
                return false;
            };
            let f: Vec<&str> = keys.split(';').collect();
            f.len() == 6 && f[2] == key.to_string() && f[3] == "1"
        })
}

/// Wait for the link, unless the person gives up first (None). Keys typed
/// before the first link are kept. Later ones are dropped: they were meant for
/// a screen that has since moved on.
async fn link_or_leave(
    host: &str,
    keys: &mut Keys,
    early: &mut Vec<u8>,
    first: bool,
) -> Result<Option<Link>> {
    let link = Link::to(host);
    tokio::pin!(link);
    loop {
        tokio::select! {
            l = &mut link => return l.map(Some),
            k = keys.recv() => match k {
                Some(k) if pressed(&k, LEAVE) || pressed(&k, CTRL_C) => return Ok(None),
                Some(k) if first => early.extend(k),
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }
}

pub async fn shell(host: &str, session: &str) -> Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(fail(
            "NO_TERMINAL",
            "`llmrc shell` needs a real terminal. In scripts use `llmrc exec`",
        ));
    }
    let (tx, mut keys) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let raw = tty::Raw::enter()?;
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = std::io::stdin().read(&mut buf) {
            if tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut seen: Option<u64> = None;
    let mut lost: Option<Instant> = None;
    let mut early = vec![];
    let mut first = true;
    loop {
        let attempt = async {
            let Some(link) = link_or_leave(host, &mut keys, &mut early, first).await? else {
                if first {
                    return Err(fail("CANCELLED", "left before the terminal was opened"));
                }
                return Ok(None);
            };
            let run = async {
                let (cols, rows) = tty::size();
                let (mut s, mut r) = link
                    .request(&Req::Shell {
                        session: session.into(),
                        cols,
                        rows,
                        from: seen,
                    })
                    .await?;
                answer::<()>(&mut r).await?;
                lost = None;
                first = false;
                if !early.is_empty() {
                    write_frame(&mut s, &[b"i", &std::mem::take(&mut early)]).await?;
                }
                let (note, mut from_host) = tokio::sync::mpsc::channel::<Result<Vec<u8>>>(16);
                tokio::spawn(async move {
                    loop {
                        let f = read_frame(&mut r, MAX_FRAME)
                            .await
                            .and_then(|f| f.context("link closed"));
                        let end = f.is_err();
                        if note.send(f).await.is_err() || end {
                            break;
                        }
                    }
                });
                let mut size = (cols, rows);
                let mut tick = tokio::time::interval(Duration::from_millis(400));
                loop {
                    tokio::select! {
                        f = from_host.recv() => {
                            let f = f.context("link closed")??;
                            match f.split_first() {
                                Some((b'o', d)) if d.len() >= 8 => {
                                    seen = Some(u64::from_be_bytes(d[..8].try_into()?));
                                    show(std::io::stdout(), &d[8..])?;
                                }
                                Some((b'x', d)) => return Ok(Some(serde_json::from_slice::<Exit>(d)?.code)),
                                _ => return Err(refusal(&f)),
                            }
                        }
                        k = keys.recv() => match k {
                            Some(k) if pressed(&k, LEAVE) => return Ok(None),
                            Some(k) => write_frame(&mut s, &[b"i", &k]).await?,
                            None => return Ok(None),
                        },
                        _ = tick.tick() => {
                            let now = tty::size();
                            if now != size {
                                size = now;
                                write_frame(&mut s, &[b"r", &serde_json::to_vec(&now)?]).await?;
                            }
                        }
                    }
                }
            };
            let out: Result<Option<i32>> = run.await;
            link.close().await;
            out
        };
        match attempt.await {
            Ok(end) => {
                drop(raw);
                match end {
                    Some(code) => return Ok(code),
                    None => {
                        eprintln!(
                            "\nllmrc: left the terminal running. Return with: llmrc shell {host} --session {session}"
                        );
                        return Ok(0);
                    }
                }
            }
            Err(e) if may_retry(&e) => {
                let since = *lost.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(300) {
                    return Err(e);
                }
                if since.elapsed() < Duration::from_millis(50) {
                    eprint!("\r\nllmrc: link lost, reconnecting... (Ctrl+] to leave)\r\n");
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

/// "office:Desktop/a.txt" is on a remote computer; "C:\a.txt" is not.
pub fn split_remote(s: &str) -> Option<(&str, &str)> {
    let (host, path) = s.split_once(':')?;
    let local =
        host.is_empty() || host.contains(['/', '\\', '.']) || (cfg!(windows) && host.len() == 1);
    (!local).then_some((host, path))
}

fn cut_short(e: anyhow::Error) -> anyhow::Error {
    if e.is::<Fail>() {
        return e;
    }
    fail(
        "CUT_SHORT",
        format!("the copy stopped halfway, so nothing was saved: {e:#}"),
    )
}

/// Where an upload ended up, from how the sending and the answer went.
fn landed(sent: Result<()>, answer: Result<String>) -> Result<String> {
    match (sent, answer) {
        (_, Ok(path)) => Ok(path),
        // If the host refused, its reason beats our broken pipe.
        (_, Err(no)) if no.is::<Fail>() => Err(no),
        // It only keeps a file that is complete.
        (Err(e), _) => Err(cut_short(e)),
        (Ok(()), Err(e)) => Err(fail(
            "LINK_LOST",
            format!(
                "{e:#}. The file may or may not have been saved; look there before copying it again"
            ),
        )),
    }
}

pub async fn copy(from: &str, to: &str) -> Result<String> {
    match (split_remote(from), split_remote(to)) {
        (None, Some((host, path))) => {
            let (f, info) = files::open(Path::new(from)).await?;
            let link = Link::to(host).await?;
            let run = async {
                let req = Req::Put {
                    path: path.into(),
                    name: info.name.clone(),
                    size: info.size,
                    mode: info.mode,
                };
                let (mut s, mut r) = link.request(&req).await.map_err(cut_short)?;
                let sent = files::send(f, info.size, &mut s).await;
                if sent.as_ref().is_err_and(|e| !e.is::<WriteError>()) {
                    // Our own file is the problem: there will be no answer.
                    return Err(cut_short(sent.unwrap_err()));
                }
                let path = landed(sent, answer::<String>(&mut r).await)?;
                Ok(format!(
                    "copied {} bytes to {host}:{}",
                    info.size,
                    clean_text(&path)
                ))
            };
            let out = run.await;
            link.close().await;
            out
        }
        (Some((host, path)), None) => {
            let target = files::target_here(to, path)?;
            let link = Link::to(host).await?;
            let run = async {
                let (_s, mut r) = link.request(&Req::Get { path: path.into() }).await?;
                let info: FileInfo = answer(&mut r).await?;
                files::receive(&mut r, &target, info.size, info.mode).await?;
                Ok(format!(
                    "copied {} bytes to {}",
                    info.size,
                    target.display()
                ))
            };
            // Ending at once would leave half a file behind.
            let out: Result<String> = tokio::select! {
                x = run => x,
                _ = tokio::signal::ctrl_c() => Err(fail("CANCELLED", "the copy was stopped, so nothing was saved")),
            };
            link.close().await;
            out.map_err(cut_short)
        }
        (Some(_), Some(_)) => bail!("copy to this computer first, then on to the other one"),
        (None, None) => bail!("one side must be remote, written as name:path"),
    }
}

/// "5432", "8080:5432" or "8080:192.168.1.9:80"
pub fn parse_forward(s: &str) -> Result<(u16, String, u16)> {
    let port = |p: &str| p.parse::<u16>().ok().filter(|p| *p > 0);
    let parts: Vec<&str> = s.split(':').collect();
    match parts[..] {
        [p] => port(p).map(|p| (p, "127.0.0.1".into(), p)),
        [l, p] => port(l)
            .zip(port(p))
            .map(|(l, p)| (l, "127.0.0.1".into(), p)),
        [l, h, p] if !h.is_empty() => port(l).zip(port(p)).map(|(l, p)| (l, h.into(), p)),
        _ => None,
    }
    .context("write ports as PORT, LOCAL:REMOTE or LOCAL:ADDRESS:REMOTE")
}

pub async fn forward(host: &str, spec: &str) -> Result<()> {
    let (local, to, port) = parse_forward(spec)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", local))
        .await
        .with_context(|| format!("cannot use port {local} on this computer"))?;
    let mut link = Link::to(host).await?;
    if !link.welcome.scopes.contains(&Scope::Forward) {
        return Err(fail(
            "NOT_ALLOWED",
            "this device was not given the Forward permission",
        ));
    }
    println!("127.0.0.1:{local} now reaches {to}:{port} through {host}. Press Ctrl+C to stop.");
    loop {
        let (tcp, _) = tokio::select! {
            c = listener.accept() => c?,
            _ = tokio::signal::ctrl_c() => break,
        };
        if link.conn.close_reason().is_some() {
            match Link::to(host).await {
                Ok(l) => std::mem::replace(&mut link, l).close().await,
                Err(e) => {
                    eprintln!("error: {}", told(&e));
                    continue;
                }
            }
        }
        let conn = link.conn.clone();
        let req = Req::Forward {
            host: to.clone(),
            port,
        };
        tokio::spawn(async move {
            let run = async {
                // If it cannot be reached, that must not look like a program
                // there with nothing to say.
                tcp.set_zero_linger()?;
                let (mut s, mut r) = conn.open_bi().await?;
                write_json(&mut s, &req).await?;
                answer::<()>(&mut r).await?;
                crate::host::pipe(tcp, &mut s, &mut r).await
            };
            if let Err(e) = run.await
                && let Some(f) = e.downcast_ref::<Fail>()
            {
                eprintln!("error: {f}");
            }
        });
    }
    link.close().await;
    Ok(())
}

pub async fn act(host: &str, events: Vec<Event>, shot: Option<Shot>) -> Result<(Acted, Vec<u8>)> {
    let link = Link::to(host).await?;
    let acting = !events.is_empty();
    let run = async {
        let (_s, mut r) = link.request(&Req::Act { events, shot }).await?;
        let acted: Acted = answer(&mut r).await?;
        let picture = read_frame(&mut r, MAX_FRAME)
            .await?
            .context("no picture arrived")?;
        Ok((acted, picture))
    };
    let out: Result<_> = run.await;
    link.close().await;
    out.map_err(|e| {
        if acting && e.downcast_ref::<Fail>().is_none() {
            // Repeating a click blindly could do harm.
            fail("LINK_LOST", format!("{e:#}. The action may or may not have happened; look with `llmrc shot {host}` before trying again"))
        } else {
            e
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards() {
        assert_eq!(
            parse_forward("5432").unwrap(),
            (5432, "127.0.0.1".into(), 5432)
        );
        assert_eq!(
            parse_forward("8080:80").unwrap(),
            (8080, "127.0.0.1".into(), 80)
        );
        assert_eq!(
            parse_forward("8080:nas:80").unwrap(),
            (8080, "nas".into(), 80)
        );
        for bad in ["", "0", "x", "1:2:3:4", "80::80", "99999"] {
            assert!(parse_forward(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_leave_key_is_seen_however_it_is_described() {
        assert!(pressed(b"\x1d", LEAVE));
        assert!(pressed(b"\x1b[17;29;0;1;8;1_\x1b[221;27;29;1;8;1_", LEAVE));
        // Letting go of it, another key, or the same text typed by hand.
        assert!(!pressed(b"\x1b[221;27;29;0;8;1_", LEAVE));
        assert!(!pressed(b"\x1b[65;30;97;1;0;1_", LEAVE));
        assert!(!pressed(b"221;27;29;1;8;1", LEAVE));
    }

    #[test]
    fn an_upload_is_only_called_lost_when_it_is() {
        let code = |sent, answer| {
            let e = landed(sent, answer).unwrap_err();
            e.downcast::<Fail>().unwrap().code
        };
        let broken = || anyhow::Error::from(WriteError::ClosedStream);
        assert_eq!(code(Err(broken()), Err(broken())), "CUT_SHORT");
        // All of it was sent, so it may be there.
        assert_eq!(code(Ok(()), Err(broken())), "LINK_LOST");
        let no = || Err(fail("NO_ACCESS", "no"));
        assert_eq!(code(Err(broken()), no()), "NO_ACCESS");
        assert_eq!(code(Ok(()), no()), "NO_ACCESS");
        assert_eq!(landed(Ok(()), Ok("a".into())).unwrap(), "a");
    }

    #[test]
    fn remote_paths() {
        assert_eq!(split_remote("office:a/b"), Some(("office", "a/b")));
        assert_eq!(split_remote("office:C:\\a"), Some(("office", "C:\\a")));
        for local in ["a.txt", "./a:b", "/tmp/x:y", ":x"] {
            assert_eq!(split_remote(local), None);
        }
    }
}
