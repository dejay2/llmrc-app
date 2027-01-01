//! Reaching one computer through another.
//!
//! iroh sees this as one more kind of network. A packet for computer B "by way
//! of" F is handed to F over the link we have with it, and F hands it to B.
//! The packets are sealed for B, so F cannot read them. Over this path iroh
//! also works out a direct route, after which F is no longer needed.
//!
//! Nothing goes round in circles: packets that belong to a link between two
//! computers of the group are only passed on over links that are themselves
//! not passed on. Packets of a single command may use any link.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, Ordering::Relaxed},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::StreamExt;
use iroh::{
    EndpointId, TransportAddr,
    endpoint::{
        Connection,
        transports::{
            Addr, CustomEndpoint, CustomSender, CustomTransport, PathSelection,
            PathSelectionContext, PathSelector, RecvInfo, Transmit,
        },
    },
};
use iroh_base::CustomAddr;
use tokio::sync::mpsc;

/// Names our kind of network to iroh. Any number not in its list will do.
const KIND: u64 = 0x6c6c_6d72_6300;
/// Larger packets would have to be cut in two on most routes. iroh starts at
/// 1200 and tries larger ones by itself; without this it would settle on a
/// size that is always cut.
const MAX_PACKET: usize = 1252;
/// More than this is dropped, as a real network would.
const QUEUE: usize = 1024;

const TO: u8 = 1;
const FROM: u8 = 2;
const IP: u8 = 3;
const PIECE: u8 = 4;

/// The address "computer `to`, by way of computer `by`".
pub fn addr(by: &EndpointId, to: &EndpointId) -> TransportAddr {
    TransportAddr::Custom(custom(by, to))
}

fn custom(by: &EndpointId, to: &EndpointId) -> CustomAddr {
    CustomAddr::from_parts(KIND, &[by.as_bytes().as_slice(), to.as_bytes()].concat())
}

fn parse(a: &CustomAddr) -> Option<(EndpointId, EndpointId)> {
    let d: &[u8; 64] = a.data().try_into().ok().filter(|_| a.id() == KIND)?;
    let id = |b: &[u8]| EndpointId::from_bytes(b.try_into().ok()?).ok();
    Some((id(&d[..32])?, id(&d[32..])?))
}

/// Which computer passes packets on for this address, if one does.
pub fn by(a: &TransportAddr) -> Option<EndpointId> {
    match a {
        TransportAddr::Custom(a) => parse(a).map(|(by, _)| by),
        _ => None,
    }
}

/// A live connection that can carry packets for others.
pub struct Line {
    pub conn: Connection,
    /// This side made the connection.
    pub dialed: bool,
    pub since: Instant,
    /// Not itself passed on by another computer.
    plain: AtomicBool,
    next: AtomicU16,
    pieces: Mutex<Pieces>,
}

impl Line {
    fn new(conn: Connection, dialed: bool) -> Arc<Line> {
        let line = Arc::new(Line {
            dialed,
            since: Instant::now(),
            plain: AtomicBool::new(is_plain(&conn)),
            conn,
            next: AtomicU16::new(0),
            pieces: Mutex::default(),
        });
        // Ends with the connection.
        let (l, mut changes) = (Arc::downgrade(&line), line.conn.path_events());
        tokio::spawn(async move {
            while changes.next().await.is_some() {
                let Some(l) = l.upgrade() else { return };
                l.plain.store(is_plain(&l.conn), Relaxed);
            }
        });
        line
    }

    /// Sends one message, in pieces if the route needs it. Lost messages are
    /// normal: whatever is inside knows how to repeat itself.
    fn send(&self, kind: u8, id: Option<&EndpointId>, body: &[u8]) {
        let head = 1 + id.map_or(0, |_| 32);
        let mut b = BytesMut::with_capacity(head + body.len());
        b.put_u8(kind);
        if let Some(id) = id {
            b.put_slice(id.as_bytes());
        }
        b.put_slice(body);
        let Some(max) = self.conn.max_datagram_size() else {
            return;
        };
        if b.len() <= max {
            let _ = self.conn.send_datagram(b.freeze());
            return;
        }
        for p in cut_up(self.next.fetch_add(1, Relaxed), &b, max) {
            let _ = self.conn.send_datagram(p);
        }
    }

    pub fn is_plain(&self) -> bool {
        self.plain.load(Relaxed)
    }

    pub fn send_ip(&self, packet: &[u8]) {
        self.send(IP, None, packet);
    }
}

fn is_plain(c: &Connection) -> bool {
    in_use(c).is_some_and(|(to, _)| !to.is_custom())
}

/// The route in use, and how long an answer takes. iroh loses track of it when
/// the other side's address changes, though everything still arrives. Then it
/// may be any that is open, so this gives the least good one.
pub fn in_use(c: &Connection) -> Option<(TransportAddr, Duration)> {
    let paths = c.paths();
    let marked = paths.iter().find(|p| p.is_selected());
    let p = marked.or_else(|| paths.iter().max_by_key(|p| p.remote_addr().is_custom()))?;
    Some((p.remote_addr().clone(), p.rtt()))
}

/// Several routes are open and iroh does not know which one it uses.
pub fn is_lost(c: &Connection) -> bool {
    let paths = c.paths();
    paths.len() > 1 && !paths.iter().any(|p| p.is_selected())
}

fn cut_up(number: u16, whole: &[u8], max: usize) -> Vec<Bytes> {
    let parts = whole.chunks(max.saturating_sub(5).max(1));
    let count = parts.len();
    if count > 15 {
        return vec![];
    }
    let piece = |(i, part): (usize, &[u8])| {
        let mut b = BytesMut::with_capacity(5 + part.len());
        b.put_u8(PIECE);
        b.put_u16(number);
        b.put_u8(i as u8);
        b.put_u8(count as u8);
        b.put_slice(part);
        b.freeze()
    };
    parts.enumerate().map(piece).collect()
}

/// Messages that arrived in pieces and are not complete yet.
#[derive(Default)]
struct Pieces(VecDeque<(u16, Vec<Option<Bytes>>)>);

impl Pieces {
    fn add(&mut self, piece: Bytes) -> Option<Bytes> {
        let (head, part) = (piece.get(..5)?, piece.slice(5..));
        let number = u16::from_be_bytes([head[1], head[2]]);
        let (i, count) = (usize::from(head[3]), usize::from(head[4]));
        if i >= count || count > 15 {
            return None;
        }
        let at = match self.0.iter().position(|(n, _)| *n == number) {
            Some(at) if self.0[at].1.len() == count => at,
            Some(at) => {
                self.0.remove(at);
                return None;
            }
            None => {
                // One lost piece must not hold memory for ever.
                if self.0.len() >= 32 {
                    self.0.pop_front();
                }
                self.0.push_back((number, vec![None; count]));
                self.0.len() - 1
            }
        };
        self.0[at].1[i] = Some(part);
        if self.0[at].1.iter().any(Option::is_none) {
            return None;
        }
        let (_, parts) = self.0.remove(at)?;
        Some(parts.into_iter().flatten().flatten().collect())
    }
}

/// Where packets for and from other computers are handed over.
pub struct Hub {
    /// Computers of the group we have a link with.
    links: Mutex<HashMap<EndpointId, Arc<Line>>>,
    /// Single commands using this computer to reach another.
    users: Mutex<HashMap<EndpointId, Arc<Line>>>,
    /// Everyone in the group, linked or not.
    group: Mutex<HashSet<EndpointId>>,
    arrived: mpsc::Sender<(CustomAddr, Bytes)>,
    waiting: Mutex<Option<mpsc::Receiver<(CustomAddr, Bytes)>>>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hub")
    }
}

impl Hub {
    pub fn new() -> Arc<Hub> {
        let (arrived, waiting) = mpsc::channel(QUEUE);
        Arc::new(Hub {
            links: Mutex::default(),
            users: Mutex::default(),
            group: Mutex::default(),
            arrived,
            waiting: Mutex::new(Some(waiting)),
        })
    }

    pub fn set_group(&self, ids: HashSet<EndpointId>) {
        *self.group.lock().unwrap() = ids;
    }

    pub fn link(&self, id: &EndpointId) -> Option<Arc<Line>> {
        self.links.lock().unwrap().get(id).cloned()
    }

    pub fn linked(&self) -> Vec<(EndpointId, Arc<Line>)> {
        let all = self.links.lock().unwrap();
        all.iter().map(|(id, l)| (*id, l.clone())).collect()
    }

    /// Returns the line it replaces.
    pub fn add_link(
        &self,
        id: EndpointId,
        conn: Connection,
        dialed: bool,
    ) -> (Arc<Line>, Option<Arc<Line>>) {
        let line = Line::new(conn, dialed);
        let old = self.links.lock().unwrap().insert(id, line.clone());
        (line, old)
    }

    pub fn drop_link(&self, id: &EndpointId, line: &Arc<Line>) {
        let mut all = self.links.lock().unwrap();
        if all.get(id).is_some_and(|l| Arc::ptr_eq(l, line)) {
            all.remove(id);
        }
    }

    pub fn add_user(&self, conn: Connection) -> Arc<Line> {
        let (id, line) = (conn.remote_id(), Line::new(conn, false));
        self.users.lock().unwrap().insert(id, line.clone());
        line
    }

    pub fn drop_user(&self, line: &Arc<Line>) {
        self.users.lock().unwrap().remove(&line.conn.remote_id());
    }

    /// Something arrived on a line. Returns it if it is a packet for this
    /// computer's own network card.
    pub fn take(&self, line: &Line, user: bool, mut m: Bytes) -> Option<Bytes> {
        if m.first() == Some(&PIECE) {
            m = line.pieces.lock().unwrap().add(m)?;
        }
        if m.is_empty() {
            return None;
        }
        let kind = m.split_to(1)[0];
        if kind == IP {
            return (!user).then_some(m);
        }
        let other = m
            .get(..32)
            .and_then(|b| EndpointId::from_bytes(b.try_into().ok()?).ok())?;
        let body = m.slice(32..);
        let from = line.conn.remote_id();
        match kind {
            TO => {
                // A user's packets come from this computer's own commands or
                // from somebody who has logged in, never from another link.
                let on = match self.users.lock().unwrap().get(&other) {
                    Some(l) => Some(l.clone()),
                    None => self.link(&other).filter(|l| user || l.is_plain()),
                }?;
                on.send(FROM, Some(&from), &body);
            }
            FROM if !user => {
                let _ = self.arrived.try_send((custom(&from, &other), body));
            }
            _ => {}
        }
        None
    }

    fn send(&self, to: &CustomAddr, packet: &[u8]) {
        let Some((by, to)) = parse(to) else { return };
        let Some(line) = self.link(&by) else { return };
        if packet.len() > MAX_PACKET {
            return;
        }
        let between_links = self.group.lock().unwrap().contains(&to);
        if between_links && !line.is_plain() {
            return;
        }
        line.send(TO, Some(&to), packet);
    }
}

// ---- what iroh needs ----

#[derive(Debug)]
pub struct Transport(pub Arc<Hub>);

impl CustomTransport for Transport {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        let waiting = self.0.waiting.lock().unwrap().take();
        Ok(Box::new(Inbox {
            hub: self.0.clone(),
            waiting: waiting.ok_or_else(|| io::Error::other("already in use"))?,
            local: n0_watcher::Watchable::new(vec![]),
        }))
    }
}

#[derive(Debug)]
struct Inbox {
    hub: Arc<Hub>,
    waiting: mpsc::Receiver<(CustomAddr, Bytes)>,
    local: n0_watcher::Watchable<Vec<CustomAddr>>,
}

impl CustomEndpoint for Inbox {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.local.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(Outbox(self.hub.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut n = 0;
        while n < bufs.len() {
            match self.waiting.poll_recv(cx) {
                Poll::Ready(Some((from, packet))) => {
                    let Some(to) = bufs[n].get_mut(..packet.len()) else {
                        continue; // larger than anything iroh sends
                    };
                    to.copy_from_slice(&packet);
                    infos[n] = RecvInfo::new(from, None);
                    metas[n].len = packet.len();
                    metas[n].stride = packet.len();
                    n += 1;
                }
                Poll::Ready(None) => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                Poll::Pending if n == 0 => return Poll::Pending,
                Poll::Pending => break,
            }
        }
        Poll::Ready(Ok(n))
    }
}

#[derive(Debug)]
struct Outbox(Arc<Hub>);

impl CustomSender for Outbox {
    fn is_valid_send_addr(&self, a: &CustomAddr) -> bool {
        a.id() == KIND
    }

    fn poll_send(
        &self,
        _cx: &mut Context,
        to: &CustomAddr,
        _from: Option<&CustomAddr>,
        t: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        for packet in t
            .contents
            .chunks(t.segment_size.unwrap_or(usize::MAX).max(1))
        {
            self.0.send(to, packet);
        }
        Poll::Ready(Ok(()))
    }
}

/// Prefers a direct route, then another of our computers, then a relay. Among
/// equals the quickest wins, but only if it is clearly quicker.
#[derive(Debug)]
pub struct Prefer;

impl PathSelector for Prefer {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let rank = |a: &Addr| match a {
            Addr::Ip(_) => 0,
            Addr::Custom(_) => 1,
            _ => 2,
        };
        let current = ctx.current();
        let mut out = PathSelection::none();
        let best = ctx
            .paths()
            .filter_map(|p| {
                let rtt = p.stats()?.rtt.as_micros() as i64;
                let kept = current == Some(p.network_path());
                let score = rtt - if kept { 5000 } else { 0 };
                Some(((rank(&p.network_path().remote()), score), p))
            })
            .min_by_key(|(score, _)| *score);
        if let Some((_, p)) = best {
            out.set(&p);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    fn addresses_round_trip() {
        let (a, b) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        assert_eq!(parse(&custom(&a, &b)), Some((a, b)));
        assert_eq!(by(&addr(&a, &b)), Some(a));
        assert_eq!(parse(&CustomAddr::from_parts(KIND, b"short")), None);
        let other = CustomAddr::from_parts(1, custom(&a, &b).data());
        assert_eq!(parse(&other), None);
    }

    #[test]
    fn pieces_make_the_whole_in_any_order() {
        let whole: Vec<u8> = (0..3000).map(|i| i as u8).collect();
        let mut a = cut_up(7, &whole, 1100);
        assert_eq!(a.len(), 3);
        assert!(a.iter().all(|p| p.len() <= 1100));
        a.reverse();
        let b = cut_up(8, b"another one, cut up", 10);
        let mut p = Pieces::default();
        assert!(p.add(a[0].clone()).is_none());
        assert!(p.add(b[0].clone()).is_none());
        assert!(p.add(a[1].clone()).is_none());
        assert!(p.add(a[1].clone()).is_none()); // twice
        assert_eq!(p.add(a[2].clone()).unwrap(), whole);
    }

    #[test]
    fn broken_pieces_do_no_harm() {
        let mut p = Pieces::default();
        for bad in [
            &[PIECE][..],
            &[PIECE, 0, 1, 2, 2],
            &[PIECE, 0, 1, 0, 200],
            &[PIECE, 0, 1, 0, 0],
        ] {
            assert!(p.add(Bytes::copy_from_slice(bad)).is_none());
        }
        for n in 0..1000u16 {
            let [a, b] = n.to_be_bytes();
            p.add(Bytes::copy_from_slice(&[PIECE, a, b, 0, 2, 9]));
        }
        assert!(p.0.len() <= 32);
        // The same number with another count.
        p.add(Bytes::copy_from_slice(&[PIECE, 3, 231, 1, 3, 9]));
        assert!(p.0.iter().all(|(_, v)| v.len() == 2));
    }
}
