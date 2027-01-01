//! Which packets may pass between this computer's card and another computer.
//!
//! What this computer sends may always go. What comes in needs this computer's
//! permission, or must be an answer to something this computer started.

use std::{
    collections::HashMap,
    hash::Hash,
    net::Ipv4Addr,
    time::{Duration, Instant},
};

use super::packet::{self, ICMP, Icmp, Packet, TCP, UDP};

const SHORT: Duration = Duration::from_secs(120);
/// Programs commonly check a silent TCP connection every two hours.
const LONG: Duration = Duration::from_secs(3 * 3600);
/// How long the pieces of one packet may take to arrive.
const PIECES: Duration = Duration::from_secs(30);

const FIN: u8 = 1;
const SYN: u8 = 2;
const RST: u8 = 4;
const ACK: u8 = 16;

struct Seen {
    last: Instant,
    keep: Duration,
    /// TCP: which side has said goodbye. 1 is this computer, 2 the other.
    ended: u8,
}

/// Remembers a limited number of things for a limited time.
struct Memory<K> {
    all: HashMap<K, Seen>,
    max: usize,
}

impl<K: Hash + Eq + Copy> Memory<K> {
    fn new(max: usize) -> Self {
        Self {
            all: HashMap::new(),
            max,
        }
    }

    fn get(&mut self, k: K, now: Instant) -> Option<&mut Seen> {
        if self.all.get(&k).is_some_and(|s| s.over(now)) {
            self.all.remove(&k);
        }
        self.all.get_mut(&k)
    }

    fn put(&mut self, k: K, keep: Duration, now: Instant) {
        if self.all.len() >= self.max && !self.all.contains_key(&k) {
            self.all.retain(|_, s| !s.over(now));
            if self.all.len() >= self.max
                && let Some(oldest) = self.all.iter().min_by_key(|(_, s)| s.last).map(|e| *e.0)
            {
                self.all.remove(&oldest);
            }
        }
        self.all.insert(
            k,
            Seen {
                last: now,
                keep,
                ended: 0,
            },
        );
    }
}

impl Seen {
    fn over(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last) >= self.keep
    }

    fn tcp(&mut self, flags: u8, side: u8, now: Instant) {
        self.last = now;
        if flags & RST != 0 {
            self.ended = 3;
        } else if flags & FIN != 0 {
            self.ended |= side;
        }
        // One that was never answered is not worth remembering for hours, nor
        // one that is over.
        if self.ended == 3 {
            self.keep = SHORT;
        } else if side == 2 {
            self.keep = LONG;
        }
    }
}

/// A conversation. `port` is this computer's; for `ping` it is its number.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Flow {
    proto: u8,
    port: u16,
    peer: Ipv4Addr,
    peer_port: u16,
}

impl Flow {
    /// The one a packet sent by this computer belongs to.
    fn sent(p: &Packet) -> Option<Self> {
        let (port, peer_port) = match p.proto {
            TCP | UDP => p.ports()?,
            ICMP => match p.icmp()? {
                Icmp::Ask(id) => (id, 0),
                _ => return None,
            },
            _ => return None,
        };
        Some(Self {
            proto: p.proto,
            port,
            peer: p.dst,
            peer_port,
        })
    }

    /// The one a packet from another computer belongs to, for TCP and UDP.
    fn got(p: &Packet) -> Option<Self> {
        let (peer_port, port) = p.ports()?;
        Some(Self {
            proto: p.proto,
            port,
            peer: p.src,
            peer_port,
        })
    }
}

/// Keep one for as long as this computer keeps its address: a new one has
/// forgotten which connections are this computer's own.
pub struct Gate {
    me: Ipv4Addr,
    /// Started by this computer, so answers may come in.
    ours: Memory<Flow>,
    /// UDP started by a computer that was allowed to. Should it lose that right,
    /// our answers to it must not count as something we started.
    theirs: Memory<Flow>,
    /// Packets sent in pieces, whose first piece was let in.
    pieces: Memory<(Ipv4Addr, u16, u8)>,
}

impl Gate {
    pub fn new(me: Ipv4Addr) -> Gate {
        Gate {
            me,
            ours: Memory::new(8192),
            theirs: Memory::new(8192),
            pieces: Memory::new(256),
        }
    }

    /// A packet from this computer: where it goes, or None to drop. Remembers
    /// it so that answers may come back.
    pub fn outgoing(&mut self, packet: &[u8], now: Instant) -> Option<Ipv4Addr> {
        if !packet::leaves(packet, self.me) {
            return None;
        }
        let p = Packet::parse(packet)?;
        if p.offset == 0 {
            whole_header(&p)?;
            if let Some(flow) = Flow::sent(&p) {
                self.remember(flow, &p, now)?;
            }
        }
        Some(p.dst)
    }

    fn remember(&mut self, flow: Flow, p: &Packet, now: Instant) -> Option<()> {
        match p.proto {
            TCP => {
                let flags = *p.body.get(13)?;
                // Only asking for a new connection makes it ours. Anything else
                // may be an answer on one that the other side started.
                if opens(flags) {
                    self.ours.put(flow, SHORT, now);
                } else if let Some(s) = self.ours.get(flow, now) {
                    s.tcp(flags, 1, now);
                }
            }
            UDP => {
                if let Some(s) = self.theirs.get(flow, now) {
                    s.last = now;
                } else {
                    self.ours.put(flow, SHORT, now);
                }
            }
            _ => self.ours.put(flow, SHORT, now),
        }
        Some(())
    }

    /// A packet from the computer with address `from`. `open`: this computer
    /// lets that one in.
    pub fn incoming(&mut self, packet: &[u8], from: Ipv4Addr, open: bool, now: Instant) -> bool {
        if !packet::enters(packet, self.me) {
            return false;
        }
        let Some(p) = Packet::parse(packet) else {
            return false;
        };
        if p.src != from {
            return false;
        }
        let piece = (p.src, p.id, p.proto);
        if p.offset > 0 {
            // A piece this near the start could overwrite the part of the first
            // piece that was checked.
            return p.offset >= 3 && (open || self.pieces.get(piece, now).is_some());
        }
        if whole_header(&p).is_none() {
            return false;
        }
        let answer = self.answer(&p, open, now);
        if answer && !open && p.more {
            self.pieces.put(piece, PIECES, now);
        }
        open || answer
    }

    /// Does this belong to something this computer started?
    fn answer(&mut self, p: &Packet, open: bool, now: Instant) -> bool {
        match p.proto {
            TCP => {
                let (Some(flow), Some(flags)) = (Flow::got(p), p.body.get(13)) else {
                    return false;
                };
                if opens(*flags) {
                    if open {
                        // From here on these ports are their connection.
                        self.ours.all.remove(&flow);
                    }
                    return false;
                }
                let seen = self.ours.get(flow, now);
                seen.map(|s| s.tcp(*flags, 2, now)).is_some()
            }
            UDP => {
                let Some(flow) = Flow::got(p) else {
                    return false;
                };
                if let Some(s) = self.ours.get(flow, now) {
                    s.last = now;
                    return true;
                }
                if open {
                    self.theirs.put(flow, SHORT, now);
                }
                false
            }
            ICMP => match p.icmp() {
                Some(Icmp::Answer(id)) => {
                    let ask = Flow {
                        proto: ICMP,
                        port: id,
                        peer: p.src,
                        peer_port: 0,
                    };
                    self.ours.get(ask, now).is_some()
                }
                // Only about a packet we sent to that same computer.
                Some(Icmp::Error(about)) => {
                    about.src == self.me
                        && about.dst == p.src
                        && Flow::sent(&about).is_some_and(|f| self.ours.get(f, now).is_some())
                }
                _ => false,
            },
            _ => false,
        }
    }
}

/// Asks for a new connection, whatever else it claims to be.
fn opens(flags: u8) -> bool {
    flags & (SYN | ACK) == SYN
}

/// The first piece must hold everything that is checked here.
fn whole_header(p: &Packet) -> Option<()> {
    match p.proto {
        TCP => p.body.get(19).map(|_| ()),
        UDP => p.body.get(7).map(|_| ()),
        ICMP => p.icmp().map(|_| ()),
        _ => Some(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::packet::tests::{ME, YOU, ip},
        *,
    };

    const OTHER: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 3);

    fn ports(from: u16, to: u16) -> Vec<u8> {
        [from.to_be_bytes(), to.to_be_bytes()].concat()
    }
    fn udp(src: Ipv4Addr, sp: u16, dst: Ipv4Addr, dp: u16) -> Vec<u8> {
        ip(UDP, src, dst, &[ports(sp, dp), vec![0; 4]].concat())
    }
    fn tcp(src: Ipv4Addr, sp: u16, dst: Ipv4Addr, dp: u16, flags: u8) -> Vec<u8> {
        let mut b = ports(sp, dp);
        b.resize(20, 0);
        b[13] = flags;
        ip(TCP, src, dst, &b)
    }
    fn icmp(src: Ipv4Addr, dst: Ipv4Addr, kind: u8, id: u16, rest: &[u8]) -> Vec<u8> {
        let mut b = vec![kind, 0, 0, 0];
        b.extend(id.to_be_bytes());
        b.extend([0, 0]);
        b.extend(rest);
        ip(ICMP, src, dst, &b)
    }
    fn piece(mut b: Vec<u8>, id: u16, offset: u16, more: bool) -> Vec<u8> {
        b[4..6].copy_from_slice(&id.to_be_bytes());
        b[6..8].copy_from_slice(&(offset | u16::from(more) << 13).to_be_bytes());
        b
    }

    /// The gate with a clock, so that tests read as a story.
    struct T(Gate, Instant);
    impl T {
        fn new() -> Self {
            T(Gate::new(ME), Instant::now())
        }
        fn wait(&mut self, secs: u64) {
            self.1 += Duration::from_secs(secs);
        }
        fn send(&mut self, b: Vec<u8>) {
            assert!(self.0.outgoing(&b, self.1).is_some());
        }
        fn shut(&mut self, b: Vec<u8>) -> bool {
            self.0.incoming(&b, YOU, false, self.1)
        }
        fn open(&mut self, b: Vec<u8>) -> bool {
            self.0.incoming(&b, YOU, true, self.1)
        }
    }

    #[test]
    fn addresses_must_be_right() {
        let mut t = T::new();
        assert_eq!(t.0.outgoing(&udp(ME, 1, YOU, 2), t.1), Some(YOU));
        assert_eq!(t.0.outgoing(&udp(YOU, 1, OTHER, 2), t.1), None);
        assert_eq!(t.0.outgoing(&udp(ME, 1, ME, 2), t.1), None);
        let router = Ipv4Addr::new(192, 168, 1, 1);
        assert_eq!(t.0.outgoing(&udp(ME, 1, router, 2), t.1), None);
        assert_eq!(t.0.outgoing(b"rubbish", t.1), None);
        // Even a computer that is allowed in speaks only for itself, to us.
        assert!(t.open(udp(YOU, 2, ME, 1)));
        assert!(!t.open(udp(OTHER, 2, ME, 1)));
        assert!(!t.open(udp(YOU, 2, OTHER, 1)));
        assert!(!t.open(udp(ME, 2, ME, 1)));
        assert!(!t.open(b"rubbish".to_vec()));
        // The computer on that link claims an address that is not private.
        assert!(!t.0.incoming(&udp(router, 2, ME, 1), router, true, t.1));
    }

    #[test]
    fn udp_answers_come_back_for_a_while() {
        let mut t = T::new();
        assert!(!t.shut(udp(YOU, 53, ME, 4000)), "nothing asked yet");
        t.send(udp(ME, 4000, YOU, 53));
        assert!(t.shut(udp(YOU, 53, ME, 4000)));
        assert!(!t.shut(udp(YOU, 54, ME, 4000)), "another port there");
        assert!(!t.shut(udp(YOU, 53, ME, 4001)), "another port here");
        assert!(!t.shut(tcp(YOU, 53, ME, 4000, ACK)), "another protocol");
        let other = udp(OTHER, 53, ME, 4000);
        assert!(!t.0.incoming(&other, OTHER, false, t.1), "another computer");
        t.wait(119);
        assert!(t.shut(udp(YOU, 53, ME, 4000)), "still in use");
        t.wait(119);
        assert!(t.shut(udp(YOU, 53, ME, 4000)), "still in use");
        t.wait(120);
        assert!(!t.shut(udp(YOU, 53, ME, 4000)), "forgotten");
    }

    #[test]
    fn tcp_they_answer_but_never_start() {
        let mut t = T::new();
        t.send(tcp(ME, 4000, YOU, 22, SYN));
        for flags in [SYN, SYN | FIN, SYN | RST, SYN | 8 | 32 | 64 | 128] {
            assert!(!t.shut(tcp(YOU, 22, ME, 4000, flags)), "{flags:b}");
        }
        assert!(t.shut(tcp(YOU, 22, ME, 4000, SYN | ACK)));
        t.send(tcp(ME, 4000, YOU, 22, ACK));
        assert!(t.shut(tcp(YOU, 22, ME, 4000, ACK)));
        assert!(!t.shut(tcp(YOU, 22, ME, 4000, SYN)), "not even now");
        assert!(!t.shut(tcp(YOU, 23, ME, 4000, ACK)));
        t.wait(2 * 3600 + 60);
        assert!(t.shut(tcp(YOU, 22, ME, 4000, ACK)), "silent for two hours");
        t.wait(3 * 3600);
        assert!(!t.shut(tcp(YOU, 22, ME, 4000, ACK)));
    }

    #[test]
    fn only_asking_makes_a_connection_ours() {
        let mut t = T::new();
        for flags in [ACK, SYN | ACK, RST, FIN | ACK, 0] {
            t.send(tcp(ME, 22, YOU, 4000, flags));
            assert!(!t.shut(tcp(YOU, 4000, ME, 22, ACK)), "{flags:b}");
        }
    }

    #[test]
    fn finished_or_unanswered_tcp_is_forgotten_soon() {
        // Never answered.
        let mut t = T::new();
        t.send(tcp(ME, 1, YOU, 22, SYN));
        t.wait(120);
        assert!(!t.shut(tcp(YOU, 22, ME, 1, SYN | ACK)));
        // Both sides said goodbye.
        t.send(tcp(ME, 2, YOU, 22, SYN));
        assert!(t.shut(tcp(YOU, 22, ME, 2, SYN | ACK)));
        t.send(tcp(ME, 2, YOU, 22, FIN | ACK));
        t.wait(600);
        assert!(
            t.shut(tcp(YOU, 22, ME, 2, ACK)),
            "they may still be sending"
        );
        assert!(t.shut(tcp(YOU, 22, ME, 2, FIN | ACK)));
        t.send(tcp(ME, 2, YOU, 22, ACK));
        t.wait(120);
        assert!(!t.shut(tcp(YOU, 22, ME, 2, ACK)));
        // Broken off.
        t.send(tcp(ME, 3, YOU, 22, SYN));
        assert!(t.shut(tcp(YOU, 22, ME, 3, SYN | ACK)));
        assert!(t.shut(tcp(YOU, 22, ME, 3, RST)));
        t.wait(120);
        assert!(!t.shut(tcp(YOU, 22, ME, 3, ACK)));
        // The same ports used again work again.
        t.send(tcp(ME, 3, YOU, 22, SYN));
        assert!(t.shut(tcp(YOU, 22, ME, 3, SYN | ACK)));
    }

    #[test]
    fn losing_permission_ends_what_they_started() {
        let mut t = T::new();
        // They connect to us and we answer.
        assert!(t.open(tcp(YOU, 4000, ME, 22, SYN)));
        t.send(tcp(ME, 22, YOU, 4000, SYN | ACK));
        assert!(t.open(tcp(YOU, 4000, ME, 22, ACK)));
        assert!(!t.shut(tcp(YOU, 4000, ME, 22, ACK)));
        // The same with UDP, though our side keeps talking.
        assert!(t.open(udp(YOU, 4000, ME, 53)));
        for _ in 0..5 {
            t.send(udp(ME, 53, YOU, 4000));
            assert!(!t.shut(udp(YOU, 4000, ME, 53)));
            t.wait(100);
        }
        // What we started stays ours through it all.
        t.send(udp(ME, 5000, YOU, 53));
        assert!(t.open(udp(YOU, 53, ME, 5000)));
        assert!(t.shut(udp(YOU, 53, ME, 5000)));
    }

    #[test]
    fn ports_of_ours_reused_by_them_are_theirs() {
        let mut t = T::new();
        t.send(tcp(ME, 22, YOU, 4000, SYN));
        assert!(t.shut(tcp(YOU, 4000, ME, 22, SYN | ACK)));
        assert!(t.open(tcp(YOU, 4000, ME, 22, SYN)));
        assert!(!t.shut(tcp(YOU, 4000, ME, 22, ACK)));
    }

    #[test]
    fn ping_answers_only_to_our_ping() {
        let mut t = T::new();
        assert!(!t.shut(icmp(YOU, ME, 0, 7, b"")));
        assert!(!t.shut(icmp(YOU, ME, 8, 7, b"")), "they may not ping us");
        assert!(t.open(icmp(YOU, ME, 8, 7, b"")), "unless allowed");
        t.send(icmp(ME, YOU, 0, 9, b""));
        assert!(!t.shut(icmp(YOU, ME, 0, 9, b"")), "we answered, not asked");
        t.send(icmp(ME, YOU, 8, 7, b""));
        assert!(t.shut(icmp(YOU, ME, 0, 7, b"")));
        assert!(!t.shut(icmp(YOU, ME, 0, 8, b"")));
        assert!(!t.shut(icmp(YOU, ME, 8, 7, b"")));
        t.wait(120);
        assert!(!t.shut(icmp(YOU, ME, 0, 7, b"")));
    }

    #[test]
    fn errors_must_be_about_what_we_sent() {
        let mut t = T::new();
        let (u, s, e) = (
            udp(ME, 4000, YOU, 53),
            tcp(ME, 4000, YOU, 22, SYN),
            icmp(ME, YOU, 8, 7, b""),
        );
        for sent in [&u, &s, &e] {
            for kind in [3, 11] {
                assert!(!t.shut(icmp(YOU, ME, kind, 0, sent)), "not sent yet");
            }
        }
        for sent in [&u, &s, &e] {
            t.send(sent.clone());
            for kind in [3, 11] {
                // Often only the header and eight bytes are repeated.
                assert!(t.shut(icmp(YOU, ME, kind, 0, &sent[..28])));
                assert!(!t.shut(icmp(YOU, ME, kind, 0, &sent[..22])), "too little");
            }
            for kind in [4, 5, 9, 12, 13, 17] {
                assert!(!t.shut(icmp(YOU, ME, kind, 0, sent)), "kind {kind}");
            }
        }
        let bad = [
            udp(ME, 4001, YOU, 53),
            udp(YOU, 4000, ME, 53),
            udp(ME, 4000, OTHER, 53),
            piece(u.clone(), 9, 100, false),
        ];
        for about in bad {
            assert!(!t.shut(icmp(YOU, ME, 3, 0, &about)));
        }
        // Another computer cannot speak about our link with this one.
        let lie = icmp(OTHER, ME, 3, 0, &u);
        assert!(!t.0.incoming(&lie, OTHER, false, t.1));
        // Changing our routes is for nobody.
        assert!(!t.open(icmp(YOU, ME, 5, 0, &u)));
    }

    #[test]
    fn other_protocols_need_permission() {
        let mut t = T::new();
        for proto in [0, 2, 4, 41, 47, 132, 255] {
            t.send(ip(proto, ME, YOU, &[0; 20]));
            assert!(!t.shut(ip(proto, YOU, ME, &[0; 20])), "{proto}");
            assert!(t.open(ip(proto, YOU, ME, &[0; 20])), "{proto}");
        }
    }

    #[test]
    fn pieces_follow_their_first() {
        let mut t = T::new();
        let answer = udp(YOU, 53, ME, 4000);
        t.send(udp(ME, 4000, YOU, 53));
        assert!(
            !t.shut(piece(answer.clone(), 5, 100, false)),
            "no first yet"
        );
        assert!(t.shut(piece(answer.clone(), 5, 0, true)));
        assert!(t.shut(piece(answer.clone(), 5, 100, true)));
        assert!(t.shut(piece(answer.clone(), 5, 200, false)));
        assert!(!t.shut(piece(answer.clone(), 6, 100, false)), "another id");
        let other = piece(tcp(YOU, 53, ME, 4000, ACK), 5, 100, false);
        assert!(!t.shut(other), "another protocol");
        for near in [1, 2] {
            let b = piece(answer.clone(), 5, near, true);
            assert!(!t.shut(b.clone()) && !t.open(b), "over the header");
        }
        // A first piece that is refused brings nothing with it.
        assert!(!t.shut(piece(udp(YOU, 9, ME, 9), 7, 0, true)));
        assert!(!t.shut(piece(answer.clone(), 7, 100, false)));
        // One let in by permission says nothing about later.
        assert!(t.open(piece(udp(YOU, 9, ME, 9), 8, 0, true)));
        assert!(!t.shut(piece(answer.clone(), 8, 100, false)));
        t.wait(30);
        assert!(!t.shut(piece(answer, 5, 300, false)), "too late");
    }

    #[test]
    fn a_first_piece_too_small_to_check_is_refused() {
        let mut t = T::new();
        t.send(tcp(ME, 4000, YOU, 22, SYN));
        let tiny = ip(TCP, YOU, ME, &ports(22, 4000));
        for b in [tiny.clone(), piece(tiny, 5, 0, true)] {
            assert!(!t.shut(b.clone()) && !t.open(b));
        }
        assert_eq!(t.0.outgoing(&ip(UDP, ME, YOU, &[0; 7]), t.1), None);
    }

    #[test]
    fn memory_is_limited_and_the_oldest_goes() {
        let mut t = T::new();
        let (first, second) = (udp(YOU, 1, ME, 1), udp(YOU, 1, ME, 2));
        t.send(udp(ME, 1, YOU, 1));
        t.wait(1);
        for port in 2..=8192 {
            t.send(udp(ME, port, YOU, 1));
        }
        assert_eq!(t.0.ours.all.len(), 8192);
        // Using the first makes it younger than the second.
        t.wait(1);
        assert!(t.shut(first.clone()));
        t.wait(1);
        for port in 1..=8191 {
            assert!(t.open(udp(YOU, port, ME, 9)));
        }
        assert_eq!(t.0.ours.all.len(), 8192, "theirs do not push ours out");
        t.send(udp(ME, 9999, YOU, 1));
        assert_eq!(t.0.ours.all.len(), 8192);
        assert!(t.shut(first));
        let left = (2..=8192).filter(|p| t.shut(udp(YOU, 1, ME, *p))).count();
        assert_eq!(left, 8190);
        for id in 0..1000 {
            assert!(t.shut(piece(udp(YOU, 1, ME, 1), id, 0, true)));
        }
        assert_eq!(t.0.pieces.all.len(), 256);
        // Everything runs out together.
        t.wait(120);
        t.send(udp(ME, 10_000, YOU, 1));
        assert_eq!(t.0.ours.all.len(), 1);
        assert!(!t.shut(second));
    }
}
