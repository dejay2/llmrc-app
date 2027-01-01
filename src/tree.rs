//! A command with everything it started, so that all of it can be stopped
//! together, even after the command itself has ended.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// Something that could not be stopped, such as what runs as another user, is
/// left alone for a while, and longer each time, unless somebody asks for it.
#[derive(Default)]
pub struct Rest(Mutex<Option<(Instant, Duration)>>);

impl Rest {
    pub fn needed(&self) -> bool {
        let last = *self.0.lock().unwrap();
        last.is_some_and(|(from, long)| from.elapsed() < long)
    }

    /// What came of the last try.
    pub fn note(&self, stopped: bool) {
        let mut last = self.0.lock().unwrap();
        *last = (!stopped).then(|| {
            let long = last.map_or(Duration::from_secs(5), |(_, long)| long * 2);
            (Instant::now(), long.min(Duration::from_secs(300)))
        });
    }
}

impl Tree {
    /// Wait until all of it has ended, at most this long. Returns whether it has.
    pub fn ends(&self, within: Duration) -> bool {
        let end = Instant::now() + within;
        let mut pause = Duration::from_millis(25);
        while self.lives(Duration::ZERO) {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_millis(200));
        }
        true
    }

    /// Ask all of it to end, and force what has not after two seconds.
    /// Returns whether everything is gone.
    pub fn stop(&self) -> bool {
        self.ask();
        if self.ends(Duration::from_secs(2)) {
            return true;
        }
        // More than once, as it can start something new in between.
        for _ in 0..10 {
            self.kill();
            if self.ends(Duration::from_millis(100)) {
                return true;
            }
        }
        false
    }
}

/// The system gives the number of a process to another one once its parent has
/// taken note of its end. So that a signal never reaches a stranger, our callers
/// do that last: after they have finished with the `Tree`.
#[cfg(unix)]
mod imp {
    use std::{
        io::{Error, ErrorKind, Result},
        os::unix::process::ExitStatusExt,
        process::ExitStatus,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    /// All that runs: the number of each process, and of its session.
    type All = Vec<(i32, i32)>;

    /// Looking through all that runs takes a while, and many may want to know at
    /// the same moment. So they share one look.
    #[derive(Default)]
    struct Seen(Mutex<Option<(Instant, Arc<All>)>>);

    static SEEN: Seen = Seen(Mutex::new(None));

    impl Seen {
        /// From a look that began at this moment or later.
        fn since(&self, when: Instant) -> Arc<All> {
            let mut last = self.0.lock().unwrap();
            match &*last {
                Some((began, all)) if *began >= when => all.clone(),
                _ => {
                    let began = Instant::now();
                    let all = Arc::new(look());
                    *last = Some((began, all.clone()));
                    all
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn look() -> All {
        let session = |pid: i32| -> Option<i32> {
            let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
            // "pid (name) state parent group session ...", and the name can
            // hold anything.
            let name = stat.iter().rposition(|b| *b == b')')?;
            let rest = String::from_utf8_lossy(&stat[name + 1..]).into_owned();
            let f: Vec<&str> = rest.split_whitespace().take(4).collect();
            let over = matches!(*f.first()?, "Z" | "X");
            f.get(3)?.parse().ok().filter(|_| !over)
        };
        let all = std::fs::read_dir("/proc").into_iter().flatten().flatten();
        all.filter_map(|f| f.file_name().to_str()?.parse().ok())
            .filter_map(|pid| Some((pid, session(pid)?)))
            .collect()
    }

    #[cfg(not(target_os = "linux"))]
    fn look() -> All {
        // SAFETY: the first call only counts. The second fills at most the
        // room we say there is. The last takes and returns a number.
        unsafe {
            let room = libc::proc_listallpids(std::ptr::null_mut(), 0).max(0) as usize + 64;
            let mut all = vec![0i32; room];
            let n = libc::proc_listallpids(all.as_mut_ptr().cast(), (room * 4) as i32);
            all.truncate(n.max(0) as usize);
            let all = all.into_iter().filter(|pid| *pid > 0);
            all.map(|pid| (pid, libc::getsid(pid))).collect()
        }
    }

    pub struct Tree {
        /// The first process. It leads a session, which all others are known by:
        /// a shell in a terminal gives each job a group of its own, and so does
        /// `timeout`. Only what starts a new session is out of our sight.
        first: i32,
        born: Instant,
        /// The usual request to end.
        polite: i32,
    }

    /// Start it as the leader of a new session, as a terminal does. It then also
    /// has no part in the terminal this program was started from.
    pub fn own_session(cmd: &mut tokio::process::Command) {
        let new = || {
            // SAFETY: takes no memory, and may be called in a new process.
            if unsafe { libc::setsid() } == -1 {
                return Err(Error::last_os_error());
            }
            Ok(())
        };
        // SAFETY: `new` does nothing but that one call.
        unsafe { cmd.pre_exec(new) };
    }

    impl Tree {
        /// It must have been started with `own_session`.
        pub fn command(child: &tokio::process::Child) -> Result<Self> {
            Self::of(child.id(), libc::SIGTERM)
        }

        pub fn terminal(child: &dyn portable_pty::Child) -> Result<Self> {
            // A shell in a terminal ignores the usual request.
            Self::of(child.process_id(), libc::SIGHUP)
        }

        fn of(pid: Option<u32>, polite: i32) -> Result<Self> {
            let first = pid.and_then(|p| i32::try_from(p).ok());
            Ok(Tree {
                first: first.ok_or_else(|| Error::other("the new process has no number"))?,
                born: Instant::now(),
                polite,
            })
        }

        /// How the first process ended, leaving the note for its parent.
        fn ended(&self, wait: bool) -> Result<Option<ExitStatus>> {
            let how = libc::WEXITED | libc::WNOWAIT | if wait { 0 } else { libc::WNOHANG };
            // SAFETY: the kernel fills the struct we pass, and the result is
            // checked before it is read.
            unsafe {
                let mut i: libc::siginfo_t = std::mem::zeroed();
                while libc::waitid(libc::P_PID, self.first as libc::id_t, &mut i, how) != 0 {
                    let e = Error::last_os_error();
                    if e.kind() != ErrorKind::Interrupted {
                        return Err(e);
                    }
                }
                if i.si_signo == 0 {
                    return Ok(None); // still running
                }
                Ok(Some(ExitStatus::from_raw(
                    if i.si_code == libc::CLD_EXITED {
                        (i.si_status() & 0xff) << 8
                    } else {
                        i.si_status()
                    },
                )))
            }
        }

        /// Wait for the first process.
        pub async fn first(&self, _: &mut tokio::process::Child) -> Result<ExitStatus> {
            use tokio::signal::unix::{SignalKind, signal};
            let mut news = signal(SignalKind::child())?;
            loop {
                if let Some(s) = self.ended(false)? {
                    return Ok(s);
                }
                news.recv().await;
            }
        }

        /// The same, for a thread.
        pub fn wait(&self) {
            // An error means that there is nothing to wait for.
            let _ = self.ended(true);
        }

        /// Not those that have ended but that nobody took note of.
        fn members(&self, since: Instant) -> Vec<i32> {
            // What was seen before it started says nothing about it.
            let all = SEEN.since(since.max(self.born));
            let mut ours: Vec<i32> = all
                .iter()
                .filter(|(_, session)| *session == self.first)
                .map(|(pid, _)| *pid)
                .collect();
            if ours.contains(&self.first) && !matches!(self.ended(false), Ok(None)) {
                ours.retain(|pid| *pid != self.first);
            }
            ours
        }

        /// As it is now, or was at most this long ago.
        pub fn lives(&self, ago: Duration) -> bool {
            let now = Instant::now();
            !self.members(now.checked_sub(ago).unwrap_or(now)).is_empty()
        }

        fn signal(&self, s: i32) {
            // First its own group, all at once: else a shell could go on with
            // its next step because this one was ended. The number stays taken
            // while we have not taken note of the end.
            // SAFETY: a plain signal; no memory involved. It fails if nothing is
            // left of the group, or nothing is ours. `lives` tells.
            unsafe { libc::kill(-self.first, s) };
            for pid in self.members(Instant::now()) {
                // SAFETY: takes and returns a number.
                if unsafe { libc::getpgid(pid) } != self.first {
                    self.send(pid, s);
                }
            }
        }

        /// The number may have gone to a stranger since we looked. So first take
        /// hold of whoever has it now, and only then check who that is.
        #[cfg(target_os = "linux")]
        fn send(&self, pid: i32, s: i32) {
            use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
            // SAFETY: the calls take numbers, the new descriptor is ours alone,
            // and no details of the signal are passed.
            unsafe {
                let fd = libc::syscall(libc::SYS_pidfd_open, pid, 0);
                let held = (fd >= 0).then(|| OwnedFd::from_raw_fd(fd as i32));
                if libc::getsid(pid) != self.first {
                    return;
                }
                match held {
                    Some(h) => {
                        let none = std::ptr::null::<libc::siginfo_t>();
                        libc::syscall(libc::SYS_pidfd_send_signal, h.as_raw_fd(), s, none, 0);
                    }
                    // Linux before 5.3 cannot do that.
                    None => {
                        libc::kill(pid, s);
                    }
                }
            }
        }

        /// The number may have gone to a stranger since we looked. macOS has no
        /// way to take hold of a process, so look again just before.
        #[cfg(not(target_os = "linux"))]
        fn send(&self, pid: i32, s: i32) {
            // SAFETY: both take and return numbers.
            unsafe {
                if libc::getsid(pid) == self.first {
                    libc::kill(pid, s);
                }
            }
        }

        pub fn ask(&self) {
            self.signal(self.polite);
        }

        pub fn kill(&self) {
            self.signal(libc::SIGKILL);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn many_share_one_look_but_never_an_old_one() {
            let seen = Seen::default();
            let asked = Instant::now();
            let first = seen.since(asked);
            let me = std::process::id() as i32;
            assert!(first.iter().any(|(pid, _)| *pid == me));
            assert!(Arc::ptr_eq(&first, &seen.since(asked)));
            assert!(!Arc::ptr_eq(&first, &seen.since(Instant::now())));
        }

        /// As if its number had gone to somebody else.
        #[test]
        fn a_stranger_gets_no_signal() {
            let mut other = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            // It is in our session, and leads none.
            let tree = Tree::of(Some(other.id()), libc::SIGTERM).unwrap();
            tree.send(other.id() as i32, libc::SIGKILL);
            std::thread::sleep(Duration::from_millis(100));
            assert!(other.try_wait().unwrap().is_none());
            other.kill().unwrap();
            other.wait().unwrap();
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        io::{Error, Result},
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::ExitStatus,
        ptr::null,
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::{JobObjects::*, Threading::WaitForSingleObject},
    };

    /// What a process in a job starts is in that job too.
    pub struct Tree(OwnedHandle);

    impl Tree {
        /// Ends with us, however we end: our handle to the job is the only one.
        pub fn command(child: &tokio::process::Child) -> Result<Self> {
            Self::of(child.raw_handle(), JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
        }

        /// Programs opened from a terminal stay when it is closed with `exit`.
        pub fn terminal(child: &dyn portable_pty::Child) -> Result<Self> {
            Self::of(child.as_raw_handle(), 0)
        }

        /// A new process takes far longer to start another one than we need to
        /// put it in the job.
        fn of(process: Option<RawHandle>, limits: JOB_OBJECT_LIMIT) -> Result<Self> {
            let process = process.ok_or_else(|| Error::other("the new process has no handle"))?;
            // SAFETY: results are checked, the struct is plain data of the size
            // we say, and the handle to the process is open.
            unsafe {
                let job = CreateJobObjectW(null(), null());
                if job.is_null() {
                    return Err(Error::last_os_error());
                }
                let job = OwnedHandle::from_raw_handle(job);
                let mut i: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                // A program that means to outlive us can ask for it.
                i.BasicLimitInformation.LimitFlags = limits | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let size = size_of_val(&i) as u32;
                let (h, i) = (job.as_raw_handle(), (&raw const i).cast());
                if SetInformationJobObject(h, JobObjectExtendedLimitInformation, i, size) == 0 {
                    return Err(Error::last_os_error());
                }
                if AssignProcessToJobObject(h, process) == 0 {
                    let e = Error::last_os_error();
                    // Fine if it has ended already.
                    if WaitForSingleObject(process, 0) != WAIT_OBJECT_0 {
                        return Err(e);
                    }
                }
                Ok(Tree(job))
            }
        }

        /// Wait for the first process.
        pub async fn first(&self, child: &mut tokio::process::Child) -> Result<ExitStatus> {
            child.wait().await
        }

        /// Only needed on the other systems.
        pub fn wait(&self) {}

        /// As it is now, which costs nothing here.
        pub fn lives(&self, _ago: Duration) -> bool {
            // SAFETY: the call fills the struct we pass, and is checked.
            unsafe {
                let mut i: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
                let size = size_of_val(&i) as u32;
                let ok = QueryInformationJobObject(
                    self.0.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&raw mut i).cast(),
                    size,
                    std::ptr::null_mut(),
                );
                ok != 0 && i.ActiveProcesses > 0
            }
        }

        /// There is no polite way that all programs understand.
        pub fn ask(&self) {
            self.kill();
        }

        pub fn kill(&self) {
            // SAFETY: our own job. Whether it worked, `lives` tells.
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 137) };
        }
    }
}

pub use imp::Tree;
#[cfg(unix)]
pub use imp::own_session;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_cannot_be_stopped_is_left_alone_for_longer_each_time() {
        let rest = Rest::default();
        let long = || rest.0.lock().unwrap().unwrap().1.as_secs();
        assert!(!rest.needed());
        rest.note(false);
        assert!(rest.needed());
        assert_eq!(long(), 5);
        rest.note(false);
        assert_eq!(long(), 10);
        for _ in 0..20 {
            rest.note(false);
        }
        assert_eq!(long(), 300);
        rest.note(true);
        assert!(!rest.needed());
    }
}
