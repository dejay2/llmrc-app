//! What the owner can do with their computers. Used by the command line and by
//! the window alike, so it prints nothing and asks nothing.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::{config, group, host, net, proto::*, service, status};

/// One of our own computers, by the name used here.
pub fn in_group(name: &str) -> Result<group::Note> {
    let (hosts, group) = (config::hosts()?, group::load()?);
    let note = hosts.get(name).and_then(|h| group.note(&h.id));
    note.cloned().ok_or_else(|| {
        fail(
            "UNKNOWN_HOST",
            format!("{name:?} is not one of your group. Run `llmrc` to see who is"),
        )
    })
}

/// What a device of the group is called here.
pub fn name_of(device: &str) -> Result<Option<String>> {
    let (hosts, group) = (config::hosts()?, group::load()?);
    let id = group.by_device(device).map(|n| &n.id);
    let host = hosts.into_iter().find(|(_, h)| Some(&h.id) == id);
    Ok(host.map(|(name, _)| name))
}

/// Who may control this computer: the key and name of each, and what it may do.
/// One of the group goes by its name here, as in every other command. What it
/// calls itself may be the same as another.
pub fn devices() -> Result<Vec<(String, String, Vec<Scope>)>> {
    let with_name = |(id, p): (String, config::Peer)| {
        let name = name_of(&id)?.unwrap_or(p.name);
        Ok((id, name, p.scopes))
    };
    config::peers()?.into_iter().map(with_name).collect()
}

/// Stop one from controlling this computer, by its name or the start of its key.
/// Returns its name.
pub fn revoke(who: &str) -> Result<String> {
    let mut found = devices()?;
    found.retain(|(id, name, _)| name == who || (who.len() >= 6 && id.starts_with(who)));
    match &found[..] {
        [] => bail!("no device called {who:?}. See: llmrc devices"),
        [(id, name, _)] => {
            config::revoke_device(id)?;
            Ok(name.clone())
        }
        many => {
            let ids: Vec<_> = many.iter().map(|(id, ..)| &id[..10]).collect();
            bail!(
                "more than one device is called {who:?}, so nothing was changed. Say which with its id: {}",
                ids.join(" or ")
            )
        }
    }
}

/// Pass on what we know, or that we are leaving. Returns who was not reached.
async fn tell_everyone(leaving: Option<&str>) -> Result<Vec<String>> {
    let (me, group) = (config::key("host")?.public().to_string(), group::load()?);
    let mut tries = vec![];
    for (name, h) in config::hosts()? {
        if h.id == me || group.note(&h.id).is_none() {
            continue;
        }
        let mut news = group.news();
        news.removed.extend(leaving.map(String::from));
        let tell = async move {
            let work = async {
                let link = net::Link::to(&name).await?;
                let done = link.tell(news).await;
                link.close().await;
                done
            };
            let done = tokio::time::timeout(Duration::from_secs(6), work).await;
            (!matches!(done, Ok(Ok(())))).then_some(name)
        };
        tries.push(tokio::spawn(tell));
    }
    let mut missed = vec![];
    for t in tries {
        missed.extend(t.await?);
    }
    Ok(missed)
}

/// How long a code works, in seconds.
pub const CODE_LIFE: u64 = 600;

/// A code that lets one more computer in. `only` is for somebody else's; empty
/// means everything, for one of the owner's own.
pub fn new_code(only: &[Scope]) -> Result<Ticket> {
    let relay = config::relay()?;
    let seed = iroh::SecretKey::generate().to_bytes();
    let mut secret = [0u8; 16];
    secret.copy_from_slice(&seed[..16]);
    let guest = !only.is_empty();
    let ticket = Ticket {
        host: config::key("host")?.public(),
        secret,
        guest,
        // Without a relay there is nobody to ask where this computer is, so
        // the code says so itself.
        addrs: match relay.as_str() {
            "none" => net::own_addresses()?,
            _ => vec![],
        },
        relay,
    };
    config::set_pending(&config::Pending {
        check: Some(ticket.key().public().to_string()),
        used: None,
        expires: config::now() + CODE_LIFE,
        scopes: everything_or(only),
        guest,
    })?;
    Ok(ticket)
}

pub fn everything_or(only: &[Scope]) -> Vec<Scope> {
    if only.is_empty() {
        ALL_SCOPES.to_vec()
    } else {
        only.to_vec()
    }
}

/// Let another computer of the group control this one. Returns who introduced
/// it, if it was not added here.
pub fn allow(computer: &str, scopes: Vec<Scope>) -> Result<Option<String>> {
    let note = in_group(computer)?;
    let peer = config::Peer {
        name: computer.into(),
        scopes,
        added: config::now(),
    };
    config::allow(&note.device, peer)?;
    let me = config::key("host")?.public().to_string();
    Ok(group::load()?.introducer(&me, &note.id, &config::hosts()?))
}

pub struct Removed {
    /// This computer was itself removed, so the others do not listen to it.
    pub only_here: bool,
    pub missed: Vec<String>,
    /// Others that were the same computer, as they used the same login key.
    pub twins: Vec<String>,
    /// Those it introduced. They stay, as they may be the owner's.
    pub brought: Vec<String>,
}

/// Take a computer out of the group.
pub async fn remove(computer: &str) -> Result<Removed> {
    let note = in_group(computer)?;
    let (me, hosts) = (config::key("host")?.public().to_string(), config::hosts()?);
    let before = group::load()?;
    group::remove(&note.id)?;
    let (mut twins, mut brought) = (vec![], vec![]);
    for n in before.brought_by(&me, &note.id) {
        if n.device != note.device {
            brought.push(named(&hosts, n));
        }
    }
    for n in before.others(&me) {
        if n.device == note.device && n.id != note.id {
            twins.push(named(&hosts, n));
        }
    }
    let only_here = group::load()?.was_removed(&me);
    let missed = if !only_here && net::own_host()?.is_none() {
        tell_everyone(None).await?
    } else {
        vec![]
    };
    Ok(Removed {
        only_here,
        missed,
        twins,
        brought,
    })
}

fn named(hosts: &config::Hosts, n: &group::Note) -> String {
    config::name_here(hosts, &n.id).unwrap_or(&n.name).into()
}

/// Take this computer out of the group. Returns who could not be told.
pub async fn leave() -> Result<Vec<String>> {
    let me = config::key("host")?.public().to_string();
    let missed = tell_everyone(Some(&me)).await?;
    group::forget()?;
    Ok(missed)
}

/// Share this computer, now and at each login. Returns once others can really
/// reach it, and with what the owner should know.
pub async fn share() -> Result<Option<String>> {
    config::set_stopped(false)?;
    let note = service::install()?;
    let start = Instant::now();
    loop {
        let online = if host::running()? {
            status::online().await.ok()
        } else {
            None
        };
        let waited = start.elapsed().as_secs();
        match online {
            // A code made now would lack the address outside. Not every router
            // has one to give, so do not wait long for it.
            Some(now) if !now.looking || waited >= 8 => return Ok(note),
            None if waited >= 20 => {
                return Err(fail(
                    "NOT_STARTED",
                    "llmrc was asked to share this computer, but did not start within 20 seconds. To see why, run: llmrc host",
                ));
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Stop sharing, now and at the next login. Returns whether it started by
/// itself, and whether it was running.
pub async fn stop_sharing() -> Result<(bool, bool)> {
    // Both, even if one fails.
    match (service::remove(), host::quit().await) {
        (Ok(started_itself), Ok(was_running)) => Ok((started_itself, was_running)),
        (Err(e), Ok(_)) => {
            bail!("this computer is not shared now, but may be again when you next log in: {e:#}")
        }
        (Ok(_), Err(e)) => Err(e),
        (Err(a), Err(b)) => bail!("{b:#}. It may also start again when you next log in: {a:#}"),
    }
}

pub struct Added {
    pub name: String,
    pub os: String,
    pub scopes: Vec<Scope>,
    /// It is the owner's own, and in the group now.
    pub ours: bool,
    /// The relay it uses, if that is not the one used here.
    pub other_relay: Option<String>,
    /// The link broke before it could say which other computers there are.
    pub cut_short: bool,
    /// How many other computers the group has now.
    pub others: usize,
}

/// Use a code from another computer. Is that the owner's own? `ask` is only used
/// when nobody has said, and the code and the group do not tell.
pub async fn add(
    code: &str,
    name: Option<&str>,
    mine: Option<bool>,
    ask: impl FnOnce() -> Result<bool>,
) -> Result<Added> {
    let ticket: Ticket = code.parse()?;
    let id = ticket.host.to_string();
    let (own, group) = (group::own()?, group::load()?);
    if id == own.id {
        return Err(fail(
            "OWN_CODE",
            "that code is from this computer itself. Use it on the other one. It still works",
        ));
    }
    if group.was_removed(&own.id) {
        return Err(group::removed_before());
    }
    let joins = match mine {
        _ if ticket.guest => false,
        Some(m) => m,
        None => group.note(&id).is_some() || ask()?,
    };
    let join = joins.then_some(Join { note: own });
    let link = net::Link::pair(&ticket, join).await.map_err(no_way_in)?;
    let mut w = link.welcome.clone();
    // It has no say in this.
    w.group = w.group.filter(|_| joins);
    let ours = w.group.is_some();
    let same_relay = ticket.relay == config::relay()?;
    let name = config::add_host(
        name,
        &w.name,
        config::Known {
            id,
            relay: if ours && same_relay {
                config::GROUP_RELAY.into()
            } else {
                ticket.relay.clone()
            },
            addrs: w.addrs,
            os: w.os.clone(),
        },
    )?;
    let mut added = Added {
        name,
        os: w.os,
        scopes: w.scopes,
        ours,
        other_relay: (ours && !same_relay).then_some(ticket.relay),
        cut_short: false,
        others: 0,
    };
    if ours {
        added.cut_short = link.swap_news().await.is_err();
        let me = config::key("host")?.public().to_string();
        added.others = group::load()?.others(&me).count();
    }
    link.close().await;
    Ok(added)
}

/// The first meeting is the hard one: nobody can introduce the two yet.
fn no_way_in(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<Fail>() {
        Ok(f) if f.code == "UNREACHABLE" => fail(
            "UNREACHABLE",
            format!(
                "{}. If they are in different places, that router may not let it in. Add them while both are on the same network, or make the code on this computer and add it on that one. They stay in touch afterwards",
                f.msg
            ),
        ),
        Ok(f) => f.into(),
        Err(e) => e,
    }
}
