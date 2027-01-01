//! Finding the other computer and proving who we are to it.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey,
    endpoint::{
        BindError, BindOpts, Connection, PortmapperConfig, QuicTransportConfig,
        QuicTransportConfigBuilder, RecvStream, SendStream, ServerConfig, VarInt, presets,
    },
};
use tokio::task::JoinHandle;

use crate::{
    config::{self, Known},
    group::{self, Group},
    links,
    pass::{self, Hub},
    proto::*,
};

/// A steady port lets the other side reconnect straight to the last address.
const HOST_PORT: u16 = 47850;

pub fn check_relay(r: &str) -> Result<()> {
    match r {
        // A pairing code has room for this much.
        r if r.len() > 255 => bail!("that relay address is too long"),
        "default" | "none" => Ok(()),
        // One in a code is from somebody else, and is shown as part of a command.
        r if !r
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]%".contains(&b)) =>
        {
            bail!("that relay address has characters that do not belong in one")
        }
        url if url.starts_with("https://") || url.starts_with("http://") => {
            url.parse::<RelayUrl>()
                .context("that is not a valid relay address")?;
            Ok(())
        }
        _ => bail!("the relay must be `default`, `none` or an https:// or http:// address"),
    }
}

fn transport() -> Result<QuicTransportConfigBuilder> {
    Ok(QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(4))
        .max_idle_timeout(Some(Duration::from_secs(15).try_into()?))
        .datagram_receive_buffer_size(Some(4 << 20))
        .datagram_send_buffer_size(4 << 20))
}

/// For callers until we know who they are: room for a login and no more.
pub fn for_strangers(ep: &Endpoint) -> Result<Arc<ServerConfig>> {
    let small = transport()?
        .receive_window((64u32 << 10).into())
        .max_concurrent_bidi_streams(1u32.into())
        .max_concurrent_uni_streams(1u32.into());
    let config = ep.create_server_config_builder(accepts());
    Ok(Arc::new(config.set_transport_config(small.build()).build()))
}

/// Now we do. `strong`: it may do more here than look.
pub fn let_in(conn: &Connection, strong: bool) {
    // The first is what QUIC allows when nothing is set.
    let (window, streams) = match strong {
        true => (VarInt::MAX, 100u32),
        false => ((2u32 << 20).into(), 16),
    };
    conn.set_receive_window(window);
    conn.set_max_concurrent_bi_streams(streams.into());
}

fn accepts() -> Vec<Vec<u8>> {
    vec![ALPN.to_vec(), LINK.to_vec(), WHERE.to_vec()]
}

async fn endpoint(
    key: SecretKey,
    relay: &str,
    host: bool,
    hub: Option<Arc<Hub>>,
) -> Result<Endpoint> {
    let build = |port: u16| -> Result<_> {
        let b = match relay {
            "default" => Endpoint::builder(presets::N0),
            "none" => Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled),
            url => Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::custom([url.parse::<RelayUrl>()?])),
        };
        let mut b = b
            .secret_key(key.clone())
            .transport_config(transport()?.build())
            .proxy_from_env()
            // iroh only asks the router for a way in when it has a relay, so
            // the host does that itself.
            .portmapper_config(PortmapperConfig::Disabled);
        if let Some(hub) = &hub {
            b = b
                .add_custom_transport(Arc::new(pass::Transport(hub.clone())))
                .path_selector(Arc::new(pass::Prefer));
        }
        if host {
            b = b
                .alpns(accepts())
                .bind_addr(SocketAddr::from(([0, 0, 0, 0], port)))?
                .bind_addr_with_opts(
                    SocketAddr::from(([0u16; 8], port)),
                    BindOpts::default().set_is_required(false),
                )?;
        }
        Ok(b)
    };
    if !host {
        return Ok(build(0)?.bind().await?);
    }
    // Keep the port from last time if possible: devices added with
    // `relay none` have no other way to find this computer.
    let usual = config::port()?.unwrap_or(HOST_PORT);
    let mut ports = vec![usual, HOST_PORT];
    ports.dedup();
    for port in ports {
        match build(port)?.bind().await {
            Ok(ep) => return Ok(ep),
            Err(BindError::Sockets { source, .. }) if port_taken(&source) => {
                eprintln!("note: port {port} cannot be used: {source}");
            }
            Err(e) => return Err(e.into()),
        }
    }
    eprintln!("note: using another port. With `relay none`, devices added earlier need a new code");
    Ok(build(0)?.bind().await?)
}

/// Windows says "permission denied" for ports it has set aside.
fn port_taken(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    e.kind() == AddrInUse || (cfg!(windows) && e.kind() == PermissionDenied)
}

pub async fn host_endpoint(relay: &str) -> Result<(Endpoint, Arc<Hub>)> {
    let hub = Hub::new();
    let ep = endpoint(config::key("host")?, relay, true, Some(hub.clone())).await?;
    let port = ep
        .bound_sockets()
        .iter()
        .find(|a| a.is_ipv4())
        .map_or(HOST_PORT, |a| a.port());
    config::set_port(port)?;
    Ok((ep, hub))
}

/// This computer's address on its own network, for codes used without a relay.
pub fn own_addresses() -> Result<Vec<SocketAddr>> {
    let known = group::own()?.addrs;
    if !known.is_empty() && crate::host::running()? {
        // The likeliest few, to keep the code short.
        return Ok(known.into_iter().take(5).collect());
    }
    let ip = own_ip().unwrap_or(std::net::Ipv4Addr::LOCALHOST.into());
    let port = config::port()?.unwrap_or(HOST_PORT);
    Ok(vec![SocketAddr::new(ip, port)])
}

/// This computer's address on its own network, if it is on one.
pub fn own_ip() -> Option<IpAddr> {
    // Asking for a route picks the right network card. Nothing is sent.
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip())
}

/// Addresses on networks that exist only inside this computer, for containers
/// and virtual machines. Nobody else can reach them.
#[cfg(unix)]
pub fn inner_addresses() -> Vec<IpAddr> {
    let mut out = vec![];
    let mut all = std::ptr::null_mut();
    // SAFETY: on success `all` is a list that stays valid until it is freed
    // below. Each address is only read as the kind that it says it is.
    unsafe {
        if libc::getifaddrs(&mut all) != 0 {
            return out;
        }
        let mut next = all;
        while let Some(card) = next.as_ref() {
            next = card.ifa_next;
            let name = std::ffi::CStr::from_ptr(card.ifa_name).to_string_lossy();
            if card.ifa_addr.is_null() || !is_inner(&name) {
                continue;
            }
            match i32::from((*card.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let a = card.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                    let ip = u32::from_be(a.sin_addr.s_addr);
                    out.push(std::net::Ipv4Addr::from_bits(ip).into());
                }
                libc::AF_INET6 => {
                    let a = card.ifa_addr.cast::<libc::sockaddr_in6>().read_unaligned();
                    out.push(std::net::Ipv6Addr::from(a.sin6_addr.s6_addr).into());
                }
                _ => {}
            }
        }
        libc::freeifaddrs(all);
    }
    out
}

/// Windows gives these cards names in the user's language. There `own_ip` alone
/// puts the real network first.
#[cfg(windows)]
pub fn inner_addresses() -> Vec<IpAddr> {
    vec![]
}

/// By the names that Docker, Podman, Kubernetes, LXC, libvirt, VMware,
/// VirtualBox and macOS give their cards.
#[cfg(unix)]
fn is_inner(card: &str) -> bool {
    const STARTS: [&str; 13] = [
        "docker", "veth", "podman", "cni", "flannel", "cali", "lxc", "lxd", "virbr", "vnet",
        "vmnet", "vboxnet", "bridge1",
    ];
    // Docker's own networks. A plain `br-lan` is a real one.
    let docker = |id: &str| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit());
    STARTS.iter().any(|s| card.starts_with(s)) || card.strip_prefix("br-").is_some_and(docker)
}

pub fn binding(conn: &Connection) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, b"llmrc-auth-v1", b"")
        .map_err(|_| anyhow::anyhow!("could not bind the login to this connection"))?;
    Ok(out)
}

/// A live, logged-in link. Closing the endpoint tidily matters, so call
/// `close` when done.
pub struct Link {
    pub ep: Endpoint,
    pub conn: Connection,
    pub welcome: Welcome,
    /// Other computers of the group that may pass packets on for us.
    by: Vec<JoinHandle<()>>,
}

/// Where to look for a computer.
struct Target<'a> {
    id: EndpointId,
    relay: &'a str,
    addrs: &'a [SocketAddr],
}

/// How many computers to ask at once to pass packets on, when this one keeps
/// no links of its own.
const MAX_BY: usize = 4;

impl Link {
    /// Each run uses a throwaway network identity, so many commands can talk
    /// to the same host at once. The lasting device key signs the login.
    async fn open(
        to: Target<'_>,
        by: Vec<Known>,
        ticket: Option<(&Ticket, Option<Join>)>,
    ) -> Result<Link> {
        let hub = Hub::new();
        let ep = endpoint(SecretKey::generate(), to.relay, false, Some(hub.clone())).await?;
        let mut target = EndpointAddr::new(to.id);
        for a in to.addrs {
            target = target.with_ip_addr(*a);
        }
        let mut helpers = vec![];
        for h in by {
            let Ok(id) = h.id.parse::<EndpointId>() else {
                continue;
            };
            target = target.with_addrs([pass::addr(&id, &to.id)]);
            helpers.push(tokio::spawn(ask_to_pass_on(id, h, hub.clone())));
        }
        if !helpers.is_empty() {
            // Usually this computer's own links, ready in a moment. If not,
            // the first try goes out without them.
            let ready = async {
                while hub.linked().is_empty() {
                    tokio::time::sleep(Duration::from_millis(3)).await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(250), ready).await;
        }
        match Self::login(&ep, target, to.relay, ticket).await {
            Ok((conn, welcome)) => Ok(Link {
                ep,
                conn,
                welcome,
                by: helpers,
            }),
            Err(e) => {
                helpers.iter().for_each(JoinHandle::abort);
                ep.close().await;
                Err(e)
            }
        }
    }

    async fn login(
        ep: &Endpoint,
        mut to: EndpointAddr,
        relay: &str,
        ticket: Option<(&Ticket, Option<Join>)>,
    ) -> Result<(Connection, Welcome)> {
        let id = to.id;
        if relay != "default" && relay != "none" {
            to = to.with_relay_url(relay.parse()?);
        }
        // A computer that has only just started cannot be looked up yet, so
        // keep asking for a while; longest when adding it.
        let patience = Duration::from_secs(if ticket.is_some() { 30 } else { 12 });
        let mut why = None;
        let dial = async {
            loop {
                match ep.connect(to.clone(), ALPN).await {
                    Ok(c) => return c,
                    Err(e) => why = Some(anyhow::Error::from(e)),
                }
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        };
        let Ok(conn) = tokio::time::timeout(patience, dial).await else {
            let why = why.map(|e| format!(" ({e:#})")).unwrap_or_default();
            return Err(fail(
                "UNREACHABLE",
                format!("no answer from that computer{why}. Is it on, online and running llmrc?"),
            ));
        };
        let msg = auth_message(&id, &ep.id(), &binding(&conn)?);
        let device = config::key("device")?;
        let hex = |s: iroh::Signature| data_encoding::HEXLOWER.encode(&s.to_bytes());
        let (code, join) = ticket.unzip();
        let hello = Hello {
            device: device.public().to_string(),
            name: config::computer_name(),
            sig: hex(device.sign(&msg)),
            pair_sig: code.map(|t| hex(t.key().sign(&msg))),
            join: join.flatten(),
        };
        let login = async {
            let (mut s, mut r) = conn.open_bi().await?;
            write_json(&mut s, &hello).await?;
            s.finish()?;
            read_json::<Reply<Welcome>>(&mut r, 64 * 1024).await
        };
        let welcome = tokio::time::timeout(Duration::from_secs(15), login)
            .await
            .map_err(|_| {
                fail(
                    "UNREACHABLE",
                    "that computer stopped answering during login",
                )
            })???;
        Ok((conn, welcome))
    }

    pub async fn to(name: &str) -> Result<Link> {
        let hosts = config::hosts()?;
        let Some(h) = hosts.get(name) else {
            let names: Vec<_> = hosts.keys().map(String::as_str).collect();
            let known = if names.is_empty() {
                "none yet; run `llmrc add <code>` first".into()
            } else {
                names.join(", ")
            };
            return Err(fail(
                "UNKNOWN_HOST",
                format!("no computer called {name:?}. Known: {known}"),
            ));
        };
        let group = group::load()?;
        if group.was_removed(&config::key("host")?.public().to_string()) {
            return Err(group::removed_before());
        }
        let own = config::relay()?;
        let in_group = group.note(&h.id).is_some();
        let relay = if h.relay == config::GROUP_RELAY {
            &own
        } else {
            &h.relay
        };
        let to = Target {
            id: h.id.parse()?,
            relay,
            addrs: &h.addrs,
        };
        let sharing = own_host()?;
        let alone = in_group && sharing.is_none();
        let by = match sharing {
            _ if !in_group => vec![],
            Some(own) => vec![own],
            None => helpers(&group, &h.id)?,
        };
        let link = Self::open(to, by, None).await?;
        // While this computer shares itself, its links bring the news. If not,
        // now is the time. The command matters more, so a failure can wait.
        if alone && link.welcome.group.is_some_and(|d| d != group.digest()) {
            let _ = tokio::time::timeout(Duration::from_secs(5), link.swap_news()).await;
        }
        // For a computer in the group, its own note is better informed.
        if !in_group && link.welcome.addrs != h.addrs {
            config::set_addresses(name, &h.id, &link.welcome.addrs)?;
        }
        Ok(link)
    }

    pub async fn pair(t: &Ticket, join: Option<Join>) -> Result<Link> {
        let to = Target {
            id: t.host,
            relay: &t.relay,
            addrs: &t.addrs,
        };
        Self::open(to, vec![], Some((t, join))).await
    }

    /// Tell the other computer what we know about the group, and learn what it
    /// knows.
    pub async fn swap_news(&self) -> Result<()> {
        self.tell(group::load()?.news()).await
    }

    pub async fn tell(&self, news: group::News) -> Result<()> {
        let me = config::key("host")?.public().to_string();
        let (_s, mut r) = self.request(&Req::News(news)).await?;
        let theirs = read_json::<Reply<group::News>>(&mut r, MAX_NEWS).await??;
        group::learn(&me, &self.conn.remote_id().to_string(), theirs)?;
        Ok(())
    }

    pub async fn request(&self, req: &Req) -> Result<(SendStream, RecvStream)> {
        let (mut s, r) = self.conn.open_bi().await?;
        write_json(&mut s, req).await?;
        Ok((s, r))
    }

    pub fn route(&self) -> String {
        links::route(&self.conn)
    }

    /// Say goodbye, but do not wait long for a receipt: if the goodbye is
    /// lost, the other side notices the silence by itself.
    pub async fn close(&self) {
        let trip = self
            .conn
            .paths()
            .iter()
            .map(|p| p.rtt())
            .max()
            .unwrap_or_default();
        self.conn.close(0u32.into(), b"done");
        let wait = Duration::from_millis(50) + trip.min(Duration::from_millis(500));
        let _ = tokio::time::timeout(wait, self.ep.close()).await;
        self.by.iter().for_each(JoinHandle::abort);
    }
}

/// Whose help to ask when this computer keeps no links of its own.
fn helpers(group: &Group, target: &str) -> Result<Vec<Known>> {
    let me = config::key("host")?.public().to_string();
    let relay = config::relay()?;
    let others = group.others(&me).filter(|n| n.id != target);
    let mut able: Vec<_> = others.filter(|n| !n.addrs.is_empty()).collect();
    // The ones heard from last are the likeliest to be on.
    able.sort_by_key(|n| std::cmp::Reverse(n.n));
    let known = |n: &group::Note| Known {
        id: n.id.clone(),
        relay: relay.clone(),
        addrs: n.addrs.clone(),
        os: String::new(),
    };
    Ok(able.into_iter().take(MAX_BY).map(known).collect())
}

/// This computer's own shared side, if it is running.
pub fn own_host() -> Result<Option<Known>> {
    if !crate::host::running()? || config::stopped()? {
        return Ok(None);
    }
    let port = config::port()?.unwrap_or(HOST_PORT);
    Ok(Some(Known {
        id: config::key("host")?.public().to_string(),
        relay: "none".into(),
        addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))],
        os: String::new(),
    }))
}

/// A plain login, without help from others.
pub async fn login_to(id: EndpointId, h: &Known) -> Result<(Endpoint, Connection, Welcome)> {
    let ep = endpoint(SecretKey::generate(), &h.relay, false, None).await?;
    let mut to = EndpointAddr::new(id);
    for a in &h.addrs {
        to = to.with_ip_addr(*a);
    }
    match Link::login(&ep, to, &h.relay, None).await {
        Ok((conn, welcome)) => Ok((ep, conn, welcome)),
        Err(e) => {
            ep.close().await;
            Err(e)
        }
    }
}

/// Runs until the command is done. Failing is normal: the computer may be off.
async fn ask_to_pass_on(id: EndpointId, h: Known, hub: Arc<Hub>) {
    let work = async {
        let (_ep, conn, _) = login_to(id, &h).await?;
        let (mut s, mut r) = conn.open_bi().await?;
        write_json(&mut s, &Req::Pass).await?;
        read_json::<Reply<()>>(&mut r, 64 * 1024).await??;
        let (line, _) = hub.add_link(id, conn, true);
        while let Ok(m) = line.conn.read_datagram().await {
            hub.take(&line, false, m);
        }
        hub.drop_link(&id, &line);
        anyhow::Ok(())
    };
    let _ = work.await;
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_relay_address_holds_nothing_but_an_address() {
        for good in [
            "none",
            "default",
            "https://r.example.org./",
            "http://[::1]:3340",
        ] {
            assert!(check_relay(good).is_ok(), "{good}");
        }
        for bad in [
            "ftp://x",
            "https://",
            "https://x/\x1b[2J",
            "https://x/;reboot",
            "https://x/ y",
            "https://x/$(reboot)",
        ] {
            assert!(check_relay(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn cards_of_containers_are_known_by_name() {
        for inner in ["docker0", "br-bfdd21927ad1", "virbr0", "bridge100"] {
            assert!(is_inner(inner), "{inner}");
        }
        for real in [
            "eth0",
            "wlan0",
            "br-lan",
            "vmbr0",
            "en0",
            "bridge0",
            "tailscale0",
        ] {
            assert!(!is_inner(real), "{real}");
        }
        inner_addresses(); // must not crash, whatever this computer has
    }
}
