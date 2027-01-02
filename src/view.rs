//! The live desktop, shown in a page: in our own window on Windows, and elsewhere in
//! the web browser of the person watching.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Result, bail};
use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;

use crate::{client, door::Door, net::Link, proto::*};

const PAGE: &str = include_str!("viewer.html");

pub async fn run(host: &str, max_width: u32, fps: u32, open: bool) -> Result<()> {
    let view = View::open(host, max_width, fps, open).await?;
    println!("{host} desktop: {}", view.door.url());
    println!("Open it on this computer. Press Ctrl+C to stop.");
    if open {
        match view.start() {
            Ok(()) => println!("If no desktop shows, paste that address into a browser."),
            Err(e) => {
                println!("No browser could be started ({e:#}), so paste that address into one.")
            }
        }
    }
    let tidy = async {
        // By then the browser has read it, or never will.
        tokio::time::sleep(Duration::from_secs(60)).await;
        view.door.tidy();
        std::future::pending::<()>().await
    };
    let done = tokio::select! {
        r = view.serve() => r,
        _ = tidy => Ok(()),
        _ = tokio::signal::ctrl_c() => {
            view.link.close().await;
            Ok(())
        }
    };
    view.door.tidy();
    done
}

/// From the llmrc window, where there is no Ctrl+C: ends by itself once the
/// page has been closed for a while.
pub async fn until_closed(view: View) -> Result<()> {
    let unwatched = async {
        let mut quiet = 0;
        // Long for a browser that still has to start, short for a reload.
        while quiet < if view.seen.ever.load(Relaxed) { 10 } else { 60 } {
            tokio::time::sleep(Duration::from_secs(1)).await;
            quiet = if view.seen.now.load(Relaxed) == 0 {
                quiet + 1
            } else {
                0
            };
        }
    };
    tokio::select! {
        r = view.serve() => r,
        _ = unwatched => {
            view.link.close().await;
            Ok(())
        }
    }
}

pub struct View {
    door: Arc<Door>,
    listener: TcpListener,
    link: Arc<Link>,
    name: String,
    max_width: u32,
    fps: u32,
    seen: Arc<Seen>,
}

#[derive(Default)]
struct Seen {
    /// Pages open now.
    now: AtomicUsize,
    /// There was one at some time, however short.
    ever: AtomicBool,
}

/// One page, for as long as this exists.
struct Watcher(Arc<Seen>);

impl Watcher {
    fn new(seen: &Arc<Seen>) -> Self {
        seen.now.fetch_add(1, Relaxed);
        seen.ever.store(true, Relaxed);
        Self(seen.clone())
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.0.now.fetch_sub(1, Relaxed);
    }
}

impl View {
    /// In a window of its own where we have one, or else in the browser.
    fn start(&self) -> Result<()> {
        #[cfg(windows)]
        if crate::app::show_screen(&self.door.first_url(), &self.name)? {
            return Ok(());
        }
        self.door.open_browser()
    }

    /// What the llmrc window should open, unless that is done already. `app`: our
    /// own program shows that window, and opens another.
    pub fn show(&self, app: bool) -> Result<Option<String>> {
        #[cfg(windows)]
        if app {
            crate::app::tell(&format!("screen {} {}", self.door.first_url(), self.name));
            return Ok(None);
        }
        let _ = app;
        if cfg!(windows) {
            return self.start().map(|()| None);
        }
        // That window has let its owner in, so it can pass on the address
        // unseen by others.
        Ok(Some(self.door.first_url()))
    }

    /// `started`: a browser will be started for it.
    pub async fn open(host: &str, max_width: u32, fps: u32, started: bool) -> Result<View> {
        // Fail here, with a clear message, rather than inside the browser.
        let link = Link::to(host).await?;
        if !link.welcome.scopes.contains(&Scope::View) {
            link.close().await;
            return Err(fail(
                "NOT_ALLOWED",
                "this device was not given the View permission",
            ));
        }
        let (door, listener) = Door::open(started).await?;
        Ok(View {
            door: Arc::new(door),
            listener,
            link: Arc::new(link),
            name: host.to_string(),
            max_width,
            fps,
            seen: Arc::default(),
        })
    }

    async fn serve(&self) -> Result<()> {
        loop {
            let (tcp, _) = tokio::select! {
                c = self.listener.accept() => c?,
                e = self.door.forced("Try again with --no-open and paste the address yourself") => {
                    self.link.close().await;
                    return Err(e);
                }
                _ = self.link.conn.closed() => return Err(fail("LINK_LOST", format!("the link to {} closed", self.name))),
            };
            let (door, link, name) = (self.door.clone(), self.link.clone(), self.name.clone());
            let (max_width, fps, all) = (self.max_width, self.fps, self.seen.clone());
            tokio::spawn(async move {
                if let Err(e) = visitor(tcp, &door, &link, &name, max_width, fps, &all).await {
                    eprintln!("viewer: {}", told(&e));
                }
            });
        }
    }
}

async fn visitor(
    tcp: TcpStream,
    door: &Door,
    link: &Link,
    name: &str,
    max_width: u32,
    fps: u32,
    all: &Arc<Seen>,
) -> Result<()> {
    let page = PAGE.replace("{{HOST}}", name);
    let Some(mut ws) = door.enter(tcp, &page).await? else {
        return Ok(());
    };
    let _watching = Watcher::new(all);
    let (mut s, mut r) = link.request(&Req::View { max_width, fps }).await?;
    if let Err(e) = client::answer::<()>(&mut r).await {
        ws.send(Message::text(Fail::from_error(e).to_string()))
            .await?;
        return Ok(ws.close(None).await?);
    }
    let can_control = link.welcome.scopes.contains(&Scope::Control);
    ws.send(Message::text(if can_control {
        "ready control"
    } else {
        "ready"
    }))
    .await?;
    let (mut out, mut inn) = ws.split();
    let show = async {
        while let Some(f) = read_frame(&mut r, MAX_FRAME).await? {
            if f.first() == Some(&b'v') {
                out.send(Message::binary(f)).await?;
            } else {
                let Ok(Err(e)) = serde_json::from_slice::<Reply<()>>(&f) else {
                    bail!("unexpected message");
                };
                out.send(Message::text(e.to_string())).await?;
            }
        }
        anyhow::Ok(())
    };
    let steer = async {
        // An error here only means the tab was closed.
        while let Some(Ok(m)) = inn.next().await {
            match m {
                Message::Binary(b) => write_frame(&mut s, &[&b]).await?,
                Message::Close(_) => break,
                _ => {}
            }
        }
        anyhow::Ok(())
    };
    tokio::select! { x = show => x, x = steer => x }
}
