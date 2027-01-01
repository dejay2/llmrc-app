//! What this computer knows about the others in its group.
//!
//! Each computer signs a note about itself, and the notes are passed around.
//! The list of removed computers only ever grows. So everyone ends up with the
//! same picture, whatever order the news arrives in. News can never give
//! anybody control of this computer; it can only take access away.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use anyhow::{Context, Result};
use iroh::{EndpointId, PublicKey, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::{
    config::{self, Known},
    net,
    proto::fail,
    vnet,
};

/// Far more than anyone owns, and a limit on what a bad one can make us hold.
const MAX_COMPUTERS: usize = 64;
/// Most keys of removed computers, two for each. Room is kept for everybody
/// still in the group, so removing one never fails for lack of it. When it is
/// full, nobody new can join: that way nobody removed gets back in either. All
/// of it always fits in one piece of news (`proto::MAX_NEWS`).
const MAX_KEYS: usize = 12_000;
/// How many keys may come in within an hour: those of new computers, and of
/// removed ones we never knew. From one computer, and from all together.
const KEYS_FROM_ONE: usize = 2 * MAX_COMPUTERS;
const KEYS_FROM_ALL: usize = 2 * KEYS_FROM_ONE;
pub const HOUR: u64 = 3600;
const MAX_ADDRS: usize = 12;
/// How far in the future a note may claim to be written: clocks differ.
const MAX_AHEAD: u64 = 24 * 3600;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Note {
    /// The key it answers under.
    pub id: String,
    /// The key it signs in to others with.
    pub device: String,
    pub name: String,
    pub os: String,
    /// Where it was last reachable.
    pub addrs: Vec<SocketAddr>,
    /// Its address for `llmrc network`.
    pub ip: Ipv4Addr,
    /// Goes up with each change. The highest wins.
    pub n: u64,
    /// By both keys, so nobody can pass off another's key as their own.
    pub sigs: [String; 2],
}

impl Note {
    fn message(&self) -> Result<Vec<u8>> {
        let what = (
            "llmrc-note-v1",
            &self.id,
            &self.device,
            &self.name,
            &self.os,
            &self.addrs,
            self.ip,
            self.n,
        );
        Ok(serde_json::to_vec(&what)?)
    }

    fn sign(&mut self, host: &SecretKey, device: &SecretKey) -> Result<()> {
        let m = self.message()?;
        self.sigs = [host, device].map(|k| data_encoding::HEXLOWER.encode(&k.sign(&m).to_bytes()));
        Ok(())
    }

    /// Really written by the computer it is about, and harmless to use.
    fn good(&self) -> bool {
        let signed = |key: &str, sig: &str, m: &[u8]| {
            let sig = data_encoding::HEXLOWER.decode(sig.as_bytes()).ok();
            let sig = sig.and_then(|b| <[u8; Signature::LENGTH]>::try_from(b).ok());
            let id = key.parse::<PublicKey>().ok();
            id.zip(sig).is_some_and(|(k, s)| {
                k.to_string() == key && k.verify(m, &Signature::from_bytes(&s)).is_ok()
            })
        };
        self.name == config::clean_name(&self.name)
            && self.os.len() <= 16
            && self.os.bytes().all(|b| b.is_ascii_alphanumeric())
            && self.addrs.len() <= MAX_ADDRS
            && vnet::valid(self.ip)
            && self.n <= config::now() + MAX_AHEAD
            && self.message().is_ok_and(|m| {
                signed(&self.id, &self.sigs[0], &m) && signed(&self.device, &self.sigs[1], &m)
            })
    }
}

/// What computers tell each other.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct News {
    /// Of two with the same private address, the one that has it comes first.
    pub notes: Vec<Note>,
    /// Both keys of each.
    pub removed: Vec<String>,
    /// Who introduced each one, as far as the sender knows.
    #[serde(default)]
    pub via: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
pub struct Group {
    /// This computer's own note is one of them.
    notes: BTreeMap<String, Note>,
    removed: BTreeSet<String>,
    /// Who told us about each one, in the order we heard.
    #[serde(default)]
    heard: Vec<(String, String)>,
    /// Who introduced it to the one that told us, if that was another.
    #[serde(default)]
    origin: BTreeMap<String, String>,
    /// The names of removed computers that introduced one still here.
    #[serde(default)]
    gone: BTreeMap<String, String>,
    /// Who has each private address.
    #[serde(default)]
    ips: BTreeMap<Ipv4Addr, String>,
    /// When, from whom and how many keys came in during the last hour.
    #[serde(default)]
    lately: Vec<(u64, String, usize)>,
    /// One that was removed did not fit in the list. So nobody new may join ever
    /// again, or it could be that one.
    #[serde(default)]
    full: bool,
    /// The one that used our code while we knew nobody else. If it is in a
    /// group, we join that with its first news.
    #[serde(default)]
    first: Option<String>,
}

/// What changed for one computer, for the activity log.
#[derive(Debug, PartialEq)]
pub enum Change {
    New { name: String, from: String },
    Gone { name: String, device: String },
}

impl Group {
    pub fn others<'a>(&'a self, me: &str) -> impl Iterator<Item = &'a Note> {
        self.notes.values().filter(move |n| n.id != me)
    }

    pub fn note(&self, id: &str) -> Option<&Note> {
        self.notes.get(id)
    }

    pub fn by_device(&self, device: &str) -> Option<&Note> {
        self.notes.values().find(|n| n.device == device)
    }

    /// Whether a new computer with this note could join.
    pub fn may_admit(&self, me: &str, note: &Note) -> Result<()> {
        if self.was_removed(me) {
            return Err(fail(
                "REMOVED",
                "the computer that made this code was itself removed from its group. Run `llmrc leave` there, then `llmrc pair` for a new code",
            ));
        }
        if self.was_removed(&note.id) || self.was_removed(&note.device) {
            return Err(removed_before());
        }
        let known = self.notes.get(&note.id);
        if known.is_some_and(|k| k.device != note.device) || !note.good() {
            return Err(fail(
                "BAD_REQUEST",
                "that computer's note about itself was not accepted. Are both on the same llmrc version, with the right date and time?",
            ));
        }
        if known.is_none() && self.notes.len() >= MAX_COMPUTERS {
            return Err(fail("GROUP_FULL", "the group is full. Remove one first"));
        }
        if known.is_none() && !self.has_room(2) {
            return Err(fail(
                "GROUP_FULL",
                "so many computers were removed from this group that it takes in no new ones. To start a new group, run `llmrc leave` on each computer and add them again",
            ));
        }
        Ok(())
    }

    /// By either of its keys.
    pub fn was_removed(&self, key: &str) -> bool {
        self.removed.contains(key)
    }

    /// Whether this many more keys can be removed some day.
    fn has_room(&self, keys: usize) -> bool {
        !self.full && self.removed.len() + 2 * self.notes.len() + keys <= MAX_KEYS
    }

    /// Makes room for keys that `from` brings. `free`: whatever the hour.
    fn take_keys(&mut self, now: u64, from: &str, keys: usize, free: bool) -> bool {
        if !self.has_room(keys) {
            self.full |= !self.has_room(1);
            return false;
        }
        if free {
            return true;
        }
        let recent = |at: u64| at <= now && now - at < HOUR;
        let (mut one, mut all) = (keys, keys);
        for (_, by, n) in self.lately.iter().filter(|l| recent(l.0)) {
            all += n;
            one += if by == from { *n } else { 0 };
        }
        if one > KEYS_FROM_ONE || all > KEYS_FROM_ALL {
            return false;
        }
        self.lately.retain(|l| recent(l.0));
        match self.lately.last_mut() {
            Some((at, by, n)) if *at == now && by == from => *n += keys,
            _ => self.lately.push((now, from.into(), keys)),
        }
        true
    }

    /// Who has this address: whoever we knew to have it first. Nothing in a
    /// note decides it, as a key can be made to fit any address in seconds and a
    /// date can be made up.
    pub fn by_ip(&self, ip: Ipv4Addr) -> Option<&Note> {
        let holds = |n: &Note| self.ips.get(&ip) == Some(&n.id);
        // Our own was not heard from anybody, and goes first.
        let heard = |n: &Note| self.heard.iter().position(|(id, _)| *id == n.id);
        let claims = self.notes.values().filter(|n| n.ip == ip);
        claims.min_by_key(|n| (!holds(n), heard(n), first_pick(&n.id) != ip, &n.id))
    }

    /// The computer that has the private address this one names, if that is
    /// another.
    pub fn clash(&self, n: &Note) -> Option<&Note> {
        self.by_ip(n.ip).filter(|o| o.id != n.id)
    }

    /// Each computer writes its own address in its note, so it could name one
    /// that belongs to another. Whoever had it keeps it.
    fn share_out(&mut self) {
        let claimed: BTreeSet<_> = self.notes.values().map(|n| n.ip).collect();
        let holder = |ip| Some((ip, self.by_ip(ip)?.id.clone()));
        self.ips = claimed.into_iter().filter_map(holder).collect();
    }

    /// Who introduced computer `id` here, in words. None if it was added here.
    pub fn introducer(&self, me: &str, id: &str, hosts: &config::Hosts) -> Option<String> {
        let (_, by) = self.heard.iter().find(|(h, _)| h == id)?;
        if by == me || by == id {
            return None;
        }
        let name = |id: &String| {
            let own = || self.note(id).map(|n| &n.name).or(self.gone.get(id));
            let name = config::name_here(hosts, id).or_else(|| Some(own()?.as_str()));
            let name = name.unwrap_or("another computer");
            let gone = if self.was_removed(id) {
                " (since removed)"
            } else {
                ""
            };
            format!("{name}{gone}")
        };
        Some(match self.origin.get(id) {
            Some(from) => format!("{} through {}", name(from), name(by)),
            None => name(by),
        })
    }

    /// Those that computer `id` introduced, directly or through one of them.
    pub fn brought_by<'a>(&'a self, me: &str, id: &'a str) -> Vec<&'a Note> {
        let mut by = BTreeSet::from([id]);
        loop {
            let before = by.len();
            for (h, from) in &self.heard {
                let origin = self.origin.get(h).unwrap_or(from);
                if from != me && (by.contains(from.as_str()) || by.contains(origin.as_str())) {
                    by.insert(h);
                }
            }
            if by.len() == before {
                break;
            }
        }
        let others = self.others(me).filter(|n| n.id != id);
        others.filter(|n| by.contains(n.id.as_str())).collect()
    }

    pub fn news(&self) -> News {
        let mut notes: Vec<_> = self.notes.values().cloned().collect();
        notes.sort_by_key(|n| self.clash(n).is_some());
        let first = |(id, by): &(String, String)| {
            let origin = self.origin.get(id).unwrap_or(by);
            (id.clone(), origin.clone())
        };
        News {
            notes,
            removed: self.removed.iter().cloned().collect(),
            via: self.heard.iter().map(first).collect(),
        }
    }

    /// The same for two computers that know the same things.
    pub fn digest(&self) -> u64 {
        // FNV-1a: must come out the same in every version of llmrc.
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        let mut add = |s: &str| {
            for b in s.bytes().chain(*b"\n") {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        for n in self.notes.values() {
            add(&n.id);
            add(&n.n.to_string());
        }
        self.removed.iter().for_each(|id| add(id));
        h
    }

    /// Whether this is a key of a computer in the group.
    fn is_known(&self, me: &str, key: &str) -> bool {
        key == me || self.notes.values().any(|n| n.id == key || n.device == key)
    }

    /// Takes out the computer with this key, and any other that shares one with
    /// it: a stolen computer may have given itself a second identity.
    fn take_out(&mut self, me: &str, key: String) -> Vec<Change> {
        let (mut out, mut keys) = (vec![], vec![key]);
        while let Some(key) = keys.pop() {
            if !self.removed.insert(key.clone()) {
                continue;
            }
            let has = |n: &&Note| n.id == key || n.device == key;
            let found: Vec<_> = self.notes.values().filter(has).cloned().collect();
            for n in found {
                keys.extend([n.id.clone(), n.device.clone()]);
                // Its own note stays, as it is still this computer.
                if n.id == me {
                    continue;
                }
                self.notes.remove(&n.id);
                self.heard.retain(|(h, _)| *h != n.id);
                self.origin.remove(&n.id);
                self.gone.insert(n.id, n.name.clone());
                out.push(Change::Gone {
                    name: n.name,
                    device: n.device,
                });
            }
        }
        let (heard, origin) = (&self.heard, &self.origin);
        self.gone.retain(|id, _| {
            heard.iter().any(|(_, by)| by == id) || origin.values().any(|o| o == id)
        });
        out
    }

    /// Takes in what computer `from` says. `me` is this one.
    fn merge(&mut self, now: u64, me: &str, from: &str, news: News) -> Vec<Change> {
        let mut out = vec![];
        // It left or was taken out, so what others say no longer matters. Its
        // owner can still shut others out.
        if self.removed.contains(me) && from != me {
            return out;
        }
        // The group it joins may have a long past, and its owner chose to join.
        let alone = self.others(me).next().is_none();
        let by_our_code = self.first.take_if(|f| f == from).is_some()
            && news.notes.iter().any(|n| n.id != me && n.id != from);
        let joining = from != me && alone || by_our_code;
        let free = joining || from == me;
        for key in news.removed {
            if !self.removed.contains(&key)
                && (self.is_known(me, &key) || is_key(&key) && self.take_keys(now, from, 1, free))
            {
                out.extend(self.take_out(me, key));
            }
        }
        // Nobody can have used the address of a computer that joins. So if the
        // group has that one already, this computer takes another. From then on
        // it never gives it up.
        let own = self.note(me).map(|n| n.ip).filter(|_| joining);
        let first = news.notes.iter().find(|n| Some(n.ip) == own);
        let first = first.filter(|n| n.id != me).map(|n| n.id.clone());
        for note in news.notes {
            let gone = [&note.id, &note.device].map(|k| self.removed.contains(k));
            if gone != [false, false] {
                // Whoever removed it may not have known both of its keys.
                if gone != [true, true]
                    && note.id != me
                    && note.good()
                    && (self.is_known(me, &note.id)
                        || self.is_known(me, &note.device)
                        || self.take_keys(now, from, 1, free))
                {
                    out.extend(self.take_out(me, note.id));
                    out.extend(self.take_out(me, note.device.clone()));
                    out.push(Change::Gone {
                        name: note.name,
                        device: note.device,
                    });
                }
                continue;
            }
            let known = self.notes.get(&note.id);
            if note.id == me
                || known.is_some_and(|k| k.n >= note.n || k.device != note.device)
                || known.is_none() && self.notes.len() >= MAX_COMPUTERS
                || !note.good()
            {
                continue;
            }
            if known.is_none() {
                if !self.take_keys(now, from, 2, free) {
                    continue;
                }
                if let Some(o) = news.via.get(&note.id)
                    && ![me, from, &note.id].contains(&o.as_str())
                    && is_key(o)
                {
                    self.origin.insert(note.id.clone(), o.clone());
                }
                if alone && from == me {
                    self.first = Some(note.id.clone());
                }
                self.heard.push((note.id.clone(), from.into()));
                out.push(Change::New {
                    name: note.name.clone(),
                    from: from.into(),
                });
            }
            self.notes.insert(note.id.clone(), note);
            self.share_out();
        }
        if let Some((ip, id)) = own.zip(first).filter(|(_, id)| self.notes.contains_key(id)) {
            self.ips.insert(ip, id);
        }
        out
    }

    /// The address in `note`, unless it was another's when we joined the group.
    fn own_ip(&self, note: &Note) -> Ipv4Addr {
        match self.clash(note) {
            Some(_) => self.free_ip(&note.id),
            None => note.ip,
        }
    }

    fn free_ip(&self, id: &str) -> Ipv4Addr {
        let mut n = first_pick(id).to_bits();
        loop {
            let ip = vnet::nth(n);
            if vnet::valid(ip) && !self.notes.values().any(|o| o.ip == ip && o.id != id) {
                return ip;
            }
            n = n.wrapping_add(1);
        }
    }
}

/// A key in the one way we write it, so that each takes up one place.
fn is_key(s: &str) -> bool {
    s.parse::<EndpointId>().is_ok_and(|k| k.to_string() == s)
}

/// The address a computer takes if nobody else has it. Follows from its key, so
/// two seldom take the same. It is no proof of whose it is.
fn first_pick(id: &str) -> Ipv4Addr {
    let seed = id.parse::<EndpointId>().map(|k| *k.as_bytes());
    let b = seed.unwrap_or([7; 32]);
    let mut n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    while !vnet::valid(vnet::nth(n)) {
        n = n.wrapping_add(1);
    }
    vnet::nth(n)
}

pub fn load() -> Result<Group> {
    config::load("group.json")
}

/// Finishes what a failure or a crash cut short.
pub fn catch_up(me: &str, group: &Group) -> Result<()> {
    let hosts = config::hosts()?;
    let has = |n: &Note| hosts.values().any(|h| h.id == n.id);
    let done = group.others(me).all(has) && !hosts.values().any(|h| group.was_removed(&h.id));
    if done || group.was_removed(me) {
        return Ok(());
    }
    settle(me)
}

/// Brings the list of computers up to date. Safe to repeat.
fn settle(me: &str) -> Result<()> {
    config::update_hosts(|hosts| {
        // As it is now that nobody else can change the list: this computer may
        // have left the group a moment ago.
        let group = load()?;
        hosts.retain(|_, h| !group.removed.contains(&h.id));
        for n in group.others(me).filter(|_| !group.was_removed(me)) {
            if let Some(h) = hosts.values_mut().find(|h| h.id == n.id) {
                h.os = n.os.clone();
                if !n.addrs.is_empty() {
                    h.addrs = n.addrs.clone();
                }
                continue;
            }
            let name = config::free_name(hosts, &n.name, &n.id);
            let known = Known {
                id: n.id.clone(),
                relay: config::GROUP_RELAY.into(),
                addrs: n.addrs.clone(),
                os: n.os.clone(),
            };
            hosts.insert(name, known);
        }
        Ok(())
    })
}

/// Takes access away from those that `changes` took out, and from `others`.
fn revoke(changes: &[Change], others: &[String]) -> Result<()> {
    let device = |c: &Change| match c {
        Change::Gone { device, .. } => Some(device.clone()),
        Change::New { .. } => None,
    };
    let mut devices: Vec<_> = changes.iter().filter_map(device).collect();
    devices.extend_from_slice(others);
    config::revoke_devices(&devices)
}

/// Takes in news from another computer. Returns what changed.
pub fn learn(me: &str, from: &str, news: News) -> Result<Vec<Change>> {
    // Most news is old news. Do not write files for it.
    let before = load()?;
    let mut after = before.clone();
    let now = config::now();
    let expected = after.merge(now, me, from, news.clone());
    // Also one that was let in without us knowing that it is in the group, and
    // one that we have no room left to write down.
    let heeded = from == me || !before.was_removed(me);
    let others = if heeded { &news.removed[..] } else { &[] };
    revoke(&[], others)?;
    if after == before {
        catch_up(me, &before)?;
        return Ok(vec![]);
    }
    // Access goes first. Once the group has forgotten a computer, nobody knows
    // any more which key it had, so if we are cut off this must be done.
    revoke(&expected, &[])?;
    // By the names the owner knows, not those they gave themselves.
    let hosts = config::hosts().unwrap_or_default();
    let changes = config::update("group.json", |g: &mut Group| {
        let changes = g.merge(now, me, from, news);
        for (name, h) in &hosts {
            if let Some(gone) = g.gone.get_mut(&h.id) {
                gone.clone_from(name);
            }
        }
        Ok(changes)
    })?;
    // Others may have changed the group since we looked.
    revoke(&changes, &[])?;
    settle(me)?;
    Ok(changes)
}

/// Brings this computer's own note up to date. Returns whether it changed.
pub fn introduce(addrs: Vec<SocketAddr>) -> Result<bool> {
    let (host, device) = (config::key("host")?, config::key("device")?);
    let addrs = useful(addrs, net::own_ip(), &net::inner_addresses());
    let id = host.public().to_string();
    let is_new = |g: &Group| {
        let old = g.notes.get(&id)?;
        let same =
            old.name == config::computer_name() && old.addrs == addrs && old.ip == g.own_ip(old);
        let same = same && old.n <= config::now() + MAX_AHEAD;
        same.then_some(())
    };
    if is_new(&load()?).is_some() {
        return Ok(false);
    }
    config::update("group.json", |g: &mut Group| {
        if g.removed.contains(&id) {
            return Ok(false);
        }
        let old = g.notes.get(&id);
        let mut note = Note {
            id: id.clone(),
            device: device.public().to_string(),
            name: config::computer_name(),
            os: std::env::consts::OS.into(),
            addrs,
            ip: old.map_or_else(|| g.free_ip(&id), |o| g.own_ip(o)),
            n: next(old.map_or(0, |o| o.n), config::now()),
            sigs: Default::default(),
        };
        note.sign(&host, &device)?;
        g.notes.insert(id.clone(), note);
        g.share_out();
        Ok(true)
    })
}

/// The number after `old`. Starts again from the time if the clock was once far
/// ahead, as nobody accepts such a note.
fn next(old: u64, now: u64) -> u64 {
    if old > now + MAX_AHEAD {
        return now;
    }
    now.max(old + 1)
}

/// This computer's own note, written if there is none yet.
pub fn own() -> Result<Note> {
    let id = config::key("host")?.public().to_string();
    if load()?.note(&id).is_none() {
        introduce(vec![])?;
    }
    load()?
        .note(&id)
        .cloned()
        .context("no note about this computer")
}

/// The addresses worth telling others, the likeliest first: only the first few
/// go into a code. `main` is the one on the network this computer uses, and
/// `inner` are those of networks that exist only inside it.
fn useful(mut addrs: Vec<SocketAddr>, main: Option<IpAddr>, inner: &[IpAddr]) -> Vec<SocketAddr> {
    const ONLY_HERE: u8 = 5;
    let rank = |a: &SocketAddr| match a.ip() {
        ip if ip.is_loopback() => ONLY_HERE,
        ip if main == Some(ip) => 0,
        ip if inner.contains(&ip) => 4,
        IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() => 2,
        IpAddr::V4(_) => 1,
        IpAddr::V6(_) => 3,
    };
    // Never the private network card: that would send the link through itself.
    addrs.retain(|a| !matches!(a.ip(), IpAddr::V4(ip) if vnet::valid(ip)));
    addrs.sort_by_key(|a| (rank(a), *a));
    addrs.dedup();
    let own_only = addrs.iter().all(|a| rank(a) == ONLY_HERE);
    addrs.retain(|a| own_only || rank(a) < ONLY_HERE);
    addrs.truncate(MAX_ADDRS);
    addrs
}

/// Take a computer out of the group, for good.
pub fn remove(id: &str) -> Result<()> {
    let me = config::key("host")?.public().to_string();
    let news = News {
        removed: vec![id.into()],
        ..News::default()
    };
    learn(&me, &me, news).map(drop)
}

/// A computer that used a code from this one, or gave us one.
pub fn admit(from: &str, note: Note) -> Result<()> {
    let me = config::key("host")?.public().to_string();
    load()?.may_admit(&me, &note)?;
    let news = News {
        notes: vec![note],
        ..News::default()
    };
    let id = news.notes[0].id.clone();
    learn(&me, from, news)?;
    load()?.note(&id).map(drop).context("the group changed")
}

/// Forget the group and become a new computer to everyone.
pub fn forget() -> Result<()> {
    let (me, group) = (config::key("host")?.public().to_string(), load()?);
    for n in group.others(&me) {
        config::revoke_device(&n.device)?;
    }
    // Kept as removed, so that a host still running with the old key does not
    // write itself back in.
    config::update("group.json", |g: &mut Group| {
        *g = Group::default();
        g.removed.insert(me);
        Ok(())
    })?;
    // After that, or `settle` could put them back. All go: even those outside
    // the group know this computer by the key that goes too.
    config::update_hosts(|h| {
        h.clear();
        Ok(())
    })?;
    config::delete(&["pairing.json", "device.key", "host.key"])
}

pub fn removed_before() -> anyhow::Error {
    fail(
        "REMOVED",
        "this computer was removed from its group. Run `llmrc leave` on it to start afresh, then add it again",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    struct Pc(SecretKey, SecretKey);

    impl Pc {
        fn new() -> Self {
            Pc(SecretKey::generate(), SecretKey::generate())
        }
        fn id(&self) -> String {
            self.0.public().to_string()
        }
        fn note(&self, name: &str, n: u64) -> Note {
            let mut note = Note {
                id: self.id(),
                device: self.1.public().to_string(),
                name: name.into(),
                os: "linux".into(),
                addrs: vec!["192.0.2.7:47850".parse().unwrap()],
                ip: Group::default().free_ip(&self.id()),
                n,
                sigs: Default::default(),
            };
            note.sign(&self.0, &self.1).unwrap();
            note
        }
    }

    fn news(notes: &[Note], removed: &[&Pc]) -> News {
        News {
            notes: notes.to_vec(),
            removed: removed.iter().map(|p| p.id()).collect(),
            ..News::default()
        }
    }

    #[test]
    fn everyone_agrees_whatever_the_order() {
        let (a, b, c) = (Pc::new(), Pc::new(), Pc::new());
        let all = [
            news(&[a.note("a", 1)], &[]),
            news(&[b.note("b", 5)], &[]),
            news(&[b.note("b2", 6)], &[]),
            news(&[c.note("c", 1)], &[]),
            news(&[], &[&c]),
        ];
        let read = |order: &[usize]| {
            let mut g = Group::default();
            for i in order {
                g.merge(NOW, "me", "x", all[*i].clone());
            }
            g
        };
        let first = read(&[0, 1, 2, 3, 4]);
        assert_eq!(first.note(&b.id()).unwrap().name, "b2");
        assert!(first.note(&c.id()).is_none());
        for order in [[4, 3, 2, 1, 0], [2, 4, 0, 3, 1], [3, 2, 1, 4, 0]] {
            assert_eq!(read(&order).digest(), first.digest());
        }
    }

    #[test]
    fn nobody_can_write_a_note_about_another() {
        let (a, bad) = (Pc::new(), Pc::new());
        let mut g = Group::default();
        g.merge(NOW, "me", "x", news(&[a.note("a", 1)], &[]));
        let kept = g.clone();
        // Changed after signing, signed by someone else, someone else's key.
        let mut changed = a.note("a", 2);
        changed.addrs.clear();
        let mut forged = a.note("a", 2);
        forged.sign(&bad.0, &bad.1).unwrap();
        let mut stolen = bad.note("bad", 2);
        stolen.device = a.1.public().to_string();
        stolen.sign(&bad.0, &bad.1).unwrap();
        // The same computer may not swap the key it signs in with.
        let mut swapped = a.note("a", 2);
        swapped.device = bad.1.public().to_string();
        swapped.sign(&a.0, &bad.1).unwrap();
        for n in [changed, forged, stolen, swapped] {
            assert!(g.merge(NOW, "me", "x", news(&[n], &[])).is_empty());
            assert!(g == kept);
        }
    }

    #[test]
    fn notes_that_could_do_harm_are_ignored() {
        let a = Pc::new();
        let try_it = |f: &dyn Fn(&mut Note)| {
            let mut n = a.note("a", 1);
            f(&mut n);
            n.sign(&a.0, &a.1).unwrap();
            Group::default()
                .merge(NOW, "me", "x", news(&[n], &[]))
                .len()
        };
        assert_eq!(try_it(&|_| {}), 1);
        assert_eq!(try_it(&|n| n.name = "\x1b[2J".into()), 0);
        assert_eq!(try_it(&|n| n.os = "linux\n".into()), 0);
        assert_eq!(try_it(&|n| n.ip = "192.168.1.1".parse().unwrap()), 0);
        assert_eq!(try_it(&|n| n.n = u64::MAX), 0);
        assert_eq!(try_it(&|n| n.addrs = vec![n.addrs[0]; MAX_ADDRS + 1]), 0);
    }

    #[test]
    fn removed_means_removed() {
        let (a, me) = (Pc::new(), Pc::new());
        let mut g = Group::default();
        g.merge(NOW, &me.id(), "x", news(&[a.note("a", 1)], &[]));
        let out = g.merge(NOW, &me.id(), "x", news(&[], &[&a]));
        assert!(matches!(&out[..], [Change::Gone { name, .. }] if name == "a"));
        assert!(
            g.merge(NOW, &me.id(), "x", news(&[a.note("a", 9)], &[]))
                .is_empty()
        );
        assert!(g.note(&a.id()).is_none());
        // Others can tell this computer that it was removed.
        g.merge(NOW, &me.id(), "x", news(&[], &[&me]));
        assert!(g.was_removed(&me.id()));
    }

    #[test]
    fn who_has_left_learns_nothing_more() {
        let (a, me) = (Pc::new(), Pc::new());
        let mut g = Group::default();
        g.removed.insert(me.id());
        assert!(
            g.merge(NOW, &me.id(), "x", news(&[a.note("a", 1)], &[]))
                .is_empty()
        );
        assert_eq!(g.notes.len(), 0);
        assert_eq!(g.removed.len(), 1);
    }

    #[test]
    fn a_flood_of_computers_stops_somewhere() {
        let mut g = Group::default();
        let many: Vec<Note> = (0..MAX_COMPUTERS + 5)
            .map(|_| Pc::new().note("x", 1))
            .collect();
        g.merge(NOW, "me", "x", news(&many, &[]));
        assert_eq!(g.notes.len(), MAX_COMPUTERS);
        // Those nobody here knew come in slowly, and only as far as they fit.
        let junk = |n: usize| (0..n).map(|_| Pc::new().id()).collect::<Vec<_>>();
        let gone = |removed| News {
            removed,
            ..News::default()
        };
        g.merge(NOW, "me", "x", gone(junk(KEYS_FROM_ONE + 5)));
        assert_eq!(g.removed.len(), KEYS_FROM_ONE);
        let room = MAX_KEYS - 2 * MAX_COMPUTERS;
        g.removed
            .extend((g.removed.len()..room - 3).map(|n| format!("{n:064x}")));
        g.merge(NOW + HOUR, "me", "x", gone(junk(5)));
        assert_eq!(g.removed.len(), room);
        // One we know can still be removed.
        let known = many[0].id.clone();
        g.merge(NOW, "me", "x", gone(vec![known.clone()]));
        assert!(g.note(&known).is_none());
        // But nobody new comes in. It could be one that did not fit in the list.
        let new = Pc::new().note("new", 1);
        g.merge(
            NOW + 9 * HOUR,
            "me",
            "x",
            news(std::slice::from_ref(&new), &[]),
        );
        assert!(g.note(&new.id).is_none());
        let no = g.may_admit("me", &new).unwrap_err();
        assert!(no.to_string().contains("llmrc leave"), "{no}");
    }

    #[test]
    fn news_always_fits() {
        // The largest notes there can be.
        let note = |pc: &Pc| {
            let mut n = pc.note(&"n".repeat(32), config::now());
            n.os = "o".repeat(16);
            let far = "[2001:1111:2222:3333:4444:5555:6666:7777]:65535";
            n.addrs = vec![far.parse().unwrap(); MAX_ADDRS];
            n.sign(&pc.0, &pc.1).unwrap();
            n
        };
        let mut g = Group::default();
        let old = MAX_KEYS - 5 * KEYS_FROM_ONE;
        g.removed = (0..old).map(|n| format!("{n:064x}")).collect();
        g.merge(NOW, "me", "x", news(&[note(&Pc::new())], &[]));
        // Made-up computers, added and removed again without end.
        for hour in 1..10 {
            let pcs: Vec<_> = (1..MAX_COMPUTERS).map(|_| Pc::new()).collect();
            let notes: Vec<_> = pcs.iter().map(note).collect();
            g.merge(NOW + hour * HOUR, "me", "x", news(&notes, &[]));
            let size = serde_json::to_vec(&g.news()).unwrap().len();
            assert!(size < crate::proto::MAX_NEWS, "{size}");
            let all: Vec<_> = pcs.iter().collect();
            g.merge(NOW + hour * HOUR, "me", "x", news(&[], &all));
            assert_eq!(g.notes.len(), 1);
        }
        assert!(g.removed.len() > MAX_KEYS - KEYS_FROM_ONE && g.removed.len() <= MAX_KEYS);
    }

    #[test]
    fn one_computer_brings_only_so_much_in_an_hour() {
        let mut g = Group::default();
        let friend = Pc::new();
        g.merge(NOW, "me", "x", news(&[friend.note("friend", 1)], &[]));
        let bring = |g: &mut Group, now, from: &str| {
            let pcs: Vec<_> = (0..40).map(|_| Pc::new()).collect();
            let notes: Vec<_> = pcs.iter().map(|p| p.note("x", 1)).collect();
            let before = g.notes.len();
            g.merge(now, "me", from, news(&notes, &[]));
            let came = g.notes.len() - before;
            g.merge(now, "me", from, news(&[], &pcs.iter().collect::<Vec<_>>()));
            came
        };
        assert_eq!(bring(&mut g, NOW, "bad"), 40);
        // The rest of them counts as removed without us having known them, so
        // that is all for now.
        assert_eq!(bring(&mut g, NOW + 1, "bad"), 24);
        assert_eq!(bring(&mut g, NOW + 2, "bad"), 0);
        // Others are not held up, up to a point, and what the owner does never is.
        assert_eq!(bring(&mut g, NOW + 3, "x"), 40);
        assert_eq!(bring(&mut g, NOW + 4, "y"), 24);
        assert_eq!(bring(&mut g, NOW + 5, "z"), 0);
        assert_eq!(bring(&mut g, NOW + 6, "me"), 40);
        // And one that is known can always be removed.
        g.merge(NOW + 7, "me", "bad", news(&[], &[&friend]));
        assert!(g.notes.is_empty());
        assert_eq!(bring(&mut g, NOW + 7 + HOUR, "me"), 40);
        g.merge(NOW, "me", "me", news(&[Pc::new().note("new", 1)], &[]));
        assert_eq!(bring(&mut g, NOW + 7 + HOUR, "bad"), 40);
    }

    #[test]
    fn all_under_one_login_key_go_at_once() {
        let (bad, mut twin, later) = (Pc::new(), Pc::new(), Pc::new());
        twin.1 = bad.1.clone();
        let back = Pc(later.0.clone(), bad.1.clone());
        let notes = [bad.note("bad", 1), twin.note("printer", 1)];
        let mut g = Group::default();
        g.merge(NOW, "me", "x", news(&notes, &[]));
        let mut told = g.clone();
        assert_eq!(g.merge(NOW, "me", "me", news(&[], &[&twin])).len(), 2);
        g.merge(NOW, "me", "x", news(&[back.note("back", 1)], &[]));
        assert!(g.notes.is_empty());
        assert!(g.may_admit("me", &back.note("back", 1)).is_err());
        // Or if it was removed by one that did not know its login key.
        let mut old = Group::default();
        old.merge(NOW, "me", "x", news(&[], &[&bad]));
        let mut late = old.clone();
        assert_eq!(old.merge(NOW, "me", "x", news(&notes, &[])).len(), 2);
        late.merge(NOW, "me", "x", news(&notes[1..], &[]));
        assert_eq!(late.notes.len(), 1);
        late.merge(NOW, "me", "x", news(&notes[..1], &[]));
        assert!(old.notes.is_empty() && late.notes.is_empty());
        // The others hear the same, and llmrc 0.3.0 passes it on.
        told.merge(NOW, "me", "x", g.news());
        assert_eq!(told.digest(), g.digest());
        // Also if only the login key gets through.
        let mut g = Group::default();
        g.merge(NOW, "me", "x", news(&notes, &[]));
        let key = News {
            removed: vec![notes[0].device.clone()],
            ..News::default()
        };
        assert_eq!(g.merge(NOW, "me", "x", key).len(), 2);
        assert!(g.was_removed(&bad.id()) && g.was_removed(&twin.id()));
    }

    #[test]
    fn who_introduced_whom_is_remembered() {
        let [x, bad, one, two, good] = [(); 5].map(|()| Pc::new());
        let n = |pc: &Pc, name: &str| pc.note(name, 1);
        // x knows that `one` came from `bad`, and says so.
        let mut at_x = Group::default();
        let all = [n(&x, "x"), n(&bad, "bad"), n(&good, "good")];
        at_x.merge(NOW, &x.id(), &x.id(), news(&all[1..], &[]));
        at_x.notes.insert(x.id(), all[0].clone());
        at_x.merge(NOW, &x.id(), &bad.id(), news(&[n(&one, "one")], &[]));

        let hosts = config::Hosts::default();
        let mut g = Group::default();
        g.merge(NOW, "me", &x.id(), at_x.news());
        g.merge(NOW, "me", &one.id(), news(&[n(&two, "two")], &[]));
        let by = |g: &Group, pc: &Pc| g.introducer("me", &pc.id(), &hosts);
        assert_eq!(by(&g, &x), None);
        assert_eq!(by(&g, &good).unwrap(), "x");
        assert_eq!(by(&g, &one).unwrap(), "bad through x");
        assert_eq!(by(&g, &two).unwrap(), "one");
        let id = bad.id();
        let names: Vec<_> = g.brought_by("me", &id).iter().map(|n| &n.name).collect();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|n| ["one", "two"].contains(&n.as_str())));

        g.merge(NOW, "me", "me", news(&[], &[&bad]));
        assert_eq!(by(&g, &one).unwrap(), "bad (since removed) through x");
        g.merge(NOW, "me", "me", news(&[], &[&one]));
        assert_eq!(by(&g, &two).unwrap(), "one (since removed)");
        assert_eq!(g.gone.len(), 1);
    }

    #[test]
    fn the_first_to_use_an_address_keeps_it() {
        let (a, b) = (Pc::new(), Pc::new());
        let mut g = Group::default();
        let first = a.note("a", 1);
        g.merge(NOW, "me", "x", news(std::slice::from_ref(&first), &[]));
        let mut copy = b.note("b", 1);
        copy.ip = first.ip;
        copy.sign(&b.0, &b.1).unwrap();
        g.merge(NOW, "me", "x", news(&[copy], &[]));
        assert_eq!(g.by_ip(first.ip).unwrap().id, a.id());
        assert_ne!(g.free_ip(&Pc::new().id()), first.ip);
    }

    #[test]
    fn nobody_can_take_an_address_in_use() {
        // Somebody we knew first writes another's address in its note.
        let (bad, b, c) = (Pc::new(), Pc::new(), Pc::new());
        let mut g = Group::default();
        let mut own = b.note("b", 1);
        g.merge(
            NOW,
            "me",
            "x",
            news(&[bad.note("bad", 1), own.clone()], &[]),
        );
        let claim = |ip, n| {
            let mut note = bad.note("bad", n);
            note.ip = ip;
            note.sign(&bad.0, &bad.1).unwrap();
            news(&[note], &[])
        };
        g.merge(NOW, "me", "x", claim(own.ip, 2));
        assert_eq!(g.by_ip(own.ip).unwrap().id, b.id());

        // Even if b had to take another address than its usual one.
        own = b.note("b", 3);
        own.ip = c.note("c", 1).ip;
        own.sign(&b.0, &b.1).unwrap();
        g.merge(NOW, "me", "x", news(std::slice::from_ref(&own), &[]));
        g.merge(NOW, "me", "x", claim(own.ip, 3));
        assert_eq!(g.by_ip(own.ip).unwrap().id, b.id());

        // The first we hear of keeps it, whatever keys they have: a key can be
        // made to fit. That there are two does not stay hidden.
        let mut g = Group::default();
        g.merge(NOW, "me", "x", claim(b.note("b", 1).ip, 4));
        g.merge(NOW, "me", "x", news(&[b.note("b", 1)], &[]));
        assert_eq!(g.by_ip(b.note("b", 1).ip).unwrap().id, bad.id());
        assert_eq!(g.clash(&b.note("b", 1)).unwrap().id, bad.id());
    }

    /// Two keys with the same first pick. The second was ground out to get it.
    fn same_address() -> (Pc, Pc) {
        let mut ground = [0; 32];
        ground[..2].copy_from_slice(&47473u16.to_le_bytes());
        let pc = |key: [u8; 32]| Pc(SecretKey::from_bytes(&key), SecretKey::generate());
        let (first, bad) = (pc([200; 32]), pc(ground));
        assert_eq!(first_pick(&first.id()), first_pick(&bad.id()));
        assert!(bad.id() < first.id());
        (first, bad)
    }

    #[test]
    fn a_ground_key_takes_nobodys_address() {
        let (victim, bad) = same_address();
        let (me, x, v) = (victim.id(), Pc::new(), victim.note("victim", 9));
        // It says it was there long before.
        let b = bad.note("bad", 1);
        let mut g = Group::default();
        g.notes.insert(me.clone(), v.clone());
        g.share_out();
        g.merge(NOW, &me, &me, news(&[x.note("x", 1)], &[]));
        g.merge(NOW, &me, &bad.id(), news(std::slice::from_ref(&b), &[]));
        assert_eq!(g.own_ip(&v), v.ip);
        assert_eq!(g.by_ip(v.ip).unwrap().id, me);

        // Nor from one that had to take another address than its usual one.
        let odd = Pc::new();
        let mut o = odd.note("odd", 1);
        o.ip = b.ip;
        o.sign(&odd.0, &odd.1).unwrap();
        let mut g = Group::default();
        g.merge(NOW, "me", "x", news(std::slice::from_ref(&o), &[]));
        g.merge(NOW, "me", "x", news(std::slice::from_ref(&b), &[]));
        assert_eq!(g.by_ip(b.ip).unwrap().id, o.id);

        // One that joins later hears who had it first, also through others.
        for _ in 0..2 {
            let mut new = Group::default();
            new.merge(NOW, "new", "x", g.news());
            assert_eq!(new.by_ip(b.ip).unwrap().id, o.id);
            g = new;
        }
    }

    /// The new computer made the code, and one of the group used it.
    #[test]
    fn one_that_joins_by_its_own_code_makes_room_too() {
        let (new, has) = same_address();
        let (note, other) = (new.note("new", 1), has.note("has", 1));
        let by = Pc::new();
        let fresh = || {
            let mut g = Group::default();
            g.notes.insert(new.id(), note.clone());
            g.share_out();
            g.merge(NOW, &new.id(), &new.id(), news(&[by.note("by", 1)], &[]));
            g
        };
        // Also if the group has a long past.
        let gone: Vec<_> = (0..300).map(|_| Pc::new()).collect();
        let gone: Vec<_> = gone.iter().collect();
        let all = news(&[by.note("by", 1), other.clone()], &gone);
        let mut g = fresh();
        g.merge(NOW, &new.id(), &by.id(), all.clone());
        assert!(g.note(&has.id()).is_some());
        assert_eq!(g.by_ip(note.ip).unwrap().id, has.id());
        assert_ne!(g.own_ip(&note), note.ip);

        // That holds for the first news only, and only from the one let in.
        let mut g = fresh();
        g.merge(NOW, &new.id(), &by.id(), news(&[by.note("by", 1)], &[]));
        g.merge(NOW, &new.id(), &by.id(), all.clone());
        assert_eq!(g.own_ip(&note), note.ip);
        let mut g = fresh();
        g.merge(NOW, &new.id(), &Pc::new().id(), all);
        assert_eq!(g.own_ip(&note), note.ip);

        // If neither was in a group, the one that used the code makes room.
        let mut g = Group::default();
        g.notes.insert(new.id(), note.clone());
        g.share_out();
        g.merge(
            NOW,
            &new.id(),
            &new.id(),
            news(std::slice::from_ref(&other), &[]),
        );
        g.merge(NOW, &new.id(), &has.id(), news(&[other, note.clone()], &[]));
        assert_eq!(g.own_ip(&note), note.ip);
    }

    #[test]
    fn only_one_that_joins_makes_room() {
        let (a, b) = same_address();
        let (one, two) = (a.note("a", 1), b.note("b", 1));
        let own = |pc: &Pc, note: &Note| {
            let mut g = Group::default();
            g.notes.insert(pc.id(), note.clone());
            g.share_out();
            g
        };
        // b uses a code of a, and the other way round.
        for (host, h, guest, n) in [(&a, &one, &b, &two), (&b, &two, &a, &one)] {
            let (mut at_host, mut at_guest) = (own(host, h), own(guest, n));
            at_host.merge(
                NOW,
                &host.id(),
                &host.id(),
                news(std::slice::from_ref(n), &[]),
            );
            at_guest.merge(NOW, &guest.id(), &host.id(), at_host.news());
            assert_eq!(at_host.own_ip(h), h.ip);
            assert_ne!(at_guest.own_ip(n), h.ip);
            assert_eq!(at_guest.by_ip(h.ip).unwrap().id, host.id());
            // Once it has done so, it stays there.
            let mut moved = n.clone();
            (moved.ip, moved.n) = (at_guest.own_ip(n), 2);
            moved.sign(&guest.0, &guest.1).unwrap();
            at_guest.notes.insert(guest.id(), moved.clone());
            at_guest.share_out();
            assert_eq!(at_guest.own_ip(&moved), moved.ip);
        }

        // One that comes between the code and the first news gets nothing.
        let (mut at_host, mut at_guest) = (own(&Pc::new(), &Pc::new().note("x", 1)), own(&a, &one));
        at_host.merge(NOW, "me", "me", news(std::slice::from_ref(&one), &[]));
        at_host.merge(NOW, "me", "bad", news(std::slice::from_ref(&two), &[]));
        at_guest.merge(NOW, &a.id(), "x", at_host.news());
        assert_eq!(at_guest.own_ip(&one), one.ip);

        // Two groups become one: both keep what they told others.
        for (pc, n, other) in [(&a, &one, &two), (&b, &two, &one)] {
            let mut g = own(pc, n);
            g.merge(
                NOW,
                &pc.id(),
                &pc.id(),
                news(&[Pc::new().note("x", 1)], &[]),
            );
            g.merge(NOW, &pc.id(), "x", news(std::slice::from_ref(other), &[]));
            assert_eq!(g.own_ip(n), n.ip);
            assert_eq!(g.clash(other).unwrap().id, pc.id());
        }
    }

    #[test]
    fn a_clock_that_was_wrong_can_be_put_right() {
        assert_eq!(next(0, 1000), 1000);
        assert_eq!(next(1000, 1000), 1001);
        assert_eq!(next(2000, 1000), 2001);
        assert_eq!(next(1_000_000_000, 1000), 1000);
    }

    #[test]
    fn the_digest_is_the_same_in_every_version() {
        let mut g = Group::default();
        g.removed.insert("a".into());
        assert_eq!(g.digest(), 0x089b_dc07_b544_e7b2);
    }

    #[test]
    fn two_with_one_address_sort_it_out() {
        let (a, b) = (Pc::new(), Pc::new());
        let (one, mut two) = (a.note("a", 1), b.note("b", 1));
        two.ip = one.ip; // which is what a's key leads to, and b's does not
        let mut g = Group::default();
        for n in [&one, &two] {
            g.notes.insert(n.id.clone(), n.clone());
        }
        assert_eq!(g.own_ip(&one), one.ip);
        assert_ne!(g.own_ip(&two), one.ip);
    }

    #[test]
    fn addresses_worth_sharing() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let got = useful(
            vec![
                a("127.0.0.1:1"),
                a("[2001:db8::1]:1"),
                a("192.168.1.2:1"),
                a("198.18.3.4:1"),
                a("203.0.113.9:1"),
                a("203.0.113.9:1"),
            ],
            None,
            &[],
        );
        let want = ["203.0.113.9:1", "192.168.1.2:1", "[2001:db8::1]:1"].map(a);
        assert_eq!(got, want);
        assert_eq!(
            useful(vec![a("127.0.0.1:1")], None, &[]),
            [a("127.0.0.1:1")]
        );
    }

    #[test]
    fn the_real_network_goes_before_those_inside() {
        let at = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 47850);
        let bridges: Vec<_> = (17..30).map(|n| at(&format!("172.{n}.0.1"))).collect();
        let inner: Vec<_> = bridges.iter().map(SocketAddr::ip).collect();
        let real = ["192.168.1.20", "203.0.113.9", "192.168.7.1", "2001:db8::1"].map(at);
        let all = [&bridges[..], &real, &[at("127.0.0.1")]].concat();
        let got = useful(all.clone(), Some(real[0].ip()), &inner);
        assert_eq!(got[..4], real);
        assert_eq!(got.len(), MAX_ADDRS);
        // Also where nothing says which ones are inside.
        assert_eq!(useful(all, Some(real[0].ip()), &[])[0], real[0]);
    }
}
