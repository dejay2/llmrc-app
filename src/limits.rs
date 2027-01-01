//! What callers may take up, so that nobody can keep the others out or fill
//! this computer's memory and logs.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use iroh::{EndpointId, endpoint::IncomingAddr};
use tokio::sync::Notify;

use crate::{pass, proto::fail};

// ---- callers who have not logged in yet ----

/// Where a caller comes from.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Source {
    /// For IPv6 only the first half, as one home has all of the second.
    Ip(IpAddr),
    /// Another computer of the group passes the packets on.
    Through(EndpointId),
    /// The key of one that comes by way of a relay.
    Key(EndpointId),
    /// All of those with a key we do not know, as new keys cost them nothing.
    Relay,
}

impl Source {
    pub fn of(a: &IncomingAddr) -> Source {
        match a {
            IncomingAddr::Ip(a) => Source::ip(a.ip()),
            IncomingAddr::Relay { endpoint_id, .. } => Source::Key(*endpoint_id),
            a => match pass::by(&a.clone().into()) {
                Some(by) => Source::Through(by),
                None => Source::Relay,
            },
        }
    }

    pub fn ip(ip: IpAddr) -> Source {
        Source::Ip(match ip.to_canonical() {
            IpAddr::V6(ip) => first_bits(ip, 64).into(),
            ip => ip,
        })
    }

    /// Whoever is handed a whole /48 can use 65536 halves of addresses.
    fn near(&self, other: &Source) -> bool {
        match (self, other) {
            (Source::Ip(IpAddr::V6(a)), Source::Ip(IpAddr::V6(b))) => {
                first_bits(*a, 48) == first_bits(*b, 48)
            }
            _ => self == other,
        }
    }
}

fn first_bits(ip: Ipv6Addr, n: u32) -> Ipv6Addr {
    Ipv6Addr::from_bits(ip.to_bits() >> (128 - n) << (128 - n))
}

/// When no place is free, one taken for longer than this is given to the next
/// caller. Logging in normally takes far less.
const CROWDED: Duration = Duration::from_secs(2);
/// Places for addresses that we know computers of ours or guests by, and for
/// all others. So strangers cannot take the places of those we know.
const KNOWN: (usize, usize) = (64, 16);
const UNKNOWN: (usize, usize) = (256, 8);
/// For a neighbourhood of IPv6 addresses, and for all who come by way of a relay.
const MANY: usize = 64;

struct Waiting {
    from: Source,
    known: bool,
    since: Instant,
    out: Arc<Notify>,
}

/// Which of those waiting count towards a limit.
type Rule<'a> = &'a dyn Fn(&Waiting) -> bool;

/// The places where callers wait until they have logged in.
#[derive(Default)]
pub struct Porch {
    all: Mutex<Vec<Waiting>>,
    /// Addresses and keys of the computers in the group.
    group: Mutex<HashSet<Source>>,
    /// Where each device logged in from last.
    seen: Mutex<HashMap<String, VecDeque<Source>>>,
}

pub enum Place {
    Free(Slot),
    /// Ask for proof first that the address is really the caller's: packets
    /// can carry a false one.
    Prove,
    Full,
}

pub struct Slot {
    porch: Arc<Porch>,
    out: Arc<Notify>,
}

impl Slot {
    /// Returns when somebody else needs the place.
    pub async fn lost(&self) {
        self.out.notified().await;
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut all = self.porch.all.lock().unwrap();
        all.retain(|w| !Arc::ptr_eq(&w.out, &self.out));
    }
}

impl Porch {
    /// Who is known may have changed. `group` has the addresses of our own.
    pub fn refresh(&self, group: HashSet<Source>, known: impl Fn(&str) -> bool) {
        *self.group.lock().unwrap() = group;
        self.seen.lock().unwrap().retain(|device, _| known(device));
    }

    pub fn logged_in(&self, device: &str, from: Source) {
        // Commands use a new key each time.
        if !matches!(from, Source::Ip(_)) {
            return;
        }
        let mut seen = self.seen.lock().unwrap();
        let of = seen.entry(device.into()).or_default();
        of.retain(|s| *s != from);
        of.push_back(from);
        // At home and away, with both kinds of address.
        if of.len() > 4 {
            of.pop_front();
        }
    }

    fn is_known(&self, from: &Source) -> bool {
        match from {
            // Only computers we have a link with can do that.
            Source::Through(_) => true,
            Source::Relay => false,
            Source::Key(_) => self.group.lock().unwrap().contains(from),
            Source::Ip(ip) => {
                // What runs on this computer. All of 127.x.x.x would be too much.
                *ip == IpAddr::from(Ipv4Addr::LOCALHOST)
                    || self.group.lock().unwrap().contains(from)
                    || self.seen.lock().unwrap().values().any(|s| s.contains(from))
            }
        }
    }

    /// `proven`: the caller was shown to receive what is sent to its address.
    pub fn enter(self: &Arc<Self>, from: Source, proven: bool, now: Instant) -> Place {
        let known = self.is_known(&from);
        let from = match from {
            Source::Key(_) if !known => Source::Relay,
            from => from,
        };
        let (places, each) = if known { KNOWN } else { UNKNOWN };
        let each = if from == Source::Relay { MANY } else { each };
        let mut all = self.all.lock().unwrap();
        let same = all.iter().filter(|w| w.from == from).count();
        let kind = all.iter().filter(|w| w.known == known).count();
        if !proven && matches!(from, Source::Ip(_)) && (same >= 2 || kind >= places / 4) {
            return Place::Prove;
        }
        let rules: [(Rule, usize); 3] = [
            (&|w| w.from == from, each),
            (&|w| w.from.near(&from), MANY),
            (&|w| w.known == known, places),
        ];
        for (counts, most) in rules {
            // In the order they came, so the first is the oldest.
            if all.iter().filter(|w| counts(w)).count() < most {
                continue;
            }
            match all.iter().position(counts) {
                Some(at) if now.saturating_duration_since(all[at].since) > CROWDED => {
                    all.remove(at).out.notify_one();
                }
                _ => return Place::Full,
            }
        }
        let out = Arc::new(Notify::new());
        all.push(Waiting {
            from,
            known,
            since: now,
            out: out.clone(),
        });
        drop(all);
        Place::Free(Slot {
            porch: self.clone(),
            out,
        })
    }
}

// ---- devices that have logged in ----

#[derive(Clone, Copy)]
pub enum Use {
    Link,
    Request,
    View,
    Act,
    /// A request too long to be an ordinary one.
    Long,
    /// An update on its way to it.
    Update,
}

/// How much each device has in use now.
#[derive(Default)]
pub struct Devices(Arc<Mutex<HashMap<String, [usize; 6]>>>);

/// In use until this is dropped.
pub struct Held {
    all: Arc<Mutex<HashMap<String, [usize; 6]>>>,
    device: String,
    what: Use,
}

impl Devices {
    /// `strong`: it may do more here than look, so it could do worse anyway.
    pub fn take(&self, device: &str, what: Use, strong: bool) -> Result<Held> {
        let (most, name) = match what {
            Use::Link => (if strong { 256 } else { 32 }, "connections"),
            Use::Request => (if strong { 1024 } else { 64 }, "requests"),
            Use::View => (4, "live views"),
            Use::Act => (4, "pictures or actions"),
            Use::Long => (4, "long requests"),
            Use::Update => (2, "updates"),
        };
        let mut all = self.0.lock().unwrap();
        let now = all.entry(device.into()).or_default();
        if now[what as usize] >= most {
            return Err(fail(
                "TOO_MANY",
                format!(
                    "this device already has {most} {name} going there, which is the most. Wait for one to end, or end one"
                ),
            ));
        }
        now[what as usize] += 1;
        Ok(Held {
            all: self.0.clone(),
            device: device.into(),
            what,
        })
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut all = self.all.lock().unwrap();
        if let Some(now) = all.get_mut(&self.device) {
            now[self.what as usize] -= 1;
            if *now == [0; 6] {
                all.remove(&self.device);
            }
        }
    }
}

// ---- the activity log ----

/// The same line is written this often within `WINDOW`, and then counted.
const SAME: u32 = 5;
const WINDOW: Duration = Duration::from_secs(60);
/// What one device can have written in a day, in bytes. At that rate it takes
/// weeks to push anything out of the log.
const A_DAY: f64 = 1e6;
/// Different lines remembered for one device.
const MAX_SEEN: usize = 1000;

struct Noted {
    since: Instant,
    seen: HashMap<String, u32>,
    /// Requests that were only counted.
    more: u32,
    /// No limit for a day.
    free: bool,
    left: f64,
    filled: Instant,
}

impl Noted {
    fn fill(&mut self, now: Instant) {
        let passed = now.saturating_duration_since(self.filled).as_secs_f64();
        self.left = (self.left + passed * A_DAY / 86400.0).min(A_DAY);
        self.filled = now;
    }

    fn pay(&mut self, line: &str, now: Instant) -> bool {
        self.fill(now);
        // About what the time and the device add to it.
        let cost = line.len() as f64 + 80.0;
        if !self.free && self.left < cost {
            return false;
        }
        if !self.free {
            self.left -= cost;
        }
        true
    }
}

/// Keeps one device from pushing what it did earlier out of the log.
#[derive(Default)]
pub struct Notes(Mutex<HashMap<String, Noted>>);

impl Notes {
    /// Whether to write this line now. If not, `due` tells of it later. Those
    /// with `free` have no limit for a day.
    pub fn now(&self, device: &str, line: &str, free: bool, now: Instant) -> bool {
        let mut all = self.0.lock().unwrap();
        let d = all.entry(device.into()).or_insert_with(|| Noted {
            since: now,
            seen: HashMap::new(),
            more: 0,
            free,
            left: A_DAY,
            filled: now,
        });
        d.free = free;
        if let Some(n) = d.seen.get_mut(line)
            && *n >= SAME
        {
            *n += 1;
            return false;
        }
        if !d.pay(line, now) {
            d.more += 1;
            return false;
        }
        if d.seen.len() < MAX_SEEN || d.seen.contains_key(line) {
            *d.seen.entry(line.into()).or_default() += 1;
        }
        true
    }

    /// Lines about what was only counted, by device. `all` of them at the end,
    /// or else once a minute.
    pub fn due(&self, all: bool, now: Instant) -> Vec<(String, String)> {
        let mut out = vec![];
        let mut devices = self.0.lock().unwrap();
        for (device, d) in devices.iter_mut() {
            if !all && now.saturating_duration_since(d.since) < WINDOW {
                continue;
            }
            d.since = now;
            for (line, n) in std::mem::take(&mut d.seen) {
                let Some(n) = n.checked_sub(SAME).filter(|n| *n > 0) else {
                    continue;
                };
                let line = format!("{n} more like this: {line}");
                if d.pay(&line, now) {
                    out.push((device.clone(), line));
                } else {
                    d.more += n;
                }
            }
            if d.more > 0 {
                let n = std::mem::take(&mut d.more);
                out.push((
                    device.clone(),
                    format!("{n} more requests, too many to list"),
                ));
            }
        }
        // One with nothing counted and its whole day left is as good as new.
        devices.retain(|_, d| {
            d.fill(now);
            d.left < A_DAY || !d.seen.is_empty()
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Source {
        Source::ip(s.parse().unwrap())
    }

    fn free(p: Place) -> Option<Slot> {
        match p {
            Place::Free(s) => Some(s),
            _ => None,
        }
    }

    #[test]
    fn one_address_cannot_take_every_place() {
        let (p, now) = (Arc::new(Porch::default()), Instant::now());
        let (bad, good) = (ip("203.0.113.1"), ip("203.0.113.2"));
        let held: Vec<_> = (0..100)
            .filter_map(|_| free(p.enter(bad, true, now)))
            .collect();
        assert_eq!(held.len(), UNKNOWN.1);
        assert!(free(p.enter(good, true, now)).is_some());
        drop(held);
        assert!(free(p.enter(bad, true, now)).is_some());
        assert!(p.all.lock().unwrap().is_empty());
    }

    #[test]
    fn a_crowd_of_strangers_keeps_nobody_out() {
        let p = Arc::new(Porch::default());
        let now = Instant::now();
        let own = ip("192.0.2.9");
        p.logged_in("me", own);
        let other = |n: usize| ip(&format!("10.{}.{}.1", n / 256, n % 256));
        let held: Vec<_> = (0..1000)
            .filter_map(|n| free(p.enter(other(n), true, now)))
            .collect();
        assert_eq!(held.len(), UNKNOWN.0);
        // Those we know have places of their own.
        assert!(free(p.enter(own, true, now)).is_some());
        // A new one gets the place of whoever has waited longest.
        let new = ip("198.51.100.1");
        assert!(matches!(p.enter(new, true, now), Place::Full));
        let later = now + CROWDED * 2;
        let slot = free(p.enter(new, true, later));
        assert!(slot.is_some());
        let lost = |s: &Slot| {
            let mut c = std::task::Context::from_waker(std::task::Waker::noop());
            std::pin::pin!(s.lost()).poll(&mut c).is_ready()
        };
        assert!(lost(&held[0]) && !lost(&held[1]) && !lost(&slot.unwrap()));
        p.refresh(HashSet::new(), |_| false);
        assert!(!p.is_known(&own));
    }

    #[test]
    fn an_address_must_be_proven_before_it_counts() {
        let (p, now) = (Arc::new(Porch::default()), Instant::now());
        let own = ip("192.0.2.9");
        p.logged_in("me", own);
        let held: Vec<_> = (0..100)
            .filter_map(|_| free(p.enter(own, false, now)))
            .collect();
        assert_eq!(held.len(), 2);
        assert!(matches!(p.enter(own, false, now), Place::Prove));
        assert!(free(p.enter(own, true, now)).is_some());
        // False addresses, each used once.
        let other = |n: usize| ip(&format!("10.{}.{}.1", n / 256, n % 256));
        let more: Vec<_> = (0..1000)
            .filter_map(|n| free(p.enter(other(n), false, now)))
            .collect();
        assert_eq!(more.len(), UNKNOWN.0 / 4);
    }

    #[test]
    fn sources_are_told_apart() {
        assert_eq!(ip("2001:db8:1:2::1"), ip("2001:db8:1:2:ffff::9"));
        assert_ne!(ip("2001:db8:1:2::1"), ip("2001:db8:1:3::1"));
        assert!(ip("2001:db8:1:2::1").near(&ip("2001:db8:1:3::1")));
        assert!(!ip("2001:db8:1:2::1").near(&ip("2001:db8:2:2::1")));
        assert_eq!(ip("::ffff:192.0.2.1"), ip("192.0.2.1"));
        assert!(!ip("192.0.2.1").near(&ip("192.0.2.2")));
        // By way of another computer, whatever key the caller made up.
        let key = || iroh::SecretKey::generate().public();
        let (by, other) = (key(), key());
        let via = |by: &EndpointId, to: EndpointId| match pass::addr(by, &to) {
            iroh::TransportAddr::Custom(a) => Source::of(&IncomingAddr::Custom(a)),
            _ => unreachable!(),
        };
        assert_eq!(via(&by, key()), Source::Through(by));
        assert_ne!(via(&by, key()), via(&other, key()));
        let (p, now) = (Arc::new(Porch::default()), Instant::now());
        // With a new key each time, by way of a relay.
        let friend = Source::Key(key());
        p.refresh([friend].into(), |_| true);
        let keys: Vec<_> = (0..1000)
            .filter_map(|_| free(p.enter(Source::Key(key()), true, now)))
            .collect();
        assert_eq!(keys.len(), MANY);
        assert!(free(p.enter(friend, true, now)).is_some());
        let wide: Vec<_> = (0..1000)
            .filter_map(|n| free(p.enter(ip(&format!("2001:db8:1:{n:x}::1")), true, now)))
            .collect();
        assert_eq!(wide.len(), MANY);
    }

    #[test]
    fn a_device_has_its_own_share() {
        let all = Devices::default();
        let held: Vec<_> = (0..100)
            .filter_map(|_| all.take("guest", Use::Link, false).ok())
            .collect();
        assert_eq!(held.len(), 32);
        let why = all.take("guest", Use::Link, false).err().unwrap();
        assert!(why.to_string().starts_with("TOO_MANY"), "{why}");
        assert!(all.take("guest", Use::View, false).is_ok());
        assert!(all.take("me", Use::Link, false).is_ok());
        drop(held);
        assert!(all.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_device_cannot_flood_the_log() {
        let (notes, start) = (Notes::default(), Instant::now());
        let (mut bytes, mut asked, mut told) = (0, 0u32, 0u32);
        // For two days, much the same each time or always something else.
        for second in 0..2 * 86400u64 {
            let now = start + Duration::from_secs(second);
            for line in [
                "view".to_string(),
                format!("get {second} {}", "x".repeat(900)),
            ] {
                asked += 1;
                if notes.now("guest", &line, false, now) {
                    told += 1;
                    bytes += line.len();
                }
            }
            for (_, line) in notes.due(false, now) {
                told += line.split(' ').next().unwrap().parse::<u32>().unwrap();
                bytes += line.len();
            }
        }
        for (_, line) in notes.due(true, start + Duration::from_secs(3 * 86400)) {
            told += line.split(' ').next().unwrap().parse::<u32>().unwrap();
        }
        assert_eq!(told, asked, "every request is at least counted");
        assert!(bytes < 4_000_000, "{bytes}");
        // Another device is not affected, nor one that may do anything.
        assert!(notes.now("me", "view", false, start));
        for n in 0..100_000 {
            assert!(notes.now("me", &format!("exec {n}"), true, start));
        }
    }
}
