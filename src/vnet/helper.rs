//! The part with administrator rights. It makes the card and passes packets
//! between it and one llmrc. It believes nothing it is told: see `packet`.

use std::{net::Ipv4Addr, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncRead, AsyncWrite, split},
    time::timeout,
};
use tun_rs::AsyncDevice;

use super::{
    card,
    channel::{self, In, Out},
    packet, system,
};

pub async fn run(user: &str) -> Result<()> {
    if !system::is_user(user) {
        bail!("{user:?} is not a user");
    }
    if !system::is_admin()? {
        bail!("the system starts this by itself. To switch it on: llmrc network on");
    }
    listen(user).await
}

#[cfg(unix)]
async fn listen(user: &str) -> Result<()> {
    use super::BUSY;
    use tokio::net::UnixStream;

    async fn turn_away(mut c: UnixStream, why: String) {
        // They may be gone already, and then need no answer.
        let _ = refuse(&mut c, &why).await;
    }
    let l = channel::listen(user)?;
    let next = async || loop {
        match l.accept().await {
            Ok((c, _)) => match channel::is_from(&c, user) {
                Ok(()) => break c,
                Err(e) => {
                    tokio::spawn(turn_away(c, e.to_string()));
                }
            },
            // Such as too many open files. It may pass; do not spin.
            Err(e) => {
                eprintln!("cannot take a connection: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    loop {
        let mut c = next().await;
        let work = serve(&mut c);
        tokio::pin!(work);
        loop {
            tokio::select! {
                r = &mut work => {
                    report(r);
                    break;
                }
                c = next() => {
                    tokio::spawn(turn_away(c, BUSY.into()));
                }
            }
        }
    }
}

/// Windows itself turns away a second one.
#[cfg(windows)]
async fn listen(user: &str) -> Result<()> {
    let mut pipe = channel::listen(user)?;
    loop {
        if let Err(e) = pipe.connect().await {
            // Somebody who left again at once.
            eprintln!("cannot take a connection: {e}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        } else {
            report(serve(&mut pipe).await);
        }
        pipe.disconnect().context("cannot start afresh")?;
    }
}

fn report(r: Result<()>) {
    if let Err(e) = r {
        eprintln!("{e:#}");
    }
}

/// Says why not, and gives them a moment to read it.
async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, why: &str) -> Result<()> {
    let end = why.floor_char_boundary(super::MTU);
    timeout(Duration::from_secs(2), async {
        let (from, to) = split(s);
        Out::new(to).send(&why.as_bytes()[..end]).await?;
        let mut from = In::new(from);
        while from.next().await?.is_some() {}
        Ok(())
    })
    .await?
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> Result<()> {
    match start(s).await {
        Ok(Some((ip, card))) => pass(s, ip, &card).await,
        Ok(None) => Ok(()),
        Err(e) => {
            // They may be gone already; what went wrong is reported either way.
            let _ = refuse(s, &format!("{e:#}")).await;
            Err(e)
        }
    }
}

/// None: they left without asking for anything.
async fn start<S: AsyncRead + Unpin>(s: &mut S) -> Result<Option<(Ipv4Addr, AsyncDevice)>> {
    // Reads nothing past the wish: nothing else is sent until we answer.
    let wish = timeout(Duration::from_secs(5), In::new(s).next())
        .await
        .context("no address was asked for")??;
    let Some(wish) = wish else {
        return Ok(None);
    };
    let ip = channel::read_wish(&wish)?;
    // Windows can take seconds over this.
    let card = tokio::task::spawn_blocking(move || card::up(ip)).await??;
    Ok(Some((ip, card)))
}

/// Until either side goes away. The card goes with it.
async fn pass<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    me: Ipv4Addr,
    card: &AsyncDevice,
) -> Result<()> {
    let (from, to) = split(s);
    let (mut from, mut to) = (In::new(from), Out::new(to));
    // Ready.
    to.send(&[]).await?;
    let out = async {
        let mut buf = vec![0; 1 << 16];
        loop {
            let n = card
                .recv(&mut buf)
                .await
                .context("the network card stopped working")?;
            let p = &buf[..n];
            if packet::leaves(p, me) {
                to.send(p).await?;
            } else if cfg!(target_os = "macos") && packet::own(p, me) {
                // macOS sends even what is meant for itself to the card.
                let _ = card.send(p).await;
            }
        }
    };
    let back = async {
        while let Some(p) = from.next().await? {
            if packet::enters(&p, me) {
                // A card that is full loses packets, as any network does. One
                // that is gone shows when reading from it.
                let _ = card.send(&p).await;
            }
        }
        Ok(())
    };
    tokio::select! {
        r = out => r,
        r = back => r,
    }
}
