//! What travels between the two computers.
//!
//! Every request is one QUIC stream: a JSON request, then whatever that
//! request needs. Messages are length-prefixed frames; the first byte of a
//! streaming frame says what it is.

use std::net::{IpAddr, SocketAddr};

use anyhow::{Context, Result, bail};
use data_encoding::BASE32_NOPAD;
use iroh::{
    EndpointId, SecretKey,
    endpoint::{RecvStream, SendStream},
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

use crate::group::{News, Note};

/// Commands, files, ports and the desktop.
pub const ALPN: &[u8] = b"llmrc/2";
/// Links between computers of a group.
pub const LINK: &[u8] = b"llmrc-link/1";
/// "Where do my packets come from?"
pub const WHERE: &[u8] = b"llmrc-where/1";
pub const MAX_FRAME: usize = 32 * 1024 * 1024;
/// What one computer may say about the group at once.
pub const MAX_NEWS: usize = 1 << 20;
/// The most output of a command in one piece. The same since version 0.1.0.
pub const MAX_PIECE: usize = 32 * 1024;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// See the screen
    View,
    /// Use the mouse and keyboard
    Control,
    /// Run commands and open a terminal
    Shell,
    /// Copy files in and out
    Files,
    /// Reach network ports through this computer
    Forward,
}

pub const ALL_SCOPES: [Scope; 5] = [
    Scope::View,
    Scope::Control,
    Scope::Shell,
    Scope::Files,
    Scope::Forward,
];

#[derive(Serialize, Deserialize)]
pub struct Hello {
    pub device: String,
    pub name: String,
    pub sig: String,
    /// Proof of holding a pairing code, when joining for the first time.
    pub pair_sig: Option<String>,
    /// About the caller, when joining. A guest's is thrown away.
    pub join: Option<Join>,
}

#[derive(Serialize, Deserialize)]
pub struct Join {
    pub note: Note,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Welcome {
    pub name: String,
    #[serde(deserialize_with = "plain")]
    pub os: String,
    /// Different each time the host starts. Commands do not outlive the host,
    /// so this tells the caller whether asking again could run one twice.
    pub run: String,
    pub scopes: Vec<Scope>,
    pub addrs: Vec<SocketAddr>,
    /// Stands for what that computer knows about the group. None for a guest.
    pub group: Option<u64>,
}

/// The bytes both signatures cover: this exact connection and nothing else.
pub fn auth_message(host: &EndpointId, caller: &EndpointId, binding: &[u8; 32]) -> Vec<u8> {
    [
        b"llmrc-auth-v1".as_slice(),
        host.as_bytes(),
        caller.as_bytes(),
        binding,
    ]
    .concat()
}

#[derive(Serialize, Deserialize)]
pub enum Req {
    /// Start a command, or pick up one already running under the same id.
    Exec {
        op: String,
        spawn: Option<Spawn>,
        from: u64,
    },
    Kill {
        op: String,
    },
    Ops,
    Shell {
        session: String,
        cols: u16,
        rows: u16,
        /// Resume after this much output; None asks for recent history.
        from: Option<u64>,
    },
    Put {
        path: String,
        name: String,
        size: u64,
        mode: u32,
    },
    Get {
        path: String,
    },
    Forward {
        host: String,
        port: u16,
    },
    /// Do the actions in order, then optionally take a picture.
    Act {
        events: Vec<Event>,
        shot: Option<Shot>,
    },
    View {
        max_width: u32,
        fps: u32,
    },
    /// Swap what we know about the group.
    News(News),
    /// Pass packets on to other computers in the group, over this connection.
    Pass,
    /// Which computers this one is linked with. Only answers its own computer.
    Online,
    /// Which update does it hold? Older versions do not know this one.
    Update,
    /// Send that update, if it is still this version.
    SendUpdate {
        version: String,
    },
}

impl Req {
    pub fn scopes(&self) -> Vec<Scope> {
        match self {
            Req::Exec { .. } | Req::Kill { .. } | Req::Ops | Req::Shell { .. } => {
                vec![Scope::Shell]
            }
            Req::Put { .. } | Req::Get { .. } => vec![Scope::Files],
            Req::Forward { .. } => vec![Scope::Forward],
            Req::View { .. } => vec![Scope::View],
            // Not about this computer, but only for the group. See `member`.
            Req::News(_) | Req::Pass | Req::Online => vec![],
            // Nothing private: whoever may log in here may have it.
            Req::Update | Req::SendUpdate { .. } => vec![],
            Req::Act { events, shot } => {
                let mut s = vec![];
                if !events.is_empty() {
                    s.push(Scope::Control);
                }
                if shot.is_some() || events.is_empty() {
                    s.push(Scope::View);
                }
                s
            }
        }
    }

    /// Only for computers in the group.
    pub fn member(&self) -> bool {
        matches!(self, Req::News(_) | Req::Pass | Req::Online)
    }

    /// For the audit log: what was asked, never the contents. Every word the
    /// caller chose is quoted and cut short, so it cannot fake or flood lines.
    pub fn summary(&self) -> String {
        let q = |s: &str| format!("{:?}", cut(s, 200));
        match self {
            Req::Exec {
                op, spawn: Some(s), ..
            } => format!("exec {} {}", q(op), s.label()),
            Req::Exec { op, .. } => format!("attach {}", q(op)),
            Req::Kill { op } => format!("kill {}", q(op)),
            Req::Ops => "ops".into(),
            Req::Shell { session, .. } => format!("shell {}", q(session)),
            Req::Put {
                path, name, size, ..
            } => format!("put {} {} {size} bytes", q(path), q(name)),
            Req::Get { path } => format!("get {}", q(path)),
            Req::Forward { host, port } => format!("forward {}:{port}", q(host)),
            Req::Act { events, shot } => {
                format!("act {} actions, picture: {}", events.len(), shot.is_some())
            }
            Req::View { .. } => "view".into(),
            Req::News(_) => "news".into(),
            Req::Pass => "pass packets on".into(),
            Req::Online => "online".into(),
            Req::Update => "which update".into(),
            Req::SendUpdate { version } => format!("send update {}", q(version)),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Hash)]
pub struct Spawn {
    /// One item is a line for the computer's own shell; more is an exact
    /// program with its arguments.
    pub cmd: Vec<String>,
    pub cwd: Option<String>,
    pub timeout: Option<u64>,
    pub stdin: Option<Vec<u8>>,
}

impl Spawn {
    /// First word only: arguments often hold secrets.
    pub fn label(&self) -> String {
        let first = self.cmd.first().map(String::as_str).unwrap_or("");
        let word = first.split_whitespace().next().unwrap_or("");
        // `TOKEN=abc cmd` would put the secret in the first word.
        let word = word.split('=').next().unwrap_or("");
        format!("{:?}", cut(word, 60))
    }
}

/// Positions are fractions of the main screen, 0.0 to 1.0, so neither side
/// needs to know the other's resolution or scaling.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Event {
    Move {
        x: f64,
        y: f64,
    },
    Click {
        x: f64,
        y: f64,
        button: Button,
        count: u8,
    },
    Drag {
        x: f64,
        y: f64,
        x2: f64,
        y2: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: i32,
        dy: i32,
    },
    Text(String),
    /// A shortcut such as "ctrl+shift+t"
    Key(String),
    KeyDown(String),
    KeyUp(String),
    ButtonDown(Button),
    ButtonUp(Button),
    Wait(u64),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Right,
    Middle,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Shot {
    pub max_width: u32,
    /// x, y, width, height as fractions of the screen
    pub region: [f64; 4],
    pub jpeg: bool,
    /// Wait up to this long for the screen to stop changing first.
    pub settle_ms: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Acted {
    pub done: usize,
    pub shot: Option<ShotInfo>,
}

#[derive(Serialize, Deserialize)]
pub struct ShotInfo {
    pub width: u32,
    pub height: u32,
    pub screen: (u32, u32),
    /// Whether the screen looked different after the actions.
    pub changed: Option<bool>,
    pub settled: bool,
}

#[derive(Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub mode: u32,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Exit {
    pub code: i32,
    #[serde(deserialize_with = "plain_note")]
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct OpInfo {
    #[serde(deserialize_with = "plain")]
    pub op: String,
    #[serde(deserialize_with = "plain")]
    pub label: String,
    pub started: u64,
    pub exit: Option<Exit>,
    /// It ended, but something it started has not.
    #[serde(default)]
    pub left: bool,
}

/// What became of a request to stop a command. Follows the answer to it, where
/// version 0.3.0 neither sends nor expects anything.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Killed {
    Stopped,
    /// It had ended already, and so had all it started.
    Nothing,
    StillRunning,
}

/// A failure the other side can act on.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Fail {
    #[serde(deserialize_with = "plain")]
    pub code: String,
    #[serde(deserialize_with = "plain")]
    pub msg: String,
}

pub fn cut(s: &str, most: usize) -> String {
    s.chars().take(most).collect()
}

/// Text written by the other computer that ends up in this one's terminal.
/// Control characters could move the cursor or fake what is on the screen.
pub fn clean_text(s: &str) -> String {
    s.chars()
        .take(2000)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// An error, safe to show. It may quote the other computer, such as its reason
/// for hanging up.
pub fn told(e: &anyhow::Error) -> String {
    clean_text(&format!("{e:#}"))
}

fn plain<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(clean_text(&String::deserialize(d)?))
}

fn plain_note<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(d)?.map(|s| clean_text(&s)))
}

impl std::fmt::Display for Fail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.msg)
    }
}
impl std::error::Error for Fail {}

impl Fail {
    pub fn code_of(e: &anyhow::Error) -> Option<&str> {
        e.downcast_ref::<Fail>().map(|f| f.code.as_str())
    }

    pub fn from_error(e: anyhow::Error) -> Fail {
        let (code, msg) = match e.downcast::<Fail>() {
            Ok(f) => (f.code, f.msg),
            Err(e) => ("FAILED".into(), format!("{e:#}")),
        };
        Fail {
            code: clean_text(&code),
            msg: clean_text(&msg),
        }
    }
}

pub fn fail(code: &str, msg: impl Into<String>) -> anyhow::Error {
    Fail {
        code: code.into(),
        msg: msg.into(),
    }
    .into()
}

pub type Reply<T> = Result<T, Fail>;

// ---- frames ----

pub async fn write_frame(s: &mut SendStream, parts: &[&[u8]]) -> Result<()> {
    let len: usize = parts.iter().map(|p| p.len()).sum();
    if len > MAX_FRAME {
        bail!("message too large");
    }
    s.write_all(&(len as u32).to_be_bytes()).await?;
    for p in parts {
        s.write_all(p).await?;
    }
    Ok(())
}

/// None means the other side finished cleanly between messages.
pub async fn frame_len(r: &mut RecvStream) -> Result<Option<usize>> {
    let mut head = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut head[got..]).await? {
            Some(n) => got += n,
            None if got == 0 => return Ok(None),
            None => bail!("the link closed in the middle of a message"),
        }
    }
    Ok(Some(u32::from_be_bytes(head) as usize))
}

/// None means the other side finished cleanly between messages.
pub async fn read_frame(r: &mut RecvStream, max: usize) -> Result<Option<Vec<u8>>> {
    let Some(len) = frame_len(r).await? else {
        return Ok(None);
    };
    if len > max {
        bail!("the other side sent a message that is too large");
    }
    read_rest(r, len).await.map(Some)
}

/// Like `read_frame`, but reads past a message that is too large, without
/// keeping it, and gives None in its place.
pub async fn read_frame_or_skip(r: &mut RecvStream, max: usize) -> Result<Option<Option<Vec<u8>>>> {
    let Some(len) = frame_len(r).await? else {
        return Ok(None);
    };
    if len <= max {
        return read_rest(r, len).await.map(|m| Some(Some(m)));
    }
    if len > MAX_FRAME {
        bail!("the other side sent a message that is too large");
    }
    skip_rest(r, len).await?;
    Ok(Some(None))
}

/// Reads past the rest of a message, so that the other side gets to the answer.
pub async fn skip_rest(r: &mut RecvStream, mut len: usize) -> Result<()> {
    while len > 0 {
        len -= read_rest(r, len.min(1 << 16)).await?.len();
    }
    Ok(())
}

/// Takes no more memory than about twice what has arrived: the other side may
/// only say that it sends a lot.
pub async fn read_rest(r: &mut RecvStream, len: usize) -> Result<Vec<u8>> {
    let mut buf = vec![];
    while buf.len() < len {
        let at = buf.len();
        buf.resize(len.min((2 * at).max(1 << 16)), 0);
        r.read_exact(&mut buf[at..]).await?;
    }
    Ok(buf)
}

/// The answer in a place where only "no" makes sense.
pub fn refusal(frame: &[u8]) -> anyhow::Error {
    match serde_json::from_slice::<Reply<()>>(frame) {
        Ok(Err(no)) => no.into(),
        _ => anyhow::anyhow!("the other side sent something unexpected"),
    }
}

pub async fn write_json<T: Serialize>(s: &mut SendStream, v: &T) -> Result<()> {
    write_frame(s, &[&serde_json::to_vec(v)?]).await
}

pub async fn read_json<T: DeserializeOwned>(r: &mut RecvStream, max: usize) -> Result<T> {
    let b = read_frame(r, max)
        .await?
        .context("the link closed before an answer arrived")?;
    serde_json::from_slice(&b)
        .context("the other side sent something unexpected; are both on the same llmrc version?")
}

// ---- pairing codes ----

#[derive(Debug, PartialEq, Clone)]
pub struct Ticket {
    pub host: EndpointId,
    pub secret: [u8; 16],
    /// Lets in somebody else's computer, which does not join the group.
    pub guest: bool,
    pub relay: String,
    /// Only filled when there is no relay to find the host through.
    pub addrs: Vec<SocketAddr>,
}

impl Ticket {
    /// The one-time key behind the code. The host keeps only its public half.
    pub fn key(&self) -> SecretKey {
        let mut k = *b"................llmrc-pair-v1...";
        k[..16].copy_from_slice(&self.secret);
        // So that a code cannot pass for one of the other kind.
        k[31] = if self.guest { b'g' } else { b'.' };
        SecretKey::from_bytes(&k)
    }
}

impl std::fmt::Display for Ticket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Kept short: somebody may have to type it.
        let mut b = vec![2u8];
        b.extend(self.host.as_bytes());
        b.extend(self.secret);
        b.push(self.guest.into());
        b.push(u8::try_from(self.relay.len()).map_err(|_| std::fmt::Error)?);
        b.extend(self.relay.bytes());
        for a in &self.addrs {
            match a.ip() {
                IpAddr::V4(ip) => {
                    b.push(4);
                    b.extend(ip.octets());
                }
                IpAddr::V6(ip) => {
                    b.push(6);
                    b.extend(ip.octets());
                }
            }
            b.extend(a.port().to_be_bytes());
        }
        write!(f, "llmrc-{}", BASE32_NOPAD.encode(&b).to_lowercase())
    }
}

impl std::str::FromStr for Ticket {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        let what = "that is not a complete llmrc code; copy the whole line starting with llmrc-";
        let b = s
            .trim()
            .strip_prefix("llmrc-")
            .and_then(|s| BASE32_NOPAD.decode(s.to_uppercase().as_bytes()).ok())
            .filter(|b| b.len() >= 51 && b[0] == 2 && b[49] < 2)
            .context(what)?;
        let host = EndpointId::from_bytes(b[1..33].try_into()?).context(what)?;
        let mut rest = &b[50..];
        let mut take = |n: usize| -> Result<&[u8]> {
            let (part, left) = rest.split_at_checked(n).context(what)?;
            rest = left;
            Ok(part)
        };
        let n = usize::from(take(1)?[0]);
        let relay = std::str::from_utf8(take(n)?).context(what)?.to_string();
        crate::net::check_relay(&relay)?;
        let mut addrs = vec![];
        while let Ok(kind) = take(1) {
            let ip: IpAddr = match kind[0] {
                4 => <[u8; 4]>::try_from(take(4)?)?.into(),
                6 => <[u8; 16]>::try_from(take(16)?)?.into(),
                _ => bail!(what),
            };
            let port = u16::from_be_bytes(take(2)?.try_into()?);
            addrs.push(SocketAddr::new(ip, port));
        }
        Ok(Ticket {
            host,
            secret: b[33..49].try_into()?,
            guest: b[49] == 1,
            relay,
            addrs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_round_trip() {
        for (relay, guest, addrs) in [
            ("default", false, vec![]),
            (
                "none",
                true,
                vec![
                    "10.0.0.2:47850".parse().unwrap(),
                    "[2001:db8::7]:1".parse().unwrap(),
                ],
            ),
            ("https://relay.example.org/", false, vec![]),
        ] {
            let t = Ticket {
                host: SecretKey::generate().public(),
                secret: [7; 16],
                guest,
                relay: relay.into(),
                addrs,
            };
            assert_eq!(t.to_string().parse::<Ticket>().unwrap(), t);
            let other = Ticket {
                guest: !guest,
                ..t.clone()
            };
            assert_ne!(t.key().public(), other.key().public());
        }
    }

    #[test]
    fn bad_tickets_are_refused() {
        let t = Ticket {
            host: SecretKey::generate().public(),
            secret: [7; 16],
            guest: false,
            relay: "default".into(),
            addrs: vec![],
        }
        .to_string();
        for bad in ["", "llmrc-", "hello", &t[..t.len() - 4], &t[6..]] {
            assert!(bad.parse::<Ticket>().is_err(), "{bad}");
        }
    }

    #[test]
    fn log_label_hides_arguments_and_inline_secrets() {
        let s = |c: &str| Spawn {
            cmd: vec![c.into()],
            cwd: None,
            timeout: None,
            stdin: None,
        };
        assert_eq!(s("curl -H secret").label(), "\"curl\"");
        assert_eq!(s("TOKEN=abc run").label(), "\"TOKEN\"");
    }

    #[test]
    fn log_lines_cannot_be_faked_or_flooded() {
        let long = format!("x\n1 other-device (me) {}", "y".repeat(100_000));
        for r in [
            Req::Kill { op: long.clone() },
            Req::Exec {
                op: long.clone(),
                spawn: None,
                from: 0,
            },
            Req::Get { path: long.clone() },
            Req::Put {
                path: long.clone(),
                name: long,
                size: 1,
                mode: 0,
            },
        ] {
            let s = r.summary();
            assert!(!s.contains('\n') && s.len() < 1000, "{s}");
        }
    }

    #[test]
    fn text_from_the_other_computer_is_harmless_to_print() {
        let f: Fail = serde_json::from_str(r#"{"code":"X","msg":"a\u001b[2Jb\nc"}"#).unwrap();
        assert_eq!(f.to_string(), "X: a [2Jb c");
        let e: Exit = serde_json::from_str(r#"{"code":1,"note":"\u0007hi"}"#).unwrap();
        assert_eq!(e.note.unwrap(), " hi");
    }

    #[test]
    fn every_request_needs_the_right_permission() {
        let ev = vec![Event::Text("x".into())];
        let shot = Shot {
            max_width: 1,
            region: [0., 0., 1., 1.],
            jpeg: false,
            settle_ms: 0,
        };
        let act = |events, shot| Req::Act { events, shot }.scopes();
        assert_eq!(act(ev.clone(), None), [Scope::Control]);
        assert_eq!(act(ev, Some(shot.clone())), [Scope::Control, Scope::View]);
        assert_eq!(act(vec![], Some(shot)), [Scope::View]);
        assert_eq!(act(vec![], None), [Scope::View]);
    }
}
