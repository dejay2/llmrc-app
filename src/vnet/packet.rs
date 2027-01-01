//! Reading the start of an IPv4 packet. Everything in it may be a lie.

use std::net::Ipv4Addr;

use super::{MTU, valid};

pub const ICMP: u8 = 1;
pub const TCP: u8 = 6;
pub const UDP: u8 = 17;

pub struct Packet<'a> {
    pub proto: u8,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
    pub id: u16,
    /// Where this piece belongs in a packet sent in pieces, in steps of 8 bytes.
    pub offset: u16,
    /// More pieces follow.
    pub more: bool,
    pub body: &'a [u8],
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

fn ip_at(b: &[u8], at: usize) -> Option<Ipv4Addr> {
    let raw: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
    Some(raw.into())
}

/// Version 4 with a header of exactly 20 bytes. A longer one carries options,
/// which nothing normal uses and which can ask a computer to pass packets on.
fn header(b: &[u8]) -> Option<Packet<'_>> {
    if *b.first()? != 0x45 {
        return None;
    }
    let piece = u16_at(b, 6)?;
    Some(Packet {
        proto: *b.get(9)?,
        src: ip_at(b, 12)?,
        dst: ip_at(b, 16)?,
        id: u16_at(b, 4)?,
        offset: piece & 0x1fff,
        more: piece & 0x2000 != 0,
        body: b.get(20..)?,
    })
}

impl<'a> Packet<'a> {
    pub fn parse(b: &'a [u8]) -> Option<Self> {
        let whole = b.len() <= MTU && u16_at(b, 2)? as usize == b.len();
        header(b).filter(|_| whole)
    }

    /// The packet an error message is about. Only its start is repeated there.
    fn quoted(b: &'a [u8]) -> Option<Self> {
        header(b).filter(|p| p.offset == 0)
    }

    /// The two port numbers, sender first.
    pub fn ports(&self) -> Option<(u16, u16)> {
        Some((u16_at(self.body, 0)?, u16_at(self.body, 2)?))
    }

    /// For ICMP: what kind of message, and its number for `ping`.
    pub fn icmp(&self) -> Option<Icmp<'a>> {
        // Shorter than its own header: nothing sensible.
        let rest = self.body.get(8..)?;
        Some(match (self.body[0], self.body[1]) {
            (8, 0) => Icmp::Ask(u16_at(self.body, 4)?),
            (0, 0) => Icmp::Answer(u16_at(self.body, 4)?),
            // Cannot be delivered, or took too long.
            (3 | 11, _) => Icmp::Error(Self::quoted(rest)?),
            // "Send that another way from now on" is not for others to say.
            (5, _) => return None,
            _ => Icmp::Other,
        })
    }
}

pub enum Icmp<'a> {
    Ask(u16),
    Answer(u16),
    Error(Packet<'a>),
    Other,
}

/// May this leave through the card of the computer with address `me`?
pub fn leaves(b: &[u8], me: Ipv4Addr) -> bool {
    Packet::parse(b).is_some_and(|p| p.src == me && p.dst != me && valid(p.dst))
}

/// May this come in through that card? The sender must be a private address
/// too, or any program could pretend to be the home router or this computer.
pub fn enters(b: &[u8], me: Ipv4Addr) -> bool {
    Packet::parse(b).is_some_and(|p| p.dst == me && p.src != me && valid(p.src))
}

/// From this computer to itself.
pub fn own(b: &[u8], me: Ipv4Addr) -> bool {
    Packet::parse(b).is_some_and(|p| p.src == me && p.dst == me)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const ME: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);
    pub const YOU: Ipv4Addr = Ipv4Addr::new(198, 19, 7, 2);

    pub fn ip(proto: u8, src: Ipv4Addr, dst: Ipv4Addr, body: &[u8]) -> Vec<u8> {
        let mut b = vec![0x45, 0, 0, 0, 0, 9, 0, 0, 64, proto, 0, 0];
        b.extend(src.octets());
        b.extend(dst.octets());
        b.extend(body);
        let len = b.len() as u16;
        b[2..4].copy_from_slice(&len.to_be_bytes());
        b
    }

    #[test]
    fn only_whole_plain_ipv4() {
        let good = ip(UDP, ME, YOU, &[0; 8]);
        assert!(Packet::parse(&good).is_some());
        for cut in 0..good.len() {
            assert!(Packet::parse(&good[..cut]).is_none(), "cut at {cut}");
        }
        let mut long = good.clone();
        long.push(0);
        assert!(Packet::parse(&long).is_none(), "more than it says");
        // IPv6, a header that is too short, one with options.
        for first in [0x60, 0x65, 0x44, 0x46, 0x4f] {
            let mut b = good.clone();
            b[0] = first;
            assert!(Packet::parse(&b).is_none(), "{first:x}");
        }
        assert!(Packet::parse(&ip(UDP, ME, YOU, &[0; MTU - 20])).is_some());
        assert!(Packet::parse(&ip(UDP, ME, YOU, &[0; MTU - 19])).is_none());
    }

    #[test]
    fn only_between_private_addresses() {
        let router = Ipv4Addr::new(192, 168, 1, 1);
        let all = Ipv4Addr::new(198, 19, 255, 255);
        let go = |src, dst| leaves(&ip(UDP, src, dst, &[0; 8]), ME);
        assert!(go(ME, YOU));
        for (src, dst) in [(YOU, ME), (YOU, YOU), (ME, ME), (ME, router), (ME, all)] {
            assert!(!go(src, dst), "{src} to {dst}");
        }
        let come = |src, dst| enters(&ip(UDP, src, dst, &[0; 8]), ME);
        assert!(come(YOU, ME));
        for (src, dst) in [
            (ME, ME),
            (ME, YOU),
            (YOU, YOU),
            (router, ME),
            (Ipv4Addr::LOCALHOST, ME),
            (all, ME),
        ] {
            assert!(!come(src, dst), "{src} to {dst}");
        }
    }

    #[test]
    fn rubbish_does_no_harm() {
        // A simple fixed sequence: failures can be repeated.
        let mut x = 1u32;
        for n in 0..20_000 {
            let mut b: Vec<u8> = (0..n % 90)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (x >> 24) as u8
                })
                .collect();
            // Mostly get past the first checks.
            if n % 4 != 0 && b.len() > 20 {
                let len = b.len() as u16;
                b[0] = 0x45;
                b[2..4].copy_from_slice(&len.to_be_bytes());
                b[9] = [ICMP, TCP, UDP][n % 3];
                b[20] %= 13;
            }
            if let Some(p) = Packet::parse(&b) {
                p.ports();
                p.icmp();
            }
        }
    }
}
