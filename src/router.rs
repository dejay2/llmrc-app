//! Asks the router to let others in, so that nobody has to open a port by hand.
//! Many home routers allow this (UPnP, NAT-PMP or PCP). If not, nothing breaks.

use std::{
    net::SocketAddr,
    num::NonZeroU16,
    time::{Duration, Instant},
};

use tokio::sync::watch;

/// How long to wait before asking a router that said no again.
const AGAIN: Duration = Duration::from_secs(120);

#[derive(Default, Clone, Copy, PartialEq)]
pub struct WayIn {
    pub addr: Option<SocketAddr>,
    /// The router has not answered yet.
    pub asking: bool,
}

/// Runs for as long as somebody listens. Yields the way in, once there is one.
pub fn way_in(port: u16) -> watch::Receiver<WayIn> {
    let (tx, rx) = watch::channel(WayIn {
        addr: None,
        asking: port != 0,
    });
    if let Some(port) = NonZeroU16::new(port) {
        tokio::spawn(async move {
            tokio::select! {
                _ = keep_asking(port, &tx) => {}
                _ = tx.closed() => {}
            }
        });
    }
    rx
}

async fn keep_asking(port: NonZeroU16, tx: &watch::Sender<WayIn>) {
    loop {
        // On another network there is another router: start afresh.
        let here = crate::net::own_ip();
        let router = portmapper::Client::default();
        router.update_local_port(port);
        let found = router.watch_external_address();
        let mut asked: Option<Instant> = None;
        let mut hopeless = here.is_none();
        while crate::net::own_ip() == here {
            let addr = found.borrow().map(SocketAddr::V4);
            // One that offers something has a few seconds to do it.
            let slow = asked.is_some_and(|t| t.elapsed() > Duration::from_secs(4));
            let now = WayIn {
                addr,
                asking: addr.is_none() && !hopeless && !slow && tx.borrow().asking,
            };
            tx.send_if_modified(|old| std::mem::replace(old, now) != now);
            if addr.is_none() && asked.is_none_or(|t| t.elapsed() > AGAIN) && here.is_some() {
                // It only asks for what it has seen the router offer.
                let offers = router.probe().await;
                hopeless = !matches!(offers, Ok(Ok(o)) if o.upnp || o.pcp || o.nat_pmp);
                router.procure_mapping();
                asked = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        tx.send_modify(|w| w.addr = None);
    }
}
