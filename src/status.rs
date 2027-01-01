//! What `llmrc` and its window show: this computer and the others.

use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use crate::{client, config, group, host, links, net, proto::*, service, vnet};

/// One of the owner's other computers.
#[derive(Serialize)]
pub struct Computer {
    pub name: String,
    pub os: String,
    /// Its private address, while that network is on.
    pub ip: String,
    /// "" while this computer is not shared, "off", "unknown" or how it is
    /// reached.
    pub link: String,
    /// What it may do here, or None.
    pub may: Option<String>,
    /// None if it was added here.
    pub introduced_by: Option<String>,
    /// It names the private address of this other one, so it has none here.
    pub clash: Option<String>,
}

/// Somebody else's computer, or one allowed in without being in the group.
#[derive(Serialize)]
pub struct Guest {
    /// The key of the device; empty for one that is only controlled from here.
    pub id: String,
    pub name: String,
    pub os: String,
    pub may: String,
}

#[derive(Serialize)]
pub struct Status {
    pub name: String,
    pub sharing: bool,
    pub stopped: bool,
    /// Taken out of its group by another computer.
    pub removed: bool,
    /// It starts sharing by itself when its owner logs in.
    pub at_login: bool,
    /// The public half of the last code made here.
    pub code: Option<String>,
    /// That code was not used. It may be too old by now.
    pub code_unused: bool,
    pub ip: Option<String>,
    pub network: String,
    /// Whether it can also be used while it is locked. None where that cannot be
    /// chosen: only Windows needs it.
    pub lockscreen: Option<&'static str>,
    pub ours: Vec<Computer>,
    /// Computers of others that this one can control.
    pub theirs: Vec<Guest>,
    pub guests: Vec<Guest>,
}

/// How this computer reaches the others, if it is keeping links to them.
pub async fn online() -> Result<links::State> {
    let Some(own) = net::own_host()? else {
        return Ok(links::State::default());
    };
    let ask = async {
        let (ep, conn, _) = net::login_to(own.id.parse()?, &own).await?;
        let (mut s, mut r) = conn.open_bi().await?;
        write_json(&mut s, &Req::Online).await?;
        let out = client::answer(&mut r).await;
        conn.close(0u32.into(), b"done");
        ep.close().await;
        out
    };
    tokio::time::timeout(Duration::from_secs(5), ask).await?
}

#[cfg(windows)]
fn lockscreen() -> Result<Option<&'static str>> {
    use crate::lockscreen::{State, state};
    Ok(Some(match state()? {
        State::Off => "off",
        State::On => "on",
        State::Old => "old",
        State::Other => "other",
    }))
}

#[cfg(not(windows))]
fn lockscreen() -> Result<Option<&'static str>> {
    Ok(None)
}

pub async fn status() -> Result<Status> {
    let (sharing, stopped) = (host::running()?, config::stopped()?);
    let (me, group, peers) = (
        config::key("host")?.public().to_string(),
        group::load()?,
        config::peers()?,
    );
    let hosts = config::hosts()?;
    let online = online().await;
    let network = match &online {
        Ok(o) if !o.network.is_empty() => o.network.clone(),
        _ if vnet::PART.is_on() && !sharing => {
            "waits for this computer to be shared (llmrc up)".into()
        }
        _ => String::new(),
    };
    let (mut ours, mut theirs) = (vec![], vec![]);
    for (name, h) in &hosts {
        let Some(note) = group.note(&h.id) else {
            theirs.push(Guest {
                id: String::new(),
                name: name.clone(),
                os: h.os.clone(),
                may: String::new(),
            });
            continue;
        };
        let link = match &online {
            _ if !sharing => "",
            // Then it keeps no links, so it cannot tell.
            _ if stopped => "unknown",
            Err(_) => "unknown",
            Ok(now) => now
                .online
                .iter()
                .find(|o| o.id == h.id)
                .map_or("off", |o| &o.route),
        };
        let clash = group.clash(note).filter(|_| network == "on");
        ours.push(Computer {
            introduced_by: group.introducer(&me, &h.id, &hosts),
            clash: clash.map(|o| config::name_here(&hosts, &o.id).unwrap_or(&o.name).into()),
            name: name.clone(),
            os: h.os.clone(),
            ip: if network == "on" && clash.is_none() {
                note.ip.to_string()
            } else {
                String::new()
            },
            link: link.into(),
            may: peers.get(&note.device).map(|p| crate::scopes(&p.scopes)),
        });
    }
    let code = config::pending()?;
    Ok(Status {
        name: config::computer_name(),
        sharing,
        stopped,
        // If that cannot be told, promise nothing.
        at_login: service::installed().unwrap_or(false),
        removed: group.was_removed(&me),
        code_unused: code.check.is_some(),
        code: code.check.or(code.used),
        ip: group
            .note(&me)
            .filter(|_| network == "on")
            .map(|n| n.ip.to_string()),
        network,
        lockscreen: lockscreen()?,
        ours,
        theirs,
        guests: peers
            .into_iter()
            .filter(|(id, _)| group.by_device(id).is_none())
            .map(|(id, p)| Guest {
                id,
                name: p.name,
                os: String::new(),
                may: crate::scopes(&p.scopes),
            })
            .collect(),
    })
}

pub async fn print() -> Result<()> {
    let s = status().await?;
    let state = match (s.sharing, s.stopped) {
        (true, false) => "shared",
        (true, true) => "stopped by `llmrc stop`",
        (false, _) => "not shared (start with: llmrc up)",
    };
    println!("this computer: {}, {state}", s.name);
    if s.removed {
        println!("It was removed from its group. To join one again: llmrc leave");
    }
    if let Some(ip) = s.ip {
        println!("its private address, for any program: {ip}");
    } else if !s.network.is_empty() {
        println!("private network: {}", s.network);
    }
    if s.ours.is_empty() {
        println!("your other computers: none yet (llmrc add <code>)");
    } else {
        println!("your other computers:");
    }
    let mut clashes = vec![];
    for c in s.ours {
        let may = match c.may {
            Some(what) => format!("may control this one: {what}"),
            None => "may not control this one".into(),
        };
        if let Some(other) = &c.clash {
            clashes.push(format!(
                "{0} names the private address of {other}, so it has none here. If both are yours, run `llmrc leave` on {0} and add it again. If you do not know it: llmrc remove {0}",
                c.name
            ));
        }
        let by = c.introduced_by.map(|n| format!("introduced by {n}"));
        let parts = [c.name, c.os, c.ip, c.link, may, by.unwrap_or_default()];
        let parts: Vec<_> = parts.into_iter().filter(|p| !p.is_empty()).collect();
        println!("  {}", parts.join("  "));
    }
    for c in clashes {
        println!("{c}");
    }
    if !s.theirs.is_empty() {
        println!("computers of others you can control:");
    }
    for c in s.theirs {
        println!("  {}  {}", c.name, c.os);
    }
    for g in s.guests {
        println!("guest allowed in: {}  {}", g.name, g.may);
    }
    println!("help: llmrc --help    guide for AI agents: llmrc skill");
    Ok(())
}
