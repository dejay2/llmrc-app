//! Joins the private network card to the links.
//!
//! A program sends a packet to another computer's private address, the card
//! hands it to us, and it goes over the link with that computer. There the
//! owner's permission decides: it takes the same right as `llmrc forward`.

use std::{
    collections::{BTreeMap, HashMap},
    net::Ipv4Addr,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::Result;
use bytes::Bytes;
use iroh::EndpointId;
use tokio::sync::mpsc;

use crate::{
    config::Peer,
    group::Group,
    pass::Hub,
    proto::Scope,
    vnet::{self, Reader, Writer, gate::Gate},
};

/// More than this is dropped, as a real network would.
const QUEUE: usize = 1024;

/// Who has which address, and who may start something here. Brought up to date
/// twice a second, as looking it up for each packet would be slow.
#[derive(Default, Clone, PartialEq)]
pub struct Who {
    /// This computer's own address. None while nothing may pass.
    me: Option<Ipv4Addr>,
    by_ip: HashMap<Ipv4Addr, EndpointId>,
    by_id: HashMap<EndpointId, (Ipv4Addr, bool)>,
}

impl Who {
    pub fn new(me: &str, group: &Group, peers: &BTreeMap<String, Peer>) -> Who {
        let mut who = Who {
            me: group.note(me).map(|n| n.ip),
            ..Who::default()
        };
        for n in group.others(me) {
            // Two may claim the same address. Only one of them has it.
            let Some(id) = n.id.parse().ok() else {
                continue;
            };
            if who.me == Some(n.ip) || group.by_ip(n.ip).is_none_or(|o| o.id != n.id) {
                continue;
            }
            let open = peers
                .get(&n.device)
                .is_some_and(|p| p.scopes.contains(&Scope::Forward));
            who.by_ip.insert(n.ip, id);
            who.by_id.insert(id, (n.ip, open));
        }
        who
    }
}

pub struct Private {
    who: Mutex<Who>,
    gate: Mutex<Option<(Ipv4Addr, Gate)>>,
    card: Mutex<Option<mpsc::Sender<Bytes>>>,
    /// The port our own links use.
    port: u16,
    state: Mutex<String>,
}

impl Private {
    pub fn new(port: u16) -> Private {
        Private {
            who: Mutex::default(),
            gate: Mutex::default(),
            card: Mutex::default(),
            port,
            state: Mutex::default(),
        }
    }

    pub fn set(&self, who: Who) {
        *self.who.lock().unwrap() = who;
    }

    /// Empty: switched off. "on", or else what is wrong.
    pub fn state(&self) -> String {
        self.state.lock().unwrap().clone()
    }

    fn say(&self, state: String) {
        let mut old = self.state.lock().unwrap();
        if *old != state && !matches!(state.as_str(), "" | "on") {
            eprintln!("private network: {state}");
        }
        *old = state;
    }

    /// Uses the card whenever it is switched on. Never ends.
    pub async fn run(&self, hub: &Hub) {
        loop {
            let me = self.who.lock().unwrap().me;
            match me {
                None => self.say(String::new()),
                Some(ip) => match vnet::open(ip).await {
                    Ok(None) => self.say(String::new()),
                    Err(e) => self.say(format!("{e:#}")),
                    Ok(Some((from, to))) => {
                        self.say("on".into());
                        let end = self.pump(ip, from, to, hub).await;
                        *self.card.lock().unwrap() = None;
                        if let Err(e) = end {
                            self.say(format!("{e:#}"));
                        }
                    }
                },
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    async fn pump(&self, ip: Ipv4Addr, mut from: Reader, mut to: Writer, hub: &Hub) -> Result<()> {
        {
            // The same one as before if possible: it remembers what was started.
            let mut gate = self.gate.lock().unwrap();
            if gate.as_ref().is_none_or(|(old, _)| *old != ip) {
                *gate = Some((ip, Gate::new(ip)));
            }
        }
        let (tx, mut arrived) = mpsc::channel::<Bytes>(QUEUE);
        *self.card.lock().unwrap() = Some(tx);
        let mut check = tokio::time::interval(Duration::from_millis(500));
        let out = async {
            loop {
                let packet = from.recv().await?;
                if let Some(id) = self.outgoing(&packet)
                    && let Some(line) = hub.link(&id)
                {
                    line.send_ip(&packet);
                }
            }
        };
        let back = async {
            while let Some(packet) = arrived.recv().await {
                to.send(&packet).await?;
            }
            Ok(())
        };
        let changed = async {
            while self.who.lock().unwrap().me == Some(ip) {
                check.tick().await;
            }
        };
        tokio::select! {
            r = out => r,
            r = back => r,
            _ = changed => Ok(()),
        }
    }

    /// Which computer a packet from this one is for, if it may go.
    fn outgoing(&self, packet: &[u8]) -> Option<EndpointId> {
        // Our own links must never run through themselves.
        if udp_ports(packet).is_some_and(|(from, _)| from == self.port) {
            return None;
        }
        let mut gate = self.gate.lock().unwrap();
        let ip = gate.as_mut()?.1.outgoing(packet, Instant::now())?;
        self.who.lock().unwrap().by_ip.get(&ip).copied()
    }

    /// A packet that computer `id` sent for our card.
    pub fn incoming(&self, id: &EndpointId, packet: Bytes) {
        if self.lets_in(id, &packet)
            && let Some(card) = &*self.card.lock().unwrap()
        {
            // Full: dropped, and the sender will repeat it.
            let _ = card.try_send(packet);
        }
    }

    fn lets_in(&self, id: &EndpointId, packet: &[u8]) -> bool {
        if udp_ports(packet).is_some_and(|(_, to)| to == self.port) {
            return false;
        }
        let known = {
            let who = self.who.lock().unwrap();
            who.me.and_then(|_| who.by_id.get(id).copied())
        };
        let Some((ip, open)) = known else {
            return false;
        };
        let mut gate = self.gate.lock().unwrap();
        gate.as_mut()
            .is_some_and(|(_, g)| g.incoming(packet, ip, open, Instant::now()))
    }
}

/// The two port numbers of a UDP packet, sender first.
fn udp_ports(p: &[u8]) -> Option<(u16, u16)> {
    let n = |at: usize| Some(u16::from_be_bytes([*p.get(at)?, *p.get(at + 1)?]));
    let whole = n(6)? & 0x1fff == 0;
    (*p.first()? == 0x45 && *p.get(9)? == 17 && whole).then_some((n(20)?, n(22)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
    const FRIEND: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 2);
    const OTHER: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 3);

    fn udp(from: (Ipv4Addr, u16), to: (Ipv4Addr, u16)) -> Vec<u8> {
        let mut p = vec![0x45, 0, 0, 28, 0, 1, 0, 0, 64, 17, 0, 0];
        p.extend(from.0.octets());
        p.extend(to.0.octets());
        p.extend(from.1.to_be_bytes());
        p.extend(to.1.to_be_bytes());
        p.extend([0, 8, 0, 0]);
        p
    }

    fn id() -> EndpointId {
        iroh::SecretKey::generate().public()
    }

    #[test]
    fn who_gets_what() {
        let (friend, other) = (id(), id());
        let p = Private::new(47850);
        *p.gate.lock().unwrap() = Some((ME, Gate::new(ME)));
        let who = |open| Who {
            me: Some(ME),
            by_ip: [(FRIEND, friend), (OTHER, other)].into(),
            by_id: [(friend, (FRIEND, open)), (other, (OTHER, false))].into(),
        };
        p.set(who(true));

        // To the computer that has the address, and to nobody if none has.
        assert_eq!(p.outgoing(&udp((ME, 5), (FRIEND, 6))), Some(friend));
        let nobody = Ipv4Addr::new(198, 18, 0, 4);
        assert_eq!(p.outgoing(&udp((ME, 5), (nobody, 6))), None);

        // Allowed, not allowed, an answer, and under another's address.
        assert!(p.lets_in(&friend, &udp((FRIEND, 9), (ME, 80))));
        assert!(!p.lets_in(&other, &udp((OTHER, 9), (ME, 80))));
        assert_eq!(p.outgoing(&udp((ME, 80), (OTHER, 9))), Some(other));
        assert!(p.lets_in(&other, &udp((OTHER, 9), (ME, 80))));
        assert!(!p.lets_in(&other, &udp((FRIEND, 9), (ME, 80))));
        assert!(!p.lets_in(&id(), &udp((FRIEND, 9), (ME, 80))));

        // The links themselves stay out of it.
        assert_eq!(p.outgoing(&udp((ME, 47850), (FRIEND, 47850))), None);
        assert!(!p.lets_in(&friend, &udp((FRIEND, 1234), (ME, 47850))));

        // No longer allowed, and then nothing at all.
        p.set(who(false));
        assert!(!p.lets_in(&friend, &udp((FRIEND, 9), (ME, 81))));
        p.set(Who::default());
        assert!(!p.lets_in(&other, &udp((OTHER, 9), (ME, 80))));
        assert_eq!(p.outgoing(&udp((ME, 5), (FRIEND, 6))), None);
    }
}
