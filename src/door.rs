//! A page in the browser of the person at this computer, and a tiny web server
//! for it that only this computer can reach.
//!
//! Other sites open in the same browser, and other users of this computer, must
//! not be able to use it, hence the checks below.

use std::{
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{ErrorResponse, Request, Response},
        http::StatusCode,
    },
};

use crate::{config, proto::fail};

/// How long a visitor may take over each step of saying hello.
const PATIENCE: Duration = Duration::from_secs(10);

pub struct Door {
    token: String,
    /// For the address a browser is started with, which it may keep or show. It
    /// works once and is swapped for the token.
    pass: String,
    pass_used: AtomicBool,
    pass_reused: Notify,
    /// "127.0.0.1:port", the only name we answer to.
    here: String,
    /// The file the browser was started with, until it has been used.
    file: Mutex<Option<OpenMe>>,
}

/// Other users of this computer can see what a browser is started with, and the
/// first to use the address would get in. So it is started with a file that only
/// its owner can read, which leads to the address.
///
/// It is in the home folder itself: a browser installed as a snap, the usual kind
/// on Ubuntu, may read neither hidden folders nor /tmp.
struct OpenMe(PathBuf);

impl OpenMe {
    fn new(url: &str) -> Result<Self> {
        let name = format!("llmrc-view-{}.html", crate::random_id());
        let me = Self(config::user_home()?.join(name));
        let mut o = std::fs::File::options();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let page = format!(
            "<!DOCTYPE html><meta charset=\"utf-8\"><title>llmrc</title>\n\
             <script>location.replace(\"{url}\")</script>\n\
             <noscript>This page needs JavaScript.</noscript>\n"
        );
        std::io::Write::write_all(&mut o.open(&me.0)?, page.as_bytes())?;
        Ok(me)
    }
}

impl Drop for OpenMe {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Door {
    /// `started`: a browser will be started with `first_url`.
    pub async fn open(started: bool) -> Result<(Door, TcpListener)> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let secret = || format!("{}{}", crate::random_id(), crate::random_id());
        let door = Door {
            token: secret(),
            pass: secret(),
            pass_used: AtomicBool::new(!started),
            pass_reused: Notify::new(),
            here: listener.local_addr()?.to_string(),
            file: Mutex::default(),
        };
        Ok((door, listener))
    }

    /// For the person to copy.
    // The part after # is never sent over the network or saved in server logs.
    pub fn url(&self) -> String {
        format!("http://{}/#{}", self.here, self.token)
    }

    /// For the browser itself. Never where other users can see it, such as in
    /// the arguments of a program, except on Windows, which shows them to nobody.
    pub fn first_url(&self) -> String {
        format!("http://{}/#{}", self.here, self.pass)
    }

    /// Starts the browser. It may fail to open the page without us hearing of it,
    /// so the address must be shown as well.
    pub fn open_browser(&self) -> Result<()> {
        if cfg!(windows) {
            return start_browser(Path::new(&self.first_url()));
        }
        let file = OpenMe::new(&self.first_url())?;
        start_browser(&file.0)?;
        *self.file.lock().unwrap() = Some(file);
        Ok(())
    }

    /// Deletes the file the browser was started with.
    pub fn tidy(&self) {
        self.file.lock().unwrap().take();
    }

    /// Returns when `first_url` was used a second time. `instead` is what to do
    /// about it.
    pub async fn forced(&self, instead: &str) -> anyhow::Error {
        self.pass_reused.notified().await;
        fail(
            "OPENED_TWICE",
            format!(
                "the one-time address given to the browser was used twice, so this was closed in case someone else on this computer copied it. {instead}"
            ),
        )
    }

    /// Hands out the page, or lets that page in to talk.
    pub async fn enter(
        &self,
        mut tcp: TcpStream,
        page: &str,
    ) -> Result<Option<WebSocketStream<TcpStream>>> {
        // Look at the request without consuming it, to see what is wanted.
        let mut buf = [0u8; 8192];
        let peek = async {
            loop {
                tcp.readable().await?;
                let n = tcp.peek(&mut buf).await?;
                if let Some(end) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                    return anyhow::Ok(Some(end + 4));
                }
                if n == 0 || n == buf.len() {
                    return Ok(None);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let Ok(Some(used)) = timeout(PATIENCE, peek).await.unwrap_or(Ok(None)) else {
            return Ok(None);
        };
        let head = String::from_utf8_lossy(&buf[..used]).into_owned();
        // A hostile site can point its own name at 127.0.0.1; it cannot fake this.
        if header(&head, "host") != Some(&self.here) {
            return reply(&mut tcp, used, "403 Forbidden", "")
                .await
                .map(|()| None);
        }
        if header(&head, "upgrade").is_none() {
            let (status, body) = if head.starts_with("GET / ") {
                ("200 OK", page)
            } else {
                ("404 Not Found", "")
            };
            return reply(&mut tcp, used, status, body).await.map(|()| None);
        }

        let origin = format!("http://{}", self.here);
        #[allow(clippy::result_large_err)] // the library fixes this signature
        let check = |req: &Request, res: Response| -> Result<Response, ErrorResponse> {
            if req
                .headers()
                .get("origin")
                .is_some_and(|o| o.as_bytes() == origin.as_bytes())
            {
                return Ok(res);
            }
            let mut no = ErrorResponse::new(None);
            *no.status_mut() = StatusCode::FORBIDDEN;
            Err(no)
        };
        let mut ws = timeout(PATIENCE, accept_hdr_async(tcp, check)).await??;
        let said = match timeout(PATIENCE, ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => t,
            _ => return Ok(ws.close(None).await.map(|()| None)?),
        };
        if same(said.as_bytes(), self.pass.as_bytes()) {
            if self.pass_used.swap(true, Relaxed) {
                self.pass_reused.notify_one();
                return Ok(ws.close(None).await.map(|()| None)?);
            }
            self.tidy();
            ws.send(Message::text(format!("token {}", self.token)))
                .await?;
        } else if !same(said.as_bytes(), self.token.as_bytes()) {
            return Ok(ws.close(None).await.map(|()| None)?);
        }
        Ok(Some(ws))
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// Compare without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// `used` is the size of the request, which has only been peeked at so far.
async fn reply(tcp: &mut TcpStream, used: usize, status: &str, body: &str) -> Result<()> {
    tcp.read_exact(&mut vec![0; used]).await?;
    let text = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:; frame-ancestors 'none'\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    tcp.write_all(text.as_bytes()).await?;
    Ok(tcp.shutdown().await?)
}

fn start_browser(what: &Path) -> Result<()> {
    let (program, args): (_, &[&str]) = if cfg!(windows) {
        ("rundll32", &["url.dll,FileProtocolHandler"])
    } else if cfg!(target_os = "macos") {
        ("open", &[])
    } else {
        ("xdg-open", &[])
    };
    std::process::Command::new(program)
        .args(args)
        .arg(what)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_found_whatever_their_case() {
        let h = "GET / HTTP/1.1\r\nHOST: 127.0.0.1:5\r\nOrigin: http://evil\r\n\r\n";
        assert_eq!(header(h, "host"), Some("127.0.0.1:5"));
        assert_eq!(header(h, "upgrade"), None);
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
    }
}
