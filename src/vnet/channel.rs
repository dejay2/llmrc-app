//! The local line between the normal llmrc and the helper.
//!
//! Both ways it carries packets, each after its length in two bytes. The first
//! thing sent is the wanted address. The first thing back is empty when the
//! card is ready, or says why it is not.

use std::net::Ipv4Addr;

use anyhow::{Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{MTU, valid};

/// Goes up when the two sides would no longer understand each other: the
/// installed helper stays as it is when llmrc itself is updated.
const VERSION: u8 = 1;

pub fn wish(ip: Ipv4Addr) -> Vec<u8> {
    let [a, b, c, d] = ip.octets();
    vec![VERSION, a, b, c, d]
}

/// The only thing the helper can be told to do.
pub fn read_wish(b: &[u8]) -> Result<Ipv4Addr> {
    match *b {
        [VERSION, a, b, c, d] => {
            let ip = Ipv4Addr::new(a, b, c, d);
            if !valid(ip) {
                bail!("{ip} is not a private llmrc address");
            }
            Ok(ip)
        }
        _ => bail!("the network helper is another version. Update it with: llmrc network on"),
    }
}

pub struct In<R> {
    from: R,
    buf: Vec<u8>,
    /// How much of `buf` has been handed out.
    done: usize,
}

impl<R: AsyncRead + Unpin> In<R> {
    pub fn new(from: R) -> Self {
        Self {
            from,
            buf: vec![],
            done: 0,
        }
    }

    /// None when the other side has left. Nothing is lost if this is cancelled:
    /// what was read so far stays in `buf`.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            let have = &self.buf[self.done..];
            if let [a, b, rest @ ..] = have {
                let len = u16::from_be_bytes([*a, *b]) as usize;
                if len > MTU {
                    bail!("received something that is not a packet");
                }
                if let Some(p) = rest.get(..len) {
                    let p = p.to_vec();
                    self.done += 2 + len;
                    return Ok(Some(p));
                }
            }
            self.buf.drain(..self.done);
            self.done = 0;
            self.buf.reserve(1 << 16);
            match self.from.read_buf(&mut self.buf).await {
                Ok(0) if self.buf.is_empty() => return Ok(None),
                Ok(0) => bail!("the line was cut in the middle of a packet"),
                Ok(_) => {}
                Err(e) if gone(&e) => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn gone(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::*;
    matches!(e.kind(), BrokenPipe | ConnectionReset)
}

pub struct Out<W> {
    to: W,
    buf: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> Out<W> {
    pub fn new(to: W) -> Self {
        Self { to, buf: vec![] }
    }

    /// Whatever a cancelled call left behind goes first, so that the other side
    /// never sees half a packet.
    pub async fn send(&mut self, packet: &[u8]) -> std::io::Result<()> {
        self.flush().await?;
        self.buf
            .extend_from_slice(&(packet.len() as u16).to_be_bytes());
        self.buf.extend_from_slice(packet);
        self.flush().await
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        while !self.buf.is_empty() {
            let n = self.to.write(&self.buf).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::WriteZero.into());
            }
            self.buf.drain(..n);
        }
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    use std::{
        io,
        os::unix::fs::{MetadataExt, PermissionsExt},
        path::PathBuf,
    };

    use anyhow::{Context, Result, bail};
    use tokio::net::{UnixListener, UnixStream};

    use super::super::system;

    pub type Client = UnixStream;

    pub fn folder() -> PathBuf {
        let run = if cfg!(target_os = "macos") {
            "/var/run"
        } else {
            "/run"
        };
        PathBuf::from(run).join("llmrc")
    }

    pub fn path() -> PathBuf {
        folder().join("network.sock")
    }

    pub fn listening() -> bool {
        path().exists()
    }

    /// Only this user can connect. The folder belongs to root, so nobody else
    /// can put their own socket there.
    pub fn listen(user: &str) -> Result<UnixListener> {
        system::own_folder(&folder())?;
        let path = path();
        let new = path.with_extension("new");
        system::remove_file(&new)?;
        let l =
            UnixListener::bind(&new).with_context(|| format!("cannot create {}", new.display()))?;
        // Closed to all others first, then handed over, and only then put where
        // it is looked for, in place of one that an earlier helper left.
        std::fs::set_permissions(&new, PermissionsExt::from_mode(0o600))?;
        std::os::unix::fs::chown(&new, Some(user.parse()?), None)?;
        std::fs::rename(&new, &path)?;
        Ok(l)
    }

    /// The file's permissions already keep others out, except root.
    pub fn is_from(c: &UnixStream, user: &str) -> Result<()> {
        let uid = c.peer_cred()?.uid();
        if uid.to_string() != user {
            bail!("the private network on this computer is switched on for another user");
        }
        Ok(())
    }

    pub async fn connect() -> io::Result<Client> {
        let folder = std::fs::symlink_metadata(folder())?;
        let c = UnixStream::connect(path()).await?;
        if !folder.is_dir() || folder.uid() != 0 || c.peer_cred()?.uid() != 0 {
            return Err(io::Error::other(
                "another program is pretending to be the llmrc network helper",
            ));
        }
        Ok(c)
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        ffi::c_void,
        io,
        os::windows::{
            fs::OpenOptionsExt,
            io::{AsRawHandle, IntoRawHandle},
        },
        ptr::null_mut,
    };

    use anyhow::{Context, Result};
    use tokio::net::windows::named_pipe::{NamedPipeClient, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, LocalFree},
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SDDL_REVISION_1, SE_KERNEL_OBJECT,
            },
            IsWellKnownSid, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
            WinBuiltinAdministratorsSid, WinLocalSystemSid,
        },
        Storage::FileSystem::{FILE_FLAG_OVERLAPPED, SECURITY_IDENTIFICATION},
        System::Pipes::WaitNamedPipeW,
    };

    use super::super::system::wide;

    pub type Client = NamedPipeClient;

    const NAME: &str = r"\\.\pipe\llmrc-network";
    /// Reading and writing, but not adding a second pipe with this name: the
    /// usual "write" would include that.
    const ACCESS: u32 = 0x0012_019b;

    pub fn listening() -> bool {
        let name = wide(NAME);
        // SAFETY: a zero-terminated name that lives through the call.
        let free = unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0;
        // Any other error means that it is there, but in use or not for us.
        free || io::Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32)
    }

    /// Only this user, on this computer, can connect. One pipe serves everybody
    /// in turn and is never closed, so nobody else can take the name.
    pub fn listen(user: &str) -> Result<NamedPipeServer> {
        // Owned by the administrators, which is how the other side knows us.
        // Nobody over the network, everything for the system.
        let rules = format!("O:BAD:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;{ACCESS:#x};;;{user})");
        let mut sd = null_mut();
        // SAFETY: the text is zero-terminated. Windows allocates `sd`, which is
        // freed below, after its last use.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(&rules).as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error()).context("cannot limit who may connect");
            }
            let mut attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let pipe = ServerOptions::new()
                .first_pipe_instance(true)
                .reject_remote_clients(true)
                .max_instances(1)
                .create_with_security_attributes_raw(NAME, (&raw mut attrs).cast::<c_void>());
            LocalFree(sd);
            pipe.context("cannot listen for llmrc; is another helper running?")
        }
    }

    pub async fn connect() -> io::Result<Client> {
        let f = std::fs::OpenOptions::new()
            .access_mode(ACCESS)
            .share_mode(0)
            // The other side may learn who we are, not act as us.
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(NAME)?;
        if !made_by_system(&f)? {
            return Err(io::Error::other(
                "another program is pretending to be the llmrc network helper",
            ));
        }
        // SAFETY: a pipe opened for overlapped use, handed over whole.
        unsafe { NamedPipeClient::from_raw_handle(f.into_raw_handle()) }
    }

    /// Only an administrator can create a pipe that belongs to one of these.
    fn made_by_system(f: &std::fs::File) -> io::Result<bool> {
        let (mut owner, mut sd) = (null_mut(), null_mut());
        // SAFETY: the handle is open. `owner` points into `sd`, which is freed
        // after its last use.
        unsafe {
            let e = GetSecurityInfo(
                f.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            );
            if e != 0 {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            let ok = !owner.is_null()
                && (IsWellKnownSid(owner, WinLocalSystemSid) != 0
                    || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0);
            LocalFree(sd);
            Ok(ok)
        }
    }
}

pub use imp::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_address_can_be_wished_for() {
        let good = Ipv4Addr::new(198, 18, 4, 5);
        assert_eq!(read_wish(&wish(good)).unwrap(), good);
        for bad in [
            Ipv4Addr::new(192, 168, 1, 1),
            Ipv4Addr::new(198, 18, 0, 0),
            Ipv4Addr::new(198, 19, 255, 255),
            Ipv4Addr::UNSPECIFIED,
        ] {
            assert!(read_wish(&wish(bad)).is_err(), "{bad}");
        }
        for bad in [
            &b""[..],
            &[1],
            &[1, 198, 18, 4],
            &[1, 198, 18, 4, 5, 6],
            &[2, 198, 18, 4, 5],
        ] {
            assert!(read_wish(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn packets_arrive_whole_however_they_are_cut() {
        let (a, b) = tokio::io::duplex(3);
        let mut out = Out::new(a);
        let mut inn = In::new(b);
        let packets = [vec![1; 5], vec![], vec![2; MTU]];
        let send = async {
            for p in &packets {
                out.send(p).await.unwrap();
            }
            drop(out);
        };
        let get = async {
            for p in &packets {
                // Give up and try again all the time: nothing may be lost.
                let got = loop {
                    tokio::select! {
                        biased;
                        p = inn.next() => break p.unwrap(),
                        _ = tokio::task::yield_now() => {}
                    }
                };
                assert_eq!(got.as_ref(), Some(p));
            }
            assert!(inn.next().await.unwrap().is_none());
        };
        tokio::join!(send, get);
    }

    #[tokio::test]
    async fn a_cancelled_send_never_leaves_half_a_packet() {
        let (a, b) = tokio::io::duplex(4);
        let (mut out, mut inn) = (Out::new(a), In::new(b));
        // Only four bytes fit, so this stops halfway.
        let half = tokio::time::timeout(std::time::Duration::from_millis(20), out.send(&[7; 100]));
        assert!(half.await.is_err());
        tokio::join!(async { out.send(&[8; 9]).await.unwrap() }, async {
            assert_eq!(inn.next().await.unwrap(), Some(vec![7; 100]));
            assert_eq!(inn.next().await.unwrap(), Some(vec![8; 9]));
        });
    }

    #[tokio::test]
    async fn too_long_or_cut_off_is_an_error() {
        let long = ((MTU + 1) as u16).to_be_bytes();
        assert!(In::new(&long[..]).next().await.is_err());
        assert!(In::new(&[0, 5, 1][..]).next().await.is_err());
        assert!(In::new(&[0][..]).next().await.is_err());
        assert!(In::new(&[][..]).next().await.unwrap().is_none());
    }
}
