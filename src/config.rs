//! Everything kept on disk: keys, paired devices, known hosts.
//!
//! The files double as the way the command line talks to a running host:
//! `llmrc pair`, `revoke` and `stop` edit them and the host notices.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use iroh::SecretKey;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::proto::Scope;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn user_home() -> Result<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .map(PathBuf::from)
        .with_context(|| format!("{var} is not set"))
}

/// The folder holding our state. Created private to the current user.
pub fn dir() -> Result<PathBuf> {
    let dir = if let Some(d) = std::env::var_os("LLMRC_HOME") {
        PathBuf::from(d)
    } else if cfg!(windows) {
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?)
            .join("llmrc")
    } else {
        user_home()?.join(".llmrc")
    };
    create_private_dir(&dir)?;
    Ok(dir)
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
            anyhow::bail!(
                "{} can be read by other users. Run: chmod 700 {}",
                dir.display(),
                dir.display()
            );
        }
    }
    Ok(())
}

pub fn private_file(path: &Path, append: bool) -> Result<File> {
    let mut o = OpenOptions::new();
    o.create(true);
    if append {
        // Windows cannot lock a file that is open for appending only.
        o.read(true).append(true);
    } else {
        o.write(true).truncate(true);
    }
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
        .with_context(|| format!("cannot write {}", path.display()))
}

/// Write to a side file, then swap it in, so a crash never leaves half a file.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = private_file(&tmp, false)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))
}

/// Windows refuses to read a file while another program, such as a virus
/// scanner, holds it. Callers must take a failure for the worst, which would cut
/// everybody off for a moment's trouble. So try for half a second, and
/// take anew what others may wait for, with `hold`, each time.
fn read<L>(path: &Path, hold: impl Fn() -> Result<L>) -> Result<(L, std::io::Result<Vec<u8>>)> {
    let mut tries = 0;
    loop {
        let held = hold()?;
        match fs::read(path) {
            Err(e) if in_use(&e) && tries < 10 => tries += 1,
            done => return Ok((held, done)),
        }
        drop(held);
        nap();
    }
}

/// Passes by itself. All other failures stay until somebody mends them.
fn in_use(e: &std::io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION
    cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33))
}

/// Let others use this thread's turn meanwhile.
fn nap() {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let sleep = || std::thread::sleep(Duration::from_millis(50));
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(sleep),
        _ => sleep(),
    }
}

pub fn load<T: DeserializeOwned + Default>(name: &str) -> Result<T> {
    let path = dir()?.join(name);
    parse(&path, read(&path, || Ok(()))?.1)
}

fn parse<T: DeserializeOwned + Default>(path: &Path, got: std::io::Result<Vec<u8>>) -> Result<T> {
    match got {
        Ok(b) => serde_json::from_slice(&b)
            .with_context(|| format!("{} is damaged; fix or delete it", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn save<T: Serialize>(name: &str, value: &T) -> Result<()> {
    write_private(&dir()?.join(name), &serde_json::to_vec_pretty(value)?)
}

/// Read, change and write a file while no other llmrc process can.
pub fn update<T, R>(name: &str, f: impl FnOnce(&mut T) -> Result<R>) -> Result<R>
where
    T: DeserializeOwned + Default + Serialize,
{
    let path = dir()?.join(name);
    let (_lock, got) = read(&path, || {
        let lock = private_file(&dir()?.join("state.lock"), true)?;
        lock.lock()?;
        Ok(lock)
    })?;
    let mut value = parse(&path, got)?;
    let out = f(&mut value)?;
    save(name, &value)?;
    Ok(out)
}

pub fn delete(names: &[&str]) -> Result<()> {
    let lock = private_file(&dir()?.join("state.lock"), true)?;
    lock.lock()?;
    for name in names {
        match fs::remove_file(dir()?.join(name)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("cannot delete {name}"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Ask another llmrc on this computer to end, by way of a file it looks for,
/// and wait for it. Returns whether it did.
pub async fn ask_to_end(file: &str, ended: impl Fn() -> Result<bool>) -> Result<bool> {
    let limit = std::time::Instant::now() + Duration::from_secs(20);
    let done = loop {
        if ended()? {
            break true;
        }
        if std::time::Instant::now() > limit {
            break false;
        }
        // Each time, as one that is just starting clears it away.
        private_file(&dir()?.join(file), false)?;
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    delete(&[file])?;
    Ok(done)
}

/// Returns when somebody asked for it with `ask_to_end`.
pub async fn asked_to_end(file: &str) {
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if dir().is_ok_and(|d| d.join(file).exists()) {
            return;
        }
    }
}

/// `host` identifies this computer to others; `device` proves who is calling.
pub fn key(name: &str) -> Result<SecretKey> {
    let lock = private_file(&dir()?.join("state.lock"), true)?;
    lock.lock()?;
    let path = dir()?.join(format!("{name}.key"));
    match fs::read_to_string(&path) {
        Ok(s) => {
            let raw = data_encoding::HEXLOWER
                .decode(s.trim().as_bytes())
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .with_context(|| format!("{} is damaged", path.display()))?;
            Ok(SecretKey::from_bytes(&raw))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let k = SecretKey::generate();
            write_private(
                &path,
                data_encoding::HEXLOWER.encode(&k.to_bytes()).as_bytes(),
            )?;
            Ok(k)
        }
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

// ---- settings ----

#[derive(Serialize, Deserialize, Default)]
pub struct Settings {
    /// "none" (only the owner's computers), "default" (iroh's free public
    /// relays) or a relay URL.
    #[serde(default)]
    pub relay: Option<String>,
    /// Do not ask the router to let other computers in.
    #[serde(default)]
    pub router_off: bool,
}

pub fn router_off() -> Result<bool> {
    Ok(load::<Settings>("settings.json")?.router_off)
}

pub fn set_router_off(off: bool) -> Result<()> {
    update("settings.json", |s: &mut Settings| {
        s.router_off = off;
        Ok(())
    })
}

/// The port the host really got, for codes that must carry an address.
pub fn port() -> Result<Option<u16>> {
    load("port.json")
}

pub fn set_port(p: u16) -> Result<()> {
    update("port.json", |cur: &mut Option<u16>| {
        *cur = Some(p);
        Ok(())
    })
}

pub fn relay() -> Result<String> {
    Ok(load::<Settings>("settings.json")?
        .relay
        .unwrap_or_else(|| "none".into()))
}

pub fn set_relay(r: &str) -> Result<()> {
    crate::net::check_relay(r)?;
    update("settings.json", |s: &mut Settings| {
        s.relay = Some(r.into());
        Ok(())
    })
}

// ---- host side: devices allowed in ----

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Peer {
    pub name: String,
    pub scopes: Vec<Scope>,
    pub added: u64,
}

pub type Peers = BTreeMap<String, Peer>;

pub fn peers() -> Result<Peers> {
    load("peers.json")
}

/// Let a computer of the group control this one.
pub fn allow(device: &str, peer: Peer) -> Result<()> {
    update("peers.json", |p: &mut Peers| {
        p.insert(device.into(), peer);
        Ok(())
    })
}

pub fn revoke_device(device: &str) -> Result<()> {
    update("peers.json", |p: &mut Peers| {
        p.remove(device);
        Ok(())
    })
}

/// Writes only if one of them is allowed in.
pub fn revoke_devices(devices: &[String]) -> Result<()> {
    if devices.is_empty() {
        return Ok(());
    }
    let peers = peers()?;
    for d in devices.iter().filter(|d| peers.contains_key(*d)) {
        revoke_device(d)?;
    }
    Ok(())
}

/// The pairing code printed last.
///
/// Only the public half of the code's key is stored, so reading this file does
/// not reveal the code.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Pending {
    /// None once it was used.
    pub check: Option<String>,
    /// What `check` was until then.
    #[serde(default)]
    pub used: Option<String>,
    pub expires: u64,
    pub scopes: Vec<Scope>,
    /// For somebody else's computer, which does not join the group.
    #[serde(default)]
    pub guest: bool,
}

pub fn pending() -> Result<Pending> {
    load("pairing.json")
}

pub fn set_pending(p: &Pending) -> Result<()> {
    update("pairing.json", |cur: &mut Pending| {
        *cur = p.clone();
        Ok(())
    })
}

impl Pending {
    /// Use the code up, if it is `valid`. Returns what it allowed.
    fn redeem(
        &mut self,
        now: u64,
        valid: impl FnOnce(&Pending) -> Result<bool>,
    ) -> Result<Option<Pending>> {
        if self.expires <= now || !valid(self)? {
            return Ok(None);
        }
        let left = Pending {
            used: self.check.clone(),
            ..Pending::default()
        };
        Ok(Some(std::mem::replace(self, left)))
    }
}

/// Swap an unused code for a place on the allow-list. Works once: the code is
/// wiped under the same lock that checked it. Also returns whether it was for a
/// guest, as another code may take its place at any moment.
pub fn redeem(
    device: &str,
    name: &str,
    valid: impl Fn(&Pending) -> Result<bool>,
) -> Result<Option<(Peer, bool)>> {
    // Anybody can send a wrong code. That must not write anything, nor wait for
    // or hold up others who use the files.
    if pending()?.redeem(now(), &valid)?.is_none() {
        return Ok(None);
    }
    let granted = update("pairing.json", |p: &mut Pending| p.redeem(now(), valid))?;
    let Some(Pending { scopes, guest, .. }) = granted else {
        return Ok(None);
    };
    let peer = Peer {
        name: name.into(),
        scopes,
        added: now(),
    };
    update("peers.json", |all: &mut Peers| {
        all.insert(device.into(), peer.clone());
        Ok(())
    })?;
    Ok(Some((peer, guest)))
}

pub fn stopped() -> Result<bool> {
    Ok(dir()?.join("stopped").exists())
}

pub fn set_stopped(on: bool) -> Result<()> {
    let p = dir()?.join("stopped");
    if on {
        write_private(&p, b"")?;
    } else if p.exists() {
        fs::remove_file(p)?;
    }
    Ok(())
}

// ---- controlling side: computers we can reach ----

#[derive(Serialize, Deserialize, Clone)]
pub struct Known {
    pub id: String,
    pub relay: String,
    /// Last addresses that worked. Only hints, to connect faster.
    #[serde(default)]
    pub addrs: Vec<std::net::SocketAddr>,
    #[serde(default)]
    pub os: String,
}

pub type Hosts = BTreeMap<String, Known>;

/// Stands for "whatever `llmrc relay` says on this computer".
pub const GROUP_RELAY: &str = "group";

/// What the computer with this key is called here.
pub fn name_here<'a>(hosts: &'a Hosts, id: &str) -> Option<&'a str> {
    let mut all = hosts.iter();
    all.find(|(_, h)| h.id == id).map(|(name, _)| name.as_str())
}

/// Never the name of a different computer that happens to be called the same.
pub fn free_name(hosts: &Hosts, wanted: &str, id: &str) -> String {
    let free = |n: &String| hosts.get(n).is_none_or(|h| h.id == id);
    let mut name = wanted.to_string();
    let mut n = 1;
    while !free(&name) {
        n += 1;
        name = format!("{wanted}-{n}");
    }
    name
}

/// Older versions could list one computer under two names. Only the first of
/// them was told of new addresses, so that one stays.
fn once_each(mut all: Hosts) -> Hosts {
    let mut seen = std::collections::BTreeSet::new();
    all.retain(|_, h| seen.insert(h.id.clone()));
    all
}

pub fn update_hosts<R>(f: impl FnOnce(&mut Hosts) -> Result<R>) -> Result<R> {
    update("hosts.json", |all: &mut Hosts| {
        *all = once_each(std::mem::take(all));
        f(all)
    })
}

pub fn hosts() -> Result<Hosts> {
    Ok(once_each(load("hosts.json")?))
}

/// Returns the name it got: `wanted` if possible, or else the one it had, or
/// else one like `usual`.
pub fn add_host(wanted: Option<&str>, usual: &str, h: Known) -> Result<String> {
    update_hosts(|all| {
        let had = all.iter().find(|(_, o)| o.id == h.id);
        let had = had.map(|(name, _)| name.clone());
        let name = match (wanted, had) {
            (None, Some(name)) => name,
            (w, _) => free_name(all, &clean_name(w.unwrap_or(usual)), &h.id),
        };
        all.retain(|_, o| o.id != h.id);
        all.insert(name.clone(), h);
        Ok(name)
    })
}

/// Unless it was renamed or forgotten meanwhile.
pub fn set_addresses(name: &str, id: &str, addrs: &[std::net::SocketAddr]) -> Result<()> {
    update_hosts(|all| {
        if let Some(h) = all.get_mut(name).filter(|h| h.id == id) {
            h.addrs = addrs.to_vec();
        }
        Ok(())
    })
}

pub fn forget_host(name: &str) -> Result<bool> {
    update_hosts(|all| Ok(all.remove(name).is_some()))
}

pub fn computer_name() -> String {
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(unix)]
    let name = {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its length and stays zero-terminated.
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0;
        ok.then(|| {
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..end]).into_owned()
        })
    };
    clean_name(&name.unwrap_or_default())
}

/// Names are shown in terminals and typed on command lines, and a remote
/// computer chooses its own, so keep them to harmless characters.
pub fn clean_name(s: &str) -> String {
    let s: String = s
        .split('.')
        .next()
        .unwrap_or("")
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(32)
        .collect();
    let s = s.trim_matches('-').to_string();
    if s.is_empty() { "computer".into() } else { s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_safe() {
        assert_eq!(clean_name("Office-PC.local"), "office-pc");
        assert_eq!(clean_name("\x1b[31mevil name"), "31mevil-name");
        assert_eq!(clean_name(""), "computer");
    }

    /// Waiting would not help, and would keep others waiting.
    #[test]
    fn a_lasting_failure_is_told_at_once() {
        let began = std::time::Instant::now();
        // A folder is not a file, whoever asks. Windows calls one that is not
        // there what ends in a slash, as the folder for temporary files does.
        let dir = std::env::temp_dir().join(format!("llmrc-dir-{}", crate::random_id()));
        fs::create_dir(&dir).unwrap();
        let (_, got) = read(&dir, || Ok(())).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert!(parse::<Peers>(Path::new("x"), got).is_err());
        assert!(began.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn a_code_keeps_its_limits_when_it_replaces_another() {
        let code = |check: &str, guest| Pending {
            check: Some(check.into()),
            expires: 10,
            guest,
            ..Pending::default()
        };
        let is = |want: &'static str| move |p: &Pending| Ok(p.check.as_deref() == Some(want));
        // One for a guest takes the place of a full one just before it is used.
        let mut now = code("full", false);
        assert!(now.redeem(5, is("guest")).unwrap().is_none());
        now = code("guest", true);
        assert!(now.redeem(5, is("full")).unwrap().is_none());
        assert!(now.redeem(10, is("guest")).unwrap().is_none()); // too old
        assert!(now.redeem(5, |_| anyhow::bail!("may not join")).is_err());
        assert!(now.redeem(5, is("guest")).unwrap().unwrap().guest);
        assert!(now.redeem(5, is("guest")).unwrap().is_none());
        assert_eq!(now.used.as_deref(), Some("guest"));
    }
}
