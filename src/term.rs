//! Interactive terminals that stay open on the host when the viewer drops off.

use std::{
    collections::{HashMap, VecDeque},
    io::{Read, Write},
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

use anyhow::Result;
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::watch;

use crate::{
    config,
    tree::{Rest, Tree},
};

const HISTORY: usize = 512 * 1024;

pub struct Term {
    owner: String,
    /// None once closed. On Windows nothing else ends the reading of it.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Box<dyn Write + Send>>,
    tree: Tree,
    /// Busy stopping it, once that was asked.
    killer: Mutex<Option<JoinHandle<()>>>,
    /// After it could not be stopped.
    rest: Rest,
    out: Mutex<Output>,
    /// (total bytes ever printed, exit code once closed)
    state: watch::Sender<(u64, Option<i32>)>,
}

#[derive(Default)]
struct Output {
    recent: VecDeque<u8>,
    end: u64,
}

impl Term {
    pub fn watch(&self) -> watch::Receiver<(u64, Option<i32>)> {
        self.state.subscribe()
    }

    /// Output after position `from`, and the position it really starts at
    /// (later than asked if that history has scrolled away).
    pub fn read(&self, from: u64) -> (u64, Vec<u8>) {
        let o = self.out.lock().unwrap();
        let start = o.end - o.recent.len() as u64;
        let from = from.clamp(start, o.end);
        let skip = (from - start) as usize;
        (from, o.recent.iter().skip(skip).copied().collect())
    }

    pub fn write(&self, data: &[u8]) -> Result<()> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(data)?;
        Ok(w.flush()?)
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        match &*self.master.lock().unwrap() {
            Some(m) => m.resize(size(cols, rows)),
            None => Ok(()),
        }
    }

    /// The shell and all it runs, even if they ignore the polite request.
    fn kill(self: &Arc<Self>) {
        let mut killer = self.killer.lock().unwrap();
        if killer.as_ref().is_none_or(|k| k.is_finished()) {
            let t = self.clone();
            *killer = Some(std::thread::spawn(move || {
                t.rest.note(t.tree.stop());
            }));
        }
    }
}

/// Leave out "where is the cursor?". When old output is shown again, the
/// viewer's terminal would answer, and the answer would arrive as typing.
pub fn without_questions(data: &[u8]) -> Vec<u8> {
    const ASK: &[u8] = b"\x1b[6n";
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while let Some(at) = rest.windows(ASK.len()).position(|w| w == ASK) {
        out.extend(&rest[..at]);
        rest = &rest[at + ASK.len()..];
    }
    out.extend(rest);
    out
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(1, 1000),
        cols: cols.clamp(1, 1000),
        pixel_width: 0,
        pixel_height: 0,
    }
}

#[derive(Default)]
pub struct Terms(Arc<Mutex<Sessions>>);

#[derive(Default)]
struct Sessions {
    /// Keyed by the owning device and the session name.
    open: HashMap<(String, String), Arc<Term>>,
    /// The shell has ended, but what it ran is still being stopped.
    ending: Vec<Arc<Term>>,
}

impl Terms {
    pub fn kill_where(&self, gone: impl Fn(&str) -> bool) {
        for t in self.0.lock().unwrap().open.values() {
            if gone(&t.owner) && !t.rest.needed() {
                t.kill();
            }
        }
    }

    /// Stop everything and wait until it has really ended.
    pub async fn end(&self) {
        let all: Vec<_> = {
            let s = self.0.lock().unwrap();
            s.open.values().for_each(Term::kill);
            s.open.values().chain(&s.ending).cloned().collect()
        };
        for t in all {
            let _ = t.watch().wait_for(|s| s.1.is_some()).await;
        }
    }

    /// Join the named session, starting it if needed.
    pub fn open(&self, owner: &str, name: &str, cols: u16, rows: u16) -> Result<Arc<Term>> {
        let slot = (owner.to_string(), name.to_string());
        let mut all = self.0.lock().unwrap();
        if let Some(t) = all.open.get(&slot) {
            t.resize(cols, rows)?;
            return Ok(t.clone());
        }
        let pair = native_pty_system().openpty(size(cols, rows))?;
        let mut cmd = if cfg!(windows) {
            CommandBuilder::new("powershell.exe")
        } else {
            CommandBuilder::new_default_prog()
        };
        cmd.cwd(config::user_home()?);
        cmd.env("TERM", "xterm-256color");
        for (name, value) in crate::desktop::display_env() {
            cmd.env(name, value);
        }
        let mut child = pair.slave.spawn_command(cmd)?;
        let tree = match Tree::terminal(&*child) {
            Ok(t) => t,
            Err(e) => {
                let _ = child.kill();
                return Err(e.into());
            }
        };
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let term = Arc::new(Term {
            owner: owner.into(),
            writer: Mutex::new(pair.master.take_writer()?),
            master: Mutex::new(Some(pair.master)),
            tree,
            killer: Mutex::default(),
            rest: Rest::default(),
            out: Mutex::default(),
            state: watch::Sender::new((0, None)),
        });
        all.open.insert(slot.clone(), term.clone());

        // A new Windows terminal first asks where the cursor is, and does
        // nothing until it is told. Answer here: the viewer may be far away.
        let mut asks = cfg!(windows);
        if asks {
            term.write(b"\x1b[1;1R")?;
        }
        let t = term.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let mut new = buf[..n].to_vec();
                if std::mem::take(&mut asks) {
                    new = without_questions(&new);
                }
                let mut o = t.out.lock().unwrap();
                o.recent.extend(&new);
                let extra = o.recent.len().saturating_sub(HISTORY);
                o.recent.drain(..extra);
                o.end += new.len() as u64;
                let end = o.end;
                drop(o);
                t.state.send_modify(|s| s.0 = end);
            }
        });
        // Wait on the shell itself: on Windows the reader above does not end
        // until the terminal is closed.
        let (t, sessions) = (term.clone(), self.0.clone());
        std::thread::spawn(move || {
            t.tree.wait();
            if cfg!(windows) {
                let _ = child.wait();
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            {
                let mut s = sessions.lock().unwrap();
                s.open.remove(&slot);
                s.ending.push(t.clone());
            }
            // From here on nobody can ask to stop it. See `Tree` for why this
            // comes before taking note of the end.
            let killer = t.killer.lock().unwrap().take();
            if let Some(k) = killer {
                let _ = k.join();
            }
            let code = child.wait().map(|s| s.exit_code() as i32).unwrap_or(1);
            t.state.send_modify(|s| s.1 = Some(code));
            let mut s = sessions.lock().unwrap();
            s.ending.retain(|e| !Arc::ptr_eq(e, &t));
            drop(s);
            drop(t.master.lock().unwrap().take());
        });
        Ok(term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_questions_are_not_asked_again() {
        assert_eq!(without_questions(b"\x1b[6na\x1b[6nb\x1b[6"), b"ab\x1b[6");
        assert_eq!(without_questions(b""), b"");
    }

    #[test]
    fn a_terminal_belongs_to_one_device() {
        let all = Terms::default();
        let a = all.open("a", "main", 80, 24).unwrap();
        let b = all.open("b", "main", 80, 24).unwrap();
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a, &all.open("a", "main", 80, 24).unwrap()));
        all.kill_where(|_| true);
    }

    /// The shell ends at once, and what it started ignores that.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_end_waits_for_what_a_stopped_shell_left() {
        let note = format!("llmrc-term-{}", std::process::id());
        let note = std::env::temp_dir().join(note);
        let all = Terms::default();
        let t = all.open("a", "main", 80, 24).unwrap();
        let line = format!(
            "sh -c 'trap \"\" HUP; echo $$ > {}; while :; do sleep 0.1; done' &\r",
            note.display()
        );
        t.write(line.as_bytes()).unwrap();
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(20));
        let pid: i32 = loop {
            let said = std::fs::read_to_string(&note).unwrap_or_default();
            if let Some(pid) = said.strip_suffix('\n') {
                break pid.parse().unwrap();
            }
            pause().await;
        };
        std::fs::remove_file(&note).unwrap();
        // SAFETY: asks whether there is such a process, and no more.
        let lives = || unsafe { libc::kill(pid, 0) } == 0;
        all.kill_where(|_| true);
        while !all.0.lock().unwrap().open.is_empty() {
            pause().await;
        }
        assert!(lives());
        all.end().await;
        // The system may take a moment to take note of it.
        for _ in 0..20 {
            if !lives() {
                return;
            }
            pause().await;
        }
        panic!("it outlived the end");
    }

    #[test]
    fn a_closed_terminal_is_forgotten() {
        let all = Terms::default();
        let t = all.open("a", "main", 80, 24).unwrap();
        t.write(b"exit\r").unwrap();
        let left = Arc::downgrade(&t);
        drop(t);
        // Starting PowerShell can be very slow.
        for _ in 0..600 {
            if left.strong_count() == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        panic!("something still holds on to it");
    }
}
