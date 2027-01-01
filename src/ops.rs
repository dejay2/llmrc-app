//! Commands that outlive the connection that started them.
//!
//! The caller picks the id. If the link drops it asks for the same id again
//! and carries on from the last byte it saw, so nothing is lost or run twice.

use std::{
    collections::HashMap,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{Read, Seek, SeekFrom, Write},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{Notify, watch},
};

use crate::{
    config,
    proto::*,
    tree::{Rest, Tree},
};

/// Output kept per command. Past this the command is stopped rather than
/// silently losing output or filling the disk.
const MAX_LOG: u64 = 1 << 30;
const KEEP_FINISHED: Duration = Duration::from_secs(3600);
/// Commands of one device that run, or left something running. Each is watched,
/// so that it can be stopped.
const MAX_RUNNING: usize = 100;

pub const STDOUT: u8 = 1;
pub const STDERR: u8 = 2;

#[derive(Clone, Default)]
pub struct State {
    pub len: u64,
    pub exit: Option<Exit>,
    /// Nothing it started is running any more.
    pub gone: bool,
}

pub struct Op {
    pub owner: String,
    pub label: String,
    pub started: u64,
    path: PathBuf,
    log: Mutex<File>,
    state: watch::Sender<State>,
    kill: Notify,
    /// After it could not be stopped.
    rest: Rest,
    /// Why the output stopped being saved, if it did.
    broken: Mutex<Option<String>>,
    /// Tells a repeat of the same request from a clash of ids.
    spawn: u64,
    finished: Mutex<Option<Instant>>,
}

impl Op {
    fn record(&self, stream: u8, data: &[u8]) -> Result<()> {
        let mut log = self.log.lock().unwrap();
        let mut broken = self.broken.lock().unwrap();
        if broken.is_some() {
            anyhow::bail!("no longer saving output");
        }
        let len = self.state.borrow().len;
        if len > MAX_LOG {
            *broken = Some("stopped: more than 1 GB of output".into());
            anyhow::bail!("too much output");
        }
        let piece = [&[stream], &(data.len() as u32).to_be_bytes()[..], data].concat();
        if let Err(e) = log.write_all(&piece) {
            *broken = Some(format!("stopped: its output could not be saved: {e}"));
            return Err(e.into());
        }
        self.state
            .send_modify(|s| s.len = len + 5 + data.len() as u64);
        Ok(())
    }

    pub fn watch(&self) -> watch::Receiver<State> {
        self.state.subscribe()
    }

    pub fn read(&self, from: u64, max: usize) -> Result<Vec<u8>> {
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(from))?;
        let have = self.state.borrow().len.saturating_sub(from);
        let mut buf = vec![0; (have as usize).min(max)];
        f.read_exact(&mut buf)?;
        Ok(buf)
    }

    pub fn kill(&self) {
        self.kill.notify_one();
    }

    /// Stop it at once, and then wait to see what became of that.
    pub fn stop(self: Arc<Self>) -> impl Future<Output = Killed> {
        let mut state = self.watch();
        let over = state.borrow_and_update().gone;
        if !over {
            self.kill();
        }
        async move {
            if over {
                return Killed::Nothing;
            }
            let gone = state.wait_for(|s| s.gone);
            match tokio::time::timeout(Duration::from_secs(8), gone).await {
                Ok(Ok(_)) => Killed::Stopped,
                _ => Killed::StillRunning,
            }
        }
    }
}

pub struct Ops {
    dir: PathBuf,
    all: Mutex<HashMap<String, Arc<Op>>>,
}

impl Ops {
    /// `dir` holds the saved output. Leftovers from an earlier run cannot be
    /// resumed, so clear them.
    pub fn new(dir: PathBuf) -> Result<Self> {
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        config::create_private_dir(&dir)?;
        Ok(Self {
            dir,
            all: Mutex::default(),
        })
    }

    /// Stop everything and wait until it has really ended.
    pub async fn end(&self) {
        let all: Vec<_> = self.all.lock().unwrap().values().cloned().collect();
        for op in &all {
            op.kill();
        }
        for op in all {
            // An error here means the command's own task is gone: also ended.
            let _ = op.watch().wait_for(|s| s.gone).await;
        }
    }

    pub fn get(&self, id: &str, owner: &str) -> Result<Arc<Op>> {
        self.all
            .lock()
            .unwrap()
            .get(id)
            .filter(|o| o.owner == owner)
            .cloned()
            .ok_or_else(|| {
                fail(
                    "UNKNOWN_OP",
                    format!("no command {id:?} here. If it was running, the host has restarted since and its result is unknown"),
                )
            })
    }

    pub fn list(&self, owner: &str) -> Vec<OpInfo> {
        let mut v: Vec<_> = self
            .all
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, o)| o.owner == owner)
            .map(|(id, o)| {
                let now = o.state.borrow();
                OpInfo {
                    op: id.clone(),
                    label: o.label.clone(),
                    started: o.started,
                    left: now.exit.is_some() && !now.gone,
                    exit: now.exit.clone(),
                }
            })
            .collect();
        v.sort_by_key(|o| o.started);
        v
    }

    /// Stop commands belonging to devices that are no longer welcome. Called
    /// again and again, for as long as they are not.
    pub fn kill_where(&self, gone: impl Fn(&str) -> bool) {
        for o in self.all.lock().unwrap().values() {
            if gone(&o.owner) && !o.rest.needed() {
                o.kill();
            }
        }
    }

    pub fn tidy(&self) {
        self.all.lock().unwrap().retain(|_, o| {
            let old = o
                .finished
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() > KEEP_FINISHED);
            if old {
                let _ = std::fs::remove_file(&o.path);
            }
            !old
        });
    }

    /// Start the command, or return the one already known by this id.
    pub fn start(&self, id: &str, owner: &str, spawn: Spawn) -> Result<Arc<Op>> {
        if id.is_empty() || id.len() > 32 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(fail("BAD_REQUEST", "bad command id"));
        }
        // Held until the entry is in place, so two identical requests cannot
        // both start the command.
        let mut all = self.all.lock().unwrap();
        let mut hash = DefaultHasher::new();
        spawn.hash(&mut hash);
        let hash = hash.finish();
        if let Some(op) = all.get(id) {
            return if op.owner == owner && op.spawn == hash {
                Ok(op.clone())
            } else {
                Err(fail("BAD_REQUEST", "that command id is taken"))
            };
        }

        let running = |o: &&Arc<Op>| o.owner == owner && o.finished.lock().unwrap().is_none();
        if all.values().filter(running).count() >= MAX_RUNNING {
            return Err(fail(
                "TOO_MANY",
                format!(
                    "{MAX_RUNNING} of your commands are still running there, or left something running. Stop some first: llmrc op <computer> lists them"
                ),
            ));
        }

        let mut cmd = command(&spawn.cmd)?;
        let cwd = match &spawn.cwd {
            Some(d) => crate::files::expand(d)?,
            None => config::user_home()?,
        };
        if !cwd.is_dir() {
            return Err(fail(
                "NO_SUCH_FOLDER",
                format!("{} is not a folder", cwd.display()),
            ));
        }
        cmd.current_dir(cwd)
            .envs(crate::desktop::display_env())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if spawn.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        #[cfg(unix)]
        crate::tree::own_session(&mut cmd);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // no pop-up console window

        let path = self.dir.join(id);
        let log = config::private_file(&path, false)?;
        let mut child = cmd
            .spawn()
            .map_err(|e| fail("CANNOT_START", format!("{}: {e}", spawn.label())))?;
        let tree = match Tree::command(&child) {
            Ok(t) => Arc::new(t),
            Err(e) => {
                // Without this we could not stop it later.
                let _ = child.start_kill();
                return Err(fail("CANNOT_START", format!("{}: {e}", spawn.label())));
            }
        };

        let op = Arc::new(Op {
            owner: owner.into(),
            label: spawn.label(),
            started: config::now(),
            path,
            log: Mutex::new(log),
            state: watch::Sender::new(State::default()),
            kill: Notify::new(),
            rest: Rest::default(),
            broken: Mutex::default(),
            spawn: hash,
            finished: Mutex::new(None),
        });
        all.insert(id.into(), op.clone());
        drop(all);

        if let (Some(data), Some(mut pipe)) = (spawn.stdin, child.stdin.take()) {
            tokio::spawn(async move {
                // A command may stop reading early; that is its choice.
                let _ = pipe.write_all(&data).await;
            });
        }
        let out = tokio::spawn(pump(op.clone(), STDOUT, child.stdout.take()));
        let err = tokio::spawn(pump(op.clone(), STDERR, child.stderr.take()));

        let handle = op.clone();
        tokio::spawn(async move {
            let limit = async {
                match spawn.timeout {
                    Some(t) => tokio::time::sleep(Duration::from_secs(t)).await,
                    None => std::future::pending().await,
                }
            };
            let mut stopped = true;
            let mut exit = tokio::select! {
                r = tree.first(&mut child) => exit_of(r),
                _ = limit => {
                    stopped = stop(&op, &tree).await;
                    Exit { code: 124, note: Some(format!("stopped after the {}s time limit", spawn.timeout.unwrap_or(0))) }
                }
                _ = op.kill.notified() => {
                    stopped = stop(&op, &tree).await;
                    let note = op.broken.lock().unwrap().clone();
                    Exit { code: 137, note: Some(note.unwrap_or("stopped on request".into())) }
                }
            };
            // Background programs can keep the pipes open for ever, so give
            // late output a moment and then call it finished.
            let drained =
                tokio::time::timeout(Duration::from_secs(2), async { (out.await, err.await) })
                    .await;
            match drained {
                Ok((Ok(Ok(())), Ok(Ok(())))) => {}
                Ok(_) if exit.note.is_none() => {
                    exit.note = Some("some output could not be saved".into());
                }
                _ => {}
            }
            // What is about to end by itself is not worth mentioning.
            if !ends(&tree, Duration::from_millis(500)).await {
                if !stopped {
                    exit.note = Some("could not be stopped: some of it is still running".into());
                } else if exit.note.is_none() {
                    exit.note = Some("finished, but a program it started is still running".into());
                }
            }
            op.state.send_modify(|s| s.exit = Some(exit));
            // Keep hold of what it left behind, so that it can still be stopped.
            while left(&tree).await {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = op.kill.notified() => {
                        stop(&op, &tree).await;
                    }
                }
            }
            drop(tree);
            let _ = child.wait().await;
            *op.finished.lock().unwrap() = Some(Instant::now());
            op.state.send_modify(|s| s.gone = true);
        });
        Ok(handle)
    }
}

/// On a thread of its own, as it has to look through all that is running. Not
/// one that tokio shares out: others may have taken all of those, and then
/// nothing could be stopped.
async fn on_a_thread(work: impl FnOnce() -> bool + Send + 'static) -> bool {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let started = std::thread::Builder::new().spawn(move || {
        let _ = tx.send(work());
    });
    started.is_ok() && rx.await.unwrap_or(false)
}

async fn ends(tree: &Arc<Tree>, within: Duration) -> bool {
    let t = tree.clone();
    on_a_thread(move || t.ends(within)).await
}

/// Whether any of it was still there a moment ago. All that wait for the end of
/// something share one look at what runs.
async fn left(tree: &Arc<Tree>) -> bool {
    let t = tree.clone();
    !on_a_thread(move || !t.lives(Duration::from_secs(1))).await
}

async fn stop(op: &Op, tree: &Arc<Tree>) -> bool {
    let t = tree.clone();
    let stopped = on_a_thread(move || t.stop()).await;
    op.rest.note(stopped);
    stopped
}

async fn pump(op: Arc<Op>, stream: u8, from: Option<impl AsyncRead + Unpin>) -> Result<()> {
    let copy = async {
        let mut from = from.context("no pipe")?;
        let mut buf = vec![0; MAX_PIECE];
        loop {
            match from.read(&mut buf).await? {
                0 => return Ok(()),
                n => op.record(stream, &buf[..n])?,
            }
        }
    };
    let done = copy.await;
    if done.is_err() {
        // With nobody reading, the command would wait for ever.
        op.kill();
    }
    done
}

fn exit_of(r: std::io::Result<std::process::ExitStatus>) -> Exit {
    match r {
        Ok(s) => {
            if let Some(code) = s.code() {
                return Exit { code, note: None };
            }
            #[cfg(unix)]
            if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&s) {
                return Exit {
                    code: 128 + sig,
                    note: Some(format!("ended by signal {sig}")),
                };
            }
            Exit {
                code: 1,
                note: Some("ended without an exit code".into()),
            }
        }
        Err(e) => Exit {
            code: 1,
            note: Some(format!("lost track of the command: {e}")),
        },
    }
}

fn command(cmd: &[String]) -> Result<Command> {
    match cmd {
        [] => Err(fail("BAD_REQUEST", "no command given")),
        [line] => Ok(shell_line(line)),
        [program, args @ ..] => {
            let mut c = Command::new(program);
            c.args(args);
            Ok(c)
        }
    }
}

#[cfg(unix)]
fn shell_line(line: &str) -> Command {
    // A login shell, so tools the user installed are on the PATH.
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| std::path::Path::new(s).exists());
    let mut c = Command::new(shell.as_deref().unwrap_or("/bin/sh"));
    c.args(["-l", "-c", line]);
    c
}

#[cfg(windows)]
fn shell_line(line: &str) -> Command {
    // The line stands on its own, not inside a block, so that `$input` still
    // means what was sent with --stdin. Its last command decides. PowerShell
    // also counts a program as failed for writing to an error output that was
    // redirected with `2>&1`, which says nothing.
    let script = format!(
        "$ProgressPreference='SilentlyContinue'\n\
         [Console]::OutputEncoding=[Text.Encoding]::UTF8\n\
         $global:LASTEXITCODE=$null\n\
         {line}\n\
         if ($?) {{ exit 0 }}\n\
         if ($LASTEXITCODE) {{ exit $LASTEXITCODE }}\n\
         if ($LASTEXITCODE -eq 0 -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*') {{ exit 0 }}\n\
         exit 1\n"
    );
    let mut c = Command::new("powershell.exe");
    c.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    c
}

/// Turns the saved log back into (stream, bytes) pieces as it arrives.
#[derive(Default)]
pub struct Unpack(Vec<u8>);

impl Unpack {
    pub fn push(
        &mut self,
        data: &[u8],
        mut each: impl FnMut(u8, &[u8]) -> Result<()>,
    ) -> Result<()> {
        self.0.extend_from_slice(data);
        let mut at = 0;
        while self.0.len() - at >= 5 {
            let len = u32::from_be_bytes(self.0[at + 1..at + 5].try_into()?) as usize;
            if len > MAX_PIECE {
                return Err(fail(
                    "BAD_OUTPUT",
                    "that computer sent a piece of output larger than llmrc ever does",
                ));
            }
            if self.0.len() - at - 5 < len {
                break;
            }
            each(self.0[at], &self.0[at + 5..at + 5 + len])?;
            at += 5 + len;
        }
        self.0.drain(..at);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(name: &str) -> Ops {
        let dir = std::env::temp_dir().join(format!("llmrc-ops-{}-{name}", std::process::id()));
        Ops::new(dir).unwrap()
    }

    fn spawn(cmd: &str) -> Spawn {
        Spawn {
            cmd: vec![cmd.into()],
            cwd: None,
            timeout: None,
            stdin: None,
        }
    }

    #[tokio::test]
    async fn an_id_belongs_to_one_device_and_one_command() {
        let all = ops("ids");
        let a = all.start("abc", "me", spawn("echo hi")).unwrap();
        let again = all.start("abc", "me", spawn("echo hi")).unwrap();
        assert!(Arc::ptr_eq(&a, &again), "a repeat must not start it again");
        assert!(all.start("abc", "me", spawn("echo other")).is_err());
        assert!(all.start("abc", "other", spawn("echo hi")).is_err());
        assert!(all.get("abc", "other").is_err());
        assert!(all.list("other").is_empty());
        assert!(all.start("../abc", "me", spawn("echo hi")).is_err());
        all.end().await;
        std::fs::remove_dir_all(&all.dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_command_can_be_stopped_while_all_threads_are_taken() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (done, busy) = std::sync::mpsc::channel::<()>();
        rt.block_on(async {
            tokio::task::spawn_blocking(move || busy.recv());
            let all = ops("threads");
            let op = all.start("abc", "me", spawn("sleep 60")).unwrap();
            assert_eq!(op.stop().await, Killed::Stopped);
            std::fs::remove_dir_all(&all.dir).unwrap();
        });
        drop(done);
    }

    /// Linux has a pretend file that is always full, just for this.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_full_disk_ends_the_command() {
        let all = ops("full");
        std::os::unix::fs::symlink("/dev/full", all.dir.join("abc")).unwrap();
        let op = all.start("abc", "me", spawn("yes")).unwrap();
        let mut state = op.watch();
        let end = state.wait_for(|s| s.exit.is_some());
        let end = tokio::time::timeout(Duration::from_secs(15), end).await;
        let exit = end.expect("it must end").unwrap().exit.clone().unwrap();
        assert_eq!(exit.code, 137);
        assert!(exit.note.unwrap().contains("could not be saved"));
        std::fs::remove_dir_all(&all.dir).unwrap();
    }

    #[tokio::test]
    async fn what_could_not_be_stopped_is_only_tried_again_when_asked() {
        let all = ops("rest");
        let nap = if cfg!(windows) {
            "Start-Sleep 60"
        } else {
            "sleep 60"
        };
        let op = all.start("abc", "me", spawn(nap)).unwrap();
        op.rest.note(false);
        all.kill_where(|_| true);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(op.watch().borrow().exit.is_none());
        assert!(matches!(op.stop().await, Killed::Stopped));
        std::fs::remove_dir_all(&all.dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_device_cannot_run_more_than_can_be_watched() {
        let all = ops("many");
        let nap = || Spawn {
            cmd: vec!["sleep".into(), "60".into()],
            ..spawn("")
        };
        for n in 0..MAX_RUNNING {
            all.start(&format!("a{n}"), "me", nap()).unwrap();
        }
        let e = all.start("more", "me", nap()).err().unwrap();
        assert!(e.to_string().contains("still running"), "{e}");
        // What is known already can be had again, and others have their own.
        let first = all.start("a0", "me", nap()).unwrap();
        all.start("other", "you", nap()).unwrap();
        assert!(matches!(first.stop().await, Killed::Stopped));
        all.start("more", "me", nap()).unwrap();
        all.end().await;
        std::fs::remove_dir_all(&all.dir).unwrap();
    }

    #[test]
    fn unpack_survives_any_split() {
        let mut raw = vec![];
        for (s, d) in [(1u8, "hello"), (2, ""), (1, "world!")] {
            raw.push(s);
            raw.extend((d.len() as u32).to_be_bytes());
            raw.extend(d.as_bytes());
        }
        for step in 1..raw.len() {
            let (mut u, mut got) = (Unpack::default(), vec![]);
            for part in raw.chunks(step) {
                u.push(part, |s, d| {
                    got.push((s, String::from_utf8(d.to_vec())?));
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(
                got,
                [(1, "hello".into()), (2, "".into()), (1, "world!".into())]
            );
        }
    }
}
