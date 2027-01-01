//! A private network card, so that any program can reach the other computers.
//!
//! Only `helper` runs with administrator rights. It creates the card and hands
//! packets to the normal llmrc over a local channel. It never uses the network.

mod card;
mod channel;
pub mod gate;
pub mod helper;
mod packet;
mod setup;

use std::{io::ErrorKind, net::Ipv4Addr, time::Duration};

use anyhow::{Context, Result, bail};
use tokio::io::{ReadHalf, WriteHalf, split};

pub use setup::{Network, PART, command};

use crate::admin::system;

/// The largest packet. Every IPv6 link must carry this much, and it leaves room
/// for our own wrapping on ordinary ones.
pub const MTU: usize = 1280;

/// Set aside for testing network equipment, so no home or office uses it.
const RANGE: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 0);
const PREFIX: u8 = 15;

const BUSY: &str = "another llmrc on this computer is using the private network";

/// Is this usable as a private address here? The first and last one of the
/// range have a meaning of their own.
pub fn valid(ip: Ipv4Addr) -> bool {
    let (ip, first) = (ip.to_bits(), RANGE.to_bits());
    let last = first | (u32::MAX >> PREFIX);
    first < ip && ip < last
}

/// Address number `n` of the range, which is not always a valid one.
pub fn nth(n: u32) -> Ipv4Addr {
    Ipv4Addr::from_bits(RANGE.to_bits() | n & (u32::MAX >> PREFIX))
}

/// What programs on this computer send. The card is there until both this and
/// the `Writer` are dropped.
pub struct Reader(channel::In<ReadHalf<channel::Client>>);

pub struct Writer(channel::Out<WriteHalf<channel::Client>>);

impl Reader {
    /// One IP packet. Fails when the helper went away. Nothing is lost when
    /// this is cancelled.
    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        self.0.next().await?.context("the network helper stopped")
    }
}

impl Writer {
    /// Fails only when the helper went away. A packet that is too large is
    /// dropped, as on any network: it may come from another computer, which must
    /// not be able to end this. Can be cancelled.
    pub async fn send(&mut self, packet: &[u8]) -> Result<()> {
        if packet.len() > MTU {
            return Ok(());
        }
        let sent = self.0.send(packet).await;
        sent.context("the network helper stopped")
    }
}

/// Connects to the helper and brings the card up with this address.
/// None: the owner has not switched it on. Err: it is on but not working.
pub async fn open(ip: Ipv4Addr) -> Result<Option<(Reader, Writer)>> {
    if !valid(ip) {
        bail!("{ip} is not a private llmrc address");
    }
    let line = match channel::connect().await {
        Ok(l) => l,
        Err(e) => {
            // Windows says "busy", which has no name of its own here.
            let busy = cfg!(windows) && e.raw_os_error() == Some(231);
            let absent = matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused);
            if absent && !PART.is_on() {
                return Ok(None);
            }
            if absent {
                bail!(
                    "the private network is on, but its helper is not running. Try: llmrc network on"
                );
            }
            if busy {
                bail!(BUSY);
            }
            if e.kind() == ErrorKind::PermissionDenied {
                bail!("the private network on this computer is switched on for another user");
            }
            return Err(e).context("cannot reach the network helper");
        }
    };
    let (from, to) = split(line);
    let (mut from, mut to) = (channel::In::new(from), channel::Out::new(to));
    let answer = tokio::time::timeout(Duration::from_secs(30), async {
        // If this fails, it has already said why.
        let sent = to.send(&channel::wish(ip)).await;
        match from.next().await? {
            Some(a) => Ok(a),
            None => {
                sent?;
                bail!("the network helper stopped")
            }
        }
    });
    let why = answer
        .await
        .context("the network helper does not answer")??;
    if !why.is_empty() {
        bail!("{}", String::from_utf8_lossy(&why));
    }
    Ok(Some((Reader(from), Writer(to))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_private_range() {
        for (ip, ok) in [
            ([198, 18, 0, 0], false),
            ([198, 18, 0, 1], true),
            ([198, 18, 255, 255], true),
            ([198, 19, 0, 0], true),
            ([198, 19, 255, 254], true),
            ([198, 19, 255, 255], false),
            ([198, 20, 0, 1], false),
            ([198, 17, 255, 255], false),
            ([127, 0, 0, 1], false),
        ] {
            assert_eq!(valid(ip.into()), ok, "{ip:?}");
        }
    }
}
