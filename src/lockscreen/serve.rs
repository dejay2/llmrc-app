//! The part that always runs, as the system. It reads nothing from the owner's
//! programs: it only lets them in and starts `show`, which does the work in the
//! session on the screen, as no other session can see it.

use std::{
    fs::File,
    io::{self, Read, Write},
    mem::zeroed,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use windows_sys::Win32::{
    Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE},
    Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS,
        TokenPrimary, TokenSessionId,
    },
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX},
    System::{
        JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        },
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
            PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
        Threading::{
            CreateProcessAsUserW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, INFINITE, InitializeProcThreadAttributeList,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
            STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

use super::{client::NAME, facts, rule::No, show, wire::VERSION};
use crate::admin::{
    pipe,
    system::{self, wide},
};

/// So many can look and type at once. Each live view and each command needs
/// two, one for the picture and one for the keys.
const PLACES: u32 = 8;

pub fn run(user: &str) -> Result<()> {
    if !system::is_user(user) {
        bail!("{user:?} is not a user");
    }
    if system::user()? != show::SYSTEM {
        bail!("Windows starts this by itself. To switch it on: llmrc lockscreen on");
    }
    // All are made now and never closed, so nobody else can take the name.
    let places = (0..PLACES)
        .map(|n| place(user, n == 0))
        .collect::<Result<Vec<_>>>()?;
    std::thread::scope(|s| {
        for p in &places {
            s.spawn(|| {
                loop {
                    if let Err(e) = serve(p, user) {
                        eprintln!("{e:#}");
                        // It may pass; do not spin.
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        }
    });
    Ok(())
}

/// One end of the pipe, for one connection at a time.
fn place(user: &str, first: bool) -> Result<File> {
    let first = if first {
        FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        0
    };
    pipe::only_for(user, |rules| {
        // For `show`, which is told exactly which one it gets.
        rules.bInheritHandle = 1;
        // SAFETY: the name ends in a zero, and `rules` are complete. What
        // Windows hands out is ours, and is closed once.
        unsafe {
            let h = CreateNamedPipeW(
                wide(NAME).as_ptr(),
                PIPE_ACCESS_DUPLEX | first,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PLACES,
                1 << 20,
                4096,
                0,
                rules,
            );
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error())
                    .context("cannot listen for llmrc; is another helper running?");
            }
            Ok(File::from_raw_handle(h))
        }
    })?
}

/// One connection, from beginning to end.
fn serve(mut pipe: &File, user: &str) -> Result<()> {
    let h = pipe.as_raw_handle();
    // SAFETY: the pipe is open, and made to wait without an OVERLAPPED.
    let met = unsafe { ConnectNamedPipe(h, null_mut()) } != 0;
    let e = io::Error::last_os_error();
    // They may be quicker than we are. Any other error means that they left
    // again at once.
    if met || e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
        let started = match facts::console() {
            None => Err(No::Changing),
            Some(session) => facts::check(session, user).and_then(|()| {
                start(pipe, session, user).map_err(|e| {
                    eprintln!("{e:#}");
                    No::NotStarted
                })
            }),
        };
        match started {
            Ok(show) => show.wait(),
            Err(no) => {
                // Then until they hang up, or what we said would be lost. They
                // may be gone already.
                if pipe.write_all(&[VERSION, no as u8]).is_ok() {
                    let _ = pipe.read(&mut [0]);
                }
            }
        }
    }
    // SAFETY: as above. Nobody else uses the pipe now: `show` has ended.
    if unsafe { DisconnectNamedPipe(h) } == 0 {
        return Err(io::Error::last_os_error()).context("cannot start afresh");
    }
    Ok(())
}

/// `show`, while it runs. It ends when this does, however this ends.
struct Show {
    program: OwnedHandle,
    _job: OwnedHandle,
}

impl Show {
    fn wait(self) {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(self.program.as_raw_handle(), INFINITE) };
    }
}

/// Ends what is in it when it is closed, also when we are killed. Holds one
/// program, which so cannot start others.
fn job() -> io::Result<OwnedHandle> {
    // SAFETY: what Windows hands out is ours and closed once. All zeroes is how
    // the limits start out, and their size is given.
    unsafe {
        let h = CreateJobObjectW(null(), null());
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(h);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.BasicLimitInformation.ActiveProcessLimit = 1;
        if SetInformationJobObject(
            h,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

/// Our own rights, moved to that session.
fn token(session: u32) -> io::Result<OwnedHandle> {
    let ours = system::token(TOKEN_ALL_ACCESS)?;
    let mut t = null_mut();
    // SAFETY: what Windows hands out is ours and closed once. The size of the
    // number is given.
    unsafe {
        if DuplicateTokenEx(
            ours.as_raw_handle(),
            TOKEN_ALL_ACCESS,
            null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut t,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let moved = OwnedHandle::from_raw_handle(t);
        if SetTokenInformation(
            t,
            TokenSessionId,
            (&raw const session).cast(),
            size_of_val(&session) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(moved)
    }
}

/// What a new program is given besides the usual.
struct Extras(Vec<usize>);

impl Extras {
    fn new(most: u32) -> io::Result<Extras> {
        let mut size = 0;
        // SAFETY: the first call only asks for the size, in bytes. Whole numbers
        // give a list of at least that size a proper start.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), most, 0, &mut size);
            let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
            if InitializeProcThreadAttributeList(list.as_mut_ptr().cast(), most, 0, &mut size) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Extras(list))
        }
    }

    fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.0.as_mut_ptr().cast()
    }

    /// `handle` must stay where it is until the program was started.
    fn add(&mut self, what: u32, handle: &*mut core::ffi::c_void) -> io::Result<()> {
        // SAFETY: the list was made above, and the size is that of one handle.
        let ok = unsafe {
            UpdateProcThreadAttribute(
                self.list(),
                0,
                what as usize,
                (&raw const *handle).cast(),
                size_of_val(handle),
                null_mut(),
                null(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Extras {
    fn drop(&mut self) {
        // SAFETY: made by `new`, and freed once.
        unsafe { DeleteProcThreadAttributeList(self.list()) };
    }
}

fn start(pipe: &File, session: u32, user: &str) -> Result<Show> {
    let program = std::env::current_exe()?;
    let program = program.to_str().context("odd folder name")?;
    // `user` is only digits and dashes: `run` has checked it.
    let mut line = wide(&format!("\"{program}\" lockscreen show --user {user}"));
    let (job, token) = (job()?, token(session).context("cannot enter the session")?);
    let (line_in, in_job) = (pipe.as_raw_handle(), job.as_raw_handle());
    let mut extras = Extras::new(2)?;
    extras.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &line_in)?;
    extras.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &in_job)?;
    let mut desktop = wide(r"winsta0\Winlogon");
    let folder = system::system32()?;
    let folder = wide(folder.to_str().context("odd folder name")?);
    // SAFETY: every text ends in a zero and lives through the call, as do the
    // handles and the list. All zeroes means "as usual" for the rest. What
    // Windows hands out is ours, and is closed once.
    unsafe {
        let mut made: PROCESS_INFORMATION = zeroed();
        let how = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: size_of::<STARTUPINFOEXW>() as u32,
                lpDesktop: desktop.as_mut_ptr(),
                dwFlags: STARTF_USESTDHANDLES,
                hStdInput: line_in,
                ..zeroed()
            },
            lpAttributeList: extras.list(),
        };
        if CreateProcessAsUserW(
            token.as_raw_handle(),
            wide(program).as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS,
            null(),
            folder.as_ptr(),
            &raw const how.StartupInfo,
            &mut made,
        ) == 0
        {
            return Err(io::Error::last_os_error()).context("cannot start in the session");
        }
        drop(OwnedHandle::from_raw_handle(made.hThread));
        Ok(Show {
            program: OwnedHandle::from_raw_handle(made.hProcess),
            _job: job,
        })
    }
}
