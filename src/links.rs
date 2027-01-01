//! Keeps a quiet link to every other computer in the group.
//!
//! The links carry news, pass sealed packets on for others and keep the way
//! through the router open. They never carry commands.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use iroh::{Endpoint, EndpointAddr, EndpointId, endpoint::Connection};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Notify, watch},
    task::JoinHandle,
};

use crate::{
    config,
    group::{self, Change, News},
    host::audit,
    net,
    pass::{self, Hub, Line},
    private::{Private, Who},
    proto::*,
    router,
};

/// Tells the other side it is no longer in the group.
const REMOVED: u32 = 3;

pub struct Links {
    ep: Endpoint,
    pub hub: Arc<Hub>,
    me: EndpointId,
    /// Changes when the group does.
    version: watch::Sender<u64>,
    /// Something happened that makes another try worthwhile.
    nudge: Notify,
    /// Our outside address according to each computer we are linked with.
    outside: Mutex<HashMap<EndpointId, SocketAddr>>,
    /// Where we last saw each computer.
    last: Mutex<HashMap<EndpointId, SocketAddr>>,
    private: Private,
    /// Our outside address may still turn up.
    looking: AtomicBool,
}

/// One computer, as `llmrc` shows it.
#[derive(Serialize, Deserialize)]
pub struct Online {
    pub id: String,
    /// "direct 12ms" or "through laptop 48ms"
    pub route: String,
}

/// What `llmrc` asks the llmrc that shares this computer.
#[derive(Serialize, Deserialize, Default)]
pub struct State {
    pub online: Vec<Online>,
    /// The private network: "" when off, "on", or what is wrong with it.
    pub network: String,
    /// It has only just started and may still find its outside address.
    #[serde(default)]
    pub looking: bool,
}

/// "direct 12ms", "through laptop 40ms" or "relay 48ms"
pub fn route(conn: &Connection) -> String {
    let Some((to, rtt)) = pass::in_use(conn) else {
        return "connecting".into();
    };
    let how = match pass::by(&to) {
        Some(by) => {
            let (by, hosts) = (by.to_string(), config::hosts().unwrap_or_default());
            let name = hosts.iter().find(|(_, h)| h.id == by);
            format!("through {}", name.map_or("another computer", |(n, _)| n))
        }
        None if to.is_relay() => "relay".into(),
        None => "direct".into(),
    };
    format!("{how} {}ms", rtt.as_millis())
}

impl Links {
    pub fn start(ep: Endpoint, hub: Arc<Hub>) -> Arc<Links> {
        let port = ep
            .bound_sockets()
            .iter()
            .find(|a| a.is_ipv4())
            .map(|a| a.port());
        let links = Arc::new(Links {
            private: Private::new(port.unwrap_or(0)),
            me: ep.id(),
            ep,
            hub,
            version: watch::Sender::new(0),
            nudge: Notify::new(),
            outside: Mutex::default(),
            last: Mutex::default(),
            looking: AtomicBool::new(true),
        });
        tokio::spawn(links.clone().run());
        tokio::spawn(links.clone().ask_where());
        let l = links.clone();
        tokio::spawn(async move { l.private.run(&l.hub).await });
        links
    }

    async fn run(self: Arc<Self>) {
        let mut every = tokio::time::interval(Duration::from_millis(500));
        let mut keepers = HashMap::<EndpointId, JoinHandle<()>>::new();
        let mut told = HashSet::<SocketAddr>::new();
        let mut trouble = None;
        let ask = !config::router_off().unwrap_or(true);
        let port = config::port().ok().flatten().filter(|_| ask);
        let way_in = router::way_in(port.unwrap_or(0));
        loop {
            every.tick().await;
            // Unreadable counts as stopped, and as nobody left in the group.
            let stopped = config::stopped().unwrap_or(true);
            let mut outside: HashSet<SocketAddr> =
                self.outside.lock().unwrap().values().copied().collect();
            let way = *way_in.borrow();
            outside.extend(way.addr);
            // iroh takes a moment to list a new address.
            let fresh = outside != told;
            for a in outside.difference(&told) {
                self.ep.add_external_addr(*a).await;
            }
            for a in told.difference(&outside) {
                self.ep.remove_external_addr(a).await;
            }
            told = outside;
            let addrs = self.ep.addr().ip_addrs().copied().collect();
            let me = self.me.to_string();
            let group = group::introduce(addrs).and_then(|_| group::load());
            self.looking.store(way.asking || fresh, Relaxed);
            // The links do not depend on this last part.
            let behind = group.as_ref().ok().map(|g| group::catch_up(&me, g));
            let wrong = match (&group, &behind) {
                (Err(e), _) | (_, Some(Err(e))) => Some(format!("{e:#}")),
                _ => None,
            };
            // Twice a second would fill the log.
            if let Some(e) = wrong.as_ref().filter(|_| wrong != trouble) {
                eprintln!("error: {e}");
            }
            trouble = wrong;
            let group = group.unwrap_or_default();
            let out = group.was_removed(&me) || stopped;
            let others: HashSet<EndpointId> = group
                .others(&me)
                .filter(|_| !out)
                .filter_map(|n| n.id.parse().ok())
                .collect();
            self.hub.set_group(others.clone());
            // Without a readable list, nobody has permission.
            let peers = config::peers().unwrap_or_default();
            self.private.set(match out {
                true => Who::default(),
                false => Who::new(&me, &group, &peers),
            });
            let digest = group.digest();
            if self
                .version
                .send_if_modified(|v| std::mem::replace(v, digest) != digest)
            {
                self.nudge.notify_waiters();
            }
            keepers.retain(|id, k| {
                let keep = others.contains(id);
                if !keep {
                    k.abort();
                }
                keep
            });
            for (id, line) in self.hub.linked() {
                if !others.contains(&id) {
                    let gone = group.was_removed(&id.to_string());
                    let code = if gone { REMOVED } else { 1 };
                    line.conn.close(code.into(), b"not in the group");
                    self.hub.drop_link(&id, &line);
                }
            }
            for id in others {
                keepers
                    .entry(id)
                    .or_insert_with(|| tokio::spawn(self.clone().keep(id)));
            }
        }
    }

    /// Stay linked with one computer. Both sides try: two routers often let
    /// packets in only if both ends send at the same time.
    async fn keep(self: Arc<Self>, id: EndpointId) {
        let mut pause = 1;
        loop {
            if let Some(line) = self.hub.link(&id) {
                let start = Instant::now();
                tokio::select! {
                    _ = line.conn.closed() => {}
                    _ = self.straighten(id, &line) => {}
                }
                self.hub.drop_link(&id, &line);
                // Another line may have taken its place.
                if self.hub.link(&id).is_none() {
                    // One that lets us in only to hang up, as after
                    // `llmrc stop`, must not be asked without end.
                    if start.elapsed() > Duration::from_secs(10) {
                        pause = 1;
                    }
                    tokio::time::sleep(Duration::from_secs(pause)).await;
                    pause = (pause * 2).min(15);
                }
                continue;
            }
            let group = group::load().unwrap_or_default();
            let mut to = EndpointAddr::new(id);
            for a in group.note(&id.to_string()).iter().flat_map(|n| &n.addrs) {
                to = to.with_ip_addr(*a);
            }
            if let Some(a) = self.last.lock().unwrap().get(&id) {
                to = to.with_ip_addr(*a);
            }
            // One that has never shared itself cannot be reached at all.
            let relay = config::relay().unwrap_or_default();
            if !to.is_empty() || relay == "default" {
                let by = self.hub.linked();
                to = to.with_addrs(by.iter().map(|(by, _)| pass::addr(by, &id)));
                if let Ok(url) = relay.parse() {
                    to = to.with_relay_url(url);
                }
                let dial = self.ep.connect(to, LINK);
                // Another computer that could pass us on makes a new try better
                // than this one.
                let help = async {
                    let known = |id| by.iter().any(|(b, _)| *b == id);
                    while self.hub.linked().iter().all(|(id, _)| known(*id)) {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                };
                tokio::select! {
                    r = tokio::time::timeout(Duration::from_secs(10), dial) => {
                        if let Ok(Ok(conn)) = r {
                            self.clone().adopt(conn, true);
                            continue;
                        }
                    }
                    _ = help => continue,
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(pause)) => {}
                _ = self.nudge.notified() => {}
            }
            pause = (pause * 2).min(15);
        }
    }

    /// While others pass a link on, keeps looking for a direct route. iroh tries
    /// at each new connection, but otherwise only once a minute. Ends if only a
    /// new link can help.
    async fn straighten(&self, id: EndpointId, line: &Line) {
        let mut pause = 3;
        let mut lost = false;
        loop {
            tokio::time::sleep(Duration::from_secs(pause)).await;
            // Twice, as it is also so for a moment while routes change.
            let was = std::mem::replace(&mut lost, pass::is_lost(&line.conn));
            if was && lost {
                line.conn.close(1u32.into(), b"new route");
                return;
            }
            if line.is_plain() {
                pause = 3;
            } else {
                self.ask(id).await;
                pause = (pause * 2).min(60);
            }
        }
    }

    /// Another computer linked to us, or we to it.
    pub fn adopt(self: Arc<Self>, conn: Connection, dialed: bool) {
        let id = conn.remote_id();
        let (me, them) = (self.me.to_string(), id.to_string());
        let known = group::load().is_ok_and(|g| {
            if g.was_removed(&them) {
                conn.close(REMOVED.into(), b"removed");
            }
            g.note(&them).is_some() && !g.was_removed(&me)
        });
        if !known || config::stopped().unwrap_or(true) {
            conn.close(1u32.into(), b"not in the group");
            return;
        }
        // If both sides got through at once, both keep the same one: that of
        // the computer whose id comes first. If the old one is older than that,
        // the other side has lost it, or it would not have called again.
        if let Some(old) = self.hub.link(&id)
            && old.since.elapsed() < Duration::from_secs(5)
            && old.conn.close_reason().is_none()
            && old.dialed != dialed
            && dialed != (me < them)
        {
            conn.close(0u32.into(), b"already linked");
            return;
        }
        net::let_in(&conn, true);
        let (line, old) = self.hub.add_link(id, conn, dialed);
        if let Some(old) = old {
            old.conn.close(0u32.into(), b"already linked");
        }
        self.nudge.notify_waiters();
        tokio::spawn(async move {
            tokio::select! {
                _ = self.tell(&line) => {}
                _ = self.listen(&line) => {}
                _ = self.carry(&line) => {}
            }
            // Whichever of them noticed first that it ended.
            if let Some(iroh::endpoint::ConnectionError::ApplicationClosed(c)) =
                line.conn.close_reason()
                && c.error_code == REMOVED.into()
            {
                let gone = News {
                    removed: vec![me.clone()],
                    ..News::default()
                };
                self.note(&them, group::learn(&me, &them, gone));
            }
            line.conn.close(1u32.into(), b"done");
            self.hub.drop_link(&id, &line);
        });
    }

    /// Say what we know, now, whenever it changes and once an hour: they take in
    /// only so much at a time.
    async fn tell(&self, line: &Line) -> Result<()> {
        let mut s = line.conn.open_uni().await?;
        let mut version = self.version.subscribe();
        loop {
            version.borrow_and_update();
            write_json(&mut s, &group::load()?.news()).await?;
            let hour = Duration::from_secs(group::HOUR);
            if let Ok(ended) = tokio::time::timeout(hour, version.changed()).await {
                ended?;
            }
        }
    }

    async fn listen(&self, line: &Line) -> Result<()> {
        let mut r = line.conn.accept_uni().await?;
        let from = line.conn.remote_id().to_string();
        loop {
            let news: News = read_json(&mut r, MAX_NEWS).await?;
            self.note(&from, group::learn(&self.me.to_string(), &from, news));
        }
    }

    /// A computer behind a router cannot tell what its address is outside, or
    /// that it changed. So it asks the others, one after another. Each time over
    /// a new connection, as an old one only shows where it came from at first.
    async fn ask_where(self: Arc<Self>) {
        let mut asked = VecDeque::<EndpointId>::new();
        let mut misses = 0;
        loop {
            let linked: Vec<_> = self.hub.linked().into_iter().map(|(id, _)| id).collect();
            asked.retain(|id| linked.contains(id));
            // Not as soon as a link ends: new ones often take each other's place.
            let still = |id: &EndpointId, _: &mut SocketAddr| linked.contains(id);
            self.outside.lock().unwrap().retain(still);
            let new = linked.iter().find(|id| !asked.contains(id)).copied();
            let mut pause = 20;
            if let Some(id) = new.or_else(|| asked.pop_front()) {
                asked.push_back(id);
                // One that cannot tell may mean that our own address changed.
                // The next one may know, so go round once without waiting.
                misses = if self.ask(id).await { 0 } else { misses + 1 };
                if misses % asked.len() != 0 {
                    pause = 2;
                }
            }
            // Ask a computer we are newly linked with right away.
            let wait = Instant::now() + Duration::from_secs(pause);
            while Instant::now() < wait
                && !self.hub.linked().iter().any(|(id, _)| !asked.contains(id))
            {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    /// Whether it could tell.
    async fn ask(&self, id: EndpointId) -> bool {
        let once = async || {
            let conn = self.ep.connect(id, WHERE).await?;
            let mut r = conn.accept_uni().await?;
            let seen: Option<SocketAddr> = read_json(&mut r, 1024).await?;
            conn.close(0u32.into(), b"thanks");
            anyhow::Ok(seen)
        };
        // It refuses until its own side of a new link is ready too.
        let answer = async {
            loop {
                if let Ok(seen) = once().await {
                    return seen;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
        // The link itself notices when the other side is gone.
        let Ok(seen) = tokio::time::timeout(Duration::from_secs(5), answer).await else {
            return false;
        };
        let mut outside = self.outside.lock().unwrap();
        match seen.filter(is_outside) {
            Some(a) => {
                outside.insert(id, a);
                true
            }
            None => {
                outside.remove(&id);
                false
            }
        }
    }

    /// The other half of `ask`.
    pub async fn say_where(&self, conn: Connection, from: Option<SocketAddr>) -> Result<()> {
        let id = conn.remote_id();
        if self.hub.link(&id).is_none() {
            conn.close(1u32.into(), b"not in the group");
            return Ok(());
        }
        if let Some(a) = from {
            self.last.lock().unwrap().insert(id, a);
        }
        let mut s = conn.open_uni().await?;
        write_json(&mut s, &from).await?;
        s.finish()?;
        conn.closed().await;
        Ok(())
    }

    /// Writes down what a computer told us.
    pub fn note(&self, from: &str, learned: Result<Vec<Change>>) {
        match learned {
            Ok(changes) => {
                for c in changes {
                    match c {
                        Change::New { name, .. } => {
                            audit(from, &format!("introduced {name}"));
                        }
                        Change::Gone { name, .. } => {
                            audit(from, &format!("said {name} was removed"));
                        }
                    }
                }
            }
            Err(e) => {
                crate::host::outward(e);
            }
        }
    }

    async fn carry(&self, line: &Line) -> Result<()> {
        loop {
            let m = line.conn.read_datagram().await?;
            if let Some(packet) = self.hub.take(line, false, m) {
                self.private.incoming(&line.conn.remote_id(), packet);
            }
        }
    }

    pub fn state(&self) -> State {
        let of = |(id, l): (EndpointId, Arc<Line>)| Online {
            id: id.to_string(),
            route: route(&l.conn),
        };
        State {
            online: self.hub.linked().into_iter().map(of).collect(),
            network: self.private.state(),
            looking: self.looking.load(Relaxed),
        }
    }
}

/// Not an address that only means something to the one who told us.
fn is_outside(a: &SocketAddr) -> bool {
    match a.ip() {
        IpAddr::V4(ip) => {
            !ip.is_loopback() && !ip.is_link_local() && !ip.is_multicast() && !ip.is_unspecified()
        }
        IpAddr::V6(ip) => {
            !ip.is_loopback()
                && !ip.is_unicast_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
        }
    }
}
