//! The lock screen for real: installs the helper as the owner would, locks this
//! computer, looks at it, signs in and removes the helper again.
//!
//! Gives the user who runs this another password, and that one stays. So it
//! runs only where LLMRC_TEST_LOCKSCREEN=1 says that this is all right. Settings
//! of Windows that it changes are put back.
#![cfg(windows)]

use std::{
    fs::File,
    hash::{BuildHasher, RandomState},
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use tokio_tungstenite::tungstenite::{
    Message, WebSocket,
    client::client,
    handshake::client::{Request, generate_key},
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSDisconnectSession,
    WTSGetActiveConsoleSessionId, WTSLogoffSession,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};

const BIN: &str = env!("CARGO_BIN_EXE_llmrc");
const PIPE: &str = r"\\.\pipe\llmrc-lockscreen";
const FOLDER: &str = r"C:\Program Files\llmrc-lockscreen";

// What the helper says first: its version, and 0 or why it refuses.
const READY: [u8; 2] = [1, 0];
const OTHER_USER: u8 = 2;
const UNLOCKED: u8 = 3;
const PROMPT: u8 = 4;
const BAD: u8 = 9;
const PRESSED: u8 = 11;

const LOOK: [u8; 6] = *b"l\0\0\0\0\0";
/// The Shift key, which does nothing by itself.
const SHIFT_DOWN: [u8; 6] = [b'k', 1, 0, 0x10, 0, 0];
const SHIFT_UP: [u8; 6] = [b'k', 0, 0, 0x10, 0, 0];
const ALT_DOWN: [u8; 6] = [b'k', 1, 0, 0x12, 0, 0];
const ALT_UP: [u8; 6] = [b'k', 0, 0, 0x12, 0, 0];
const F8_DOWN: [u8; 6] = [b'k', 1, 0, 0x77, 0, 0];
const MOUSE_DOWN: [u8; 6] = [b'b', 1, 0, 0, 0, 0];
const MOUSE_UP: [u8; 6] = [b'b', 0, 0, 0, 0, 0];

/// To a place on a login screen of 1024 by 768, which grows from its middle.
fn to(x: u32, y: u32) -> [u8; 6] {
    let [a, b] = ((x * 65535 / 1023) as u16).to_be_bytes();
    let [c, d] = ((y * 65535 / 767) as u16).to_be_bytes();
    [b'm', 0, a, b, c, d]
}
/// The button in the password field that shows what was typed.
const EYE: (u32, u32) = (608, 444);
/// The second user in the list at the lower left, on the same screen.
const ASKER: (u32, u32) = (110, 711);

/// But for something small, such as a cursor that blinks.
fn alike(a: &image::RgbImage, b: &image::RgbImage) -> bool {
    let other = a.pixels().zip(b.pixels()).filter(|(a, b)| a != b).count();
    a.dimensions() == b.dimensions() && other < a.pixels().len() / 1000
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&[&o.stdout[..], &o.stderr].concat()).into_owned()
}

/// So that a test that hangs shows where.
fn step(what: &str) {
    println!("---- {what}");
}

/// What was not so, all of it: a run takes minutes.
#[derive(Default)]
struct Wrong(Vec<String>);

impl Wrong {
    #[track_caller]
    fn same<T: PartialEq + std::fmt::Debug>(&mut self, what: &str, is: T, want: T) {
        if is != want {
            let at = std::panic::Location::caller().line();
            let said = format!("line {at}, {what}: {is:?} and not {want:?}");
            println!("WRONG {said}");
            self.0.push(said);
        }
    }
}

#[track_caller]
fn eventually<T>(what: &str, mut f: impl FnMut() -> Result<T, String>) -> T {
    let start = Instant::now();
    loop {
        match f() {
            Ok(t) => return t,
            Err(e) => assert!(
                start.elapsed() < Duration::from_secs(60),
                "never {what}: {e}"
            ),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn powershell(script: &str) -> Command {
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("$ErrorActionPreference = 'Stop'; {script}"))
        // What a newer PowerShell leaves behind is no good for this older one.
        .env_remove("PSModulePath");
    c
}

#[track_caller]
fn ps(script: &str, secret: &str) -> String {
    let o = powershell(script).env("SECRET", secret).output().unwrap();
    assert!(o.status.success(), "{script}: {}", text(&o));
    text(&o)
}

/// Ends with the test, however that ends.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---- the pipe, as any program of this user can use it

fn open() -> std::io::Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(0x0012_019b)
        .share_mode(0)
        .open(PIPE)
}

fn hello() -> Result<(File, [u8; 2]), String> {
    let mut f = open().map_err(|e| e.to_string())?;
    let mut said = [0; 2];
    f.read_exact(&mut said).map_err(|e| e.to_string())?;
    Ok((f, said))
}

/// A connection, once the helper says this.
#[track_caller]
fn when(want: [u8; 2]) -> File {
    eventually(&format!("{want:?}"), || {
        let (f, said) = hello()?;
        (said == want).then_some(f).ok_or(format!("{said:?}"))
    })
}

/// The answer, or None if it hung up. Takes in the picture if there is one.
fn ask(f: &mut File, what: [u8; 6]) -> Option<u8> {
    f.write_all(&what).ok()?;
    let mut no = [0];
    f.read_exact(&mut no).ok()?;
    if what == LOOK && no == [0] {
        let mut size = [0; 8];
        f.read_exact(&mut size).unwrap();
        let n = |at: usize| u32::from_be_bytes(size[at..at + 4].try_into().unwrap()) as usize;
        let mut picture = vec![0; n(0) * n(4) * 4];
        f.read_exact(&mut picture).unwrap();
        assert!(picture.iter().any(|b| *b != picture[0]), "an empty picture");
    }
    Some(no[0])
}

// ---- this computer

fn sessions() -> (u32, u32) {
    let mut ours = 0;
    // SAFETY: both only give a number.
    unsafe {
        assert_ne!(ProcessIdToSessionId(std::process::id(), &mut ours), 0);
        (ours, WTSGetActiveConsoleSessionId())
    }
}

/// On an unlocked desktop.
fn shift() -> bool {
    // SAFETY: only asks.
    unsafe { GetAsyncKeyState(VK_SHIFT.into()) < 0 }
}

fn lock() {
    let s = Command::new("rundll32")
        .arg("user32.dll,LockWorkStation")
        .status();
    assert!(s.unwrap().success());
}

// ---- llmrc as two computers

struct Pc(PathBuf);

impl Pc {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("llmrc-lock-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pc = Pc(dir);
        pc.ok(&["router", "off"]);
        pc
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("LLMRC_HOME", self.0.join("state"))
            .stdin(Stdio::null());
        c
    }
    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let o = self.cmd(args).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", text(&o));
        text(&o)
    }
    /// Must fail, and say this.
    #[track_caller]
    fn no(&self, args: &[&str], why: &str) {
        let o = self.cmd(args).output().unwrap();
        assert!(!o.status.success(), "{args:?} should have failed");
        assert!(text(&o).contains(why), "{args:?}: {}", text(&o));
    }
    /// The screen once it stands still: alike three times, a second apart.
    fn settled(&self, name: &str) -> image::RgbImage {
        let mut last = self.shot(name);
        let mut same = 0;
        for _ in 0..30 {
            std::thread::sleep(Duration::from_secs(1));
            let now = self.shot(name);
            same = if alike(&last, &now) { same + 1 } else { 0 };
            if same == 2 {
                return now;
            }
            last = now;
        }
        panic!("the screen does not stand still at {name}");
    }

    /// The screen of the other one. Kept where CI picks up pictures.
    #[track_caller]
    fn shot(&self, name: &str) -> image::RgbImage {
        let dir = std::env::var_os("RUNNER_TEMP").map_or(self.0.clone(), PathBuf::from);
        let dir = dir.join("pictures");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("lock-{name}.png"));
        // Windows draws the clock of a new login screen before what is behind it.
        eventually(&format!("a whole picture of {name}"), || {
            self.ok(&["shot", "office", "--out", file.to_str().unwrap()]);
            let img = image::open(&file).unwrap().to_rgb8();
            let colours: std::collections::HashSet<_> = img.pixels().map(|p| p.0).collect();
            let n = colours.len();
            (n > 100).then_some(img).ok_or(format!("{n} colours"))
        })
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The live view as the browser sees it.
struct Watching(
    WebSocket<TcpStream>,
    #[allow(dead_code, reason = "stops when dropped")] Running,
);

impl Watching {
    fn new(me: &Pc) -> Self {
        let mut c = me.cmd(&["view", "office", "--no-open"]);
        let mut v = Running(c.stdout(Stdio::piped()).spawn().unwrap());
        let mut line = String::new();
        BufReader::new(v.0.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let (_, url) = line.trim().rsplit_once("http://").unwrap();
        let (at, token) = url.split_once("/#").unwrap();
        let tcp = TcpStream::connect(at).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let req = Request::builder()
            .uri(format!("ws://{at}/ws"))
            .header("Host", at)
            .header("Origin", format!("http://{at}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", generate_key())
            .body(())
            .unwrap();
        let mut page = client(req, tcp).unwrap().0;
        page.send(Message::text(token)).unwrap();
        assert_eq!(page.read().unwrap(), Message::text("ready control"));
        Watching(page, v)
    }
    fn say(&mut self, tag: u8, body: &[u8]) {
        self.0
            .send(Message::binary([&[tag], body].concat()))
            .unwrap();
    }
    fn act(&mut self, events: serde_json::Value) {
        self.say(b'e', events.to_string().as_bytes());
    }
    fn next(&mut self) -> Message {
        let m = self.0.read().expect("the live view ended");
        if let Message::Binary(b) = &m {
            self.say(b'a', &b[1..5]);
        }
        m
    }
    /// The next words, past any pictures.
    fn told(&mut self) -> String {
        loop {
            if let Message::Text(t) = self.next() {
                return t.to_string();
            }
        }
    }
    /// The same, if they come in time. Asks for pictures, as the words come with
    /// one.
    fn told_within(&mut self, time: Duration) -> Option<String> {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.say(b'k', &[]);
            if let Message::Text(t) = self.next() {
                return Some(t.to_string());
            }
        }
        None
    }
    /// Takes in what comes for a while, as a browser does.
    fn watch(&mut self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end {
            self.picture();
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    /// Waits for a fresh full picture.
    fn picture(&mut self) {
        self.say(b'k', &[]);
        loop {
            match self.next() {
                Message::Binary(m) if m[5] == 1 => return,
                // Something was skipped while the screen changed.
                Message::Text(t) => assert!(t.starts_with("NOT_DONE"), "{t}"),
                _ => {}
            }
        }
    }
    /// As a person does: wake it, type, Enter.
    fn sign_in(&mut self, password: &str) {
        use serde_json::json;
        self.say(b'c', &[1]);
        self.act(json!([{"KeyDown": "Escape"}, {"KeyUp": "Escape"}]));
        self.watch(Duration::from_secs(4));
        for c in password.chars() {
            let c = c.to_string();
            self.act(json!([{"KeyDown": c}, {"KeyUp": c}]));
        }
        self.watch(Duration::from_secs(1));
    }
    fn enter(&mut self) {
        use serde_json::json;
        self.act(json!([{"KeyDown": "Enter"}, {"KeyUp": "Enter"}]));
    }
}

/// A program that took the helper's name first.
fn posing(owner: &str) -> Running {
    let script = format!(
        r#"$me = [Security.Principal.WindowsIdentity]::GetCurrent().User
        $s = New-Object IO.Pipes.PipeSecurity
        $s.SetOwner({owner})
        $s.AddAccessRule((New-Object IO.Pipes.PipeAccessRule($me, 'FullControl', 'Allow')))
        $p = New-Object IO.Pipes.NamedPipeServerStream('llmrc-lockscreen', 'InOut', 1, 'Byte', 'None', 0, 0, $s)
        'ready'
        while (1) {{ $p.WaitForConnection(); try {{ $p.Write([byte[]](200, 0), 0, 2); $p.ReadByte() | Out-Null }} catch {{}}; $p.Disconnect() }}"#
    );
    let mut p = Running(powershell(&script).stdout(Stdio::piped()).spawn().unwrap());
    let mut ready = [0; 5];
    let out = p.0.stdout.as_mut().unwrap();
    out.read_exact(&mut ready).expect("it starts");
    assert_eq!(&ready, b"ready");
    p
}

fn lockscreen(what: &str) -> String {
    let o = Command::new(BIN)
        .args(["lockscreen", what])
        .output()
        .unwrap();
    assert!(o.status.success(), "{what}: {}", text(&o));
    text(&o)
}

const RULES: &str = r"HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const LOGON: &str = r"HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon";

/// Undoes what the test changes, also if it fails, except for the password. Holds
/// the PowerShell that puts the settings back.
struct Undo(String);

impl Undo {
    /// As it is now.
    fn new() -> Self {
        let mut back = String::new();
        for (key, name) in [
            (RULES, "DisableCAD"),
            (RULES, "ConsentPromptBehaviorUser"),
            (RULES, "PromptOnSecureDesktop"),
            (LOGON, "DisableCAD"),
            (LOGON, "AutoAdminLogon"),
        ] {
            let was = ps(
                &format!(
                    "$k = Get-Item '{key}'; if ($k.GetValueNames() -contains '{name}') {{ \"$($k.GetValueKind('{name}')) $($k.GetValue('{name}'))\" }}"
                ),
                "",
            );
            back += &match was.trim().split_once(' ') {
                Some((kind, was)) => {
                    assert!(was.chars().all(|c| c.is_ascii_digit()), "{name}: {was}");
                    format!("Set-ItemProperty '{key}' {name} '{was}' -Type {kind}; ")
                }
                None => {
                    format!("Remove-ItemProperty '{key}' {name} -ErrorAction SilentlyContinue; ")
                }
            };
        }
        Undo(back)
    }
}

impl Drop for Undo {
    fn drop(&mut self) {
        let _ = Command::new(BIN).args(["lockscreen", "off"]).status();
        let _ = powershell(r#"Get-Process consent -ErrorAction SilentlyContinue | Stop-Process -Force
            Get-ScheduledTask llmrctest-back -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false
            cmd /c "quser llmrcasker 2>nul" | Select-Object -Skip 1 | ForEach-Object { if ($_ -match '\s(\d+)\s') { logoff $Matches[1] } }
            Get-LocalUser llmrcasker -ErrorAction SilentlyContinue | Remove-LocalUser"#).status();
        match powershell(&self.0).status() {
            Ok(s) if s.success() => {}
            e => eprintln!("the settings are not back: {e:?}. By hand: {}", self.0),
        }
    }
}

/// Starts something as another user, in this session. What it says ends up in
/// the file that is returned.
fn as_asker(password: &str, run: &str) -> &'static str {
    let out = r"C:\Users\Public\llmrc-asker.txt";
    let _ = std::fs::remove_file(out);
    let script = r#"$word = ConvertTo-SecureString $env:SECRET -AsPlainText -Force
        $who = New-Object Management.Automation.PSCredential('llmrcasker', $word)
        $run = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes("& { try { $env:RUN } catch { `"failed: `$_`" } } *> '$env:OUT'"))
        Start-Process powershell.exe -Credential $who -WorkingDirectory $env:PUBLIC -ArgumentList "-NoProfile -EncodedCommand $run""#;
    let done = powershell(script)
        .envs([("SECRET", password), ("RUN", run), ("OUT", out)])
        // The other program gets these too, and may go on for long.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    assert!(done.unwrap().success());
    out
}

/// Another user asks for administrator rights, and Windows asks for a password.
fn prompt(password: &str) {
    as_asker(
        password,
        r"Start-Process C:\Windows\System32\cmd.exe -Verb RunAs",
    );
    eventually("a prompt", || {
        let n = ps(
            "@(Get-Process consent -ErrorAction SilentlyContinue).Count",
            "",
        );
        (n.trim() == "1").then_some(()).ok_or(n)
    });
}

#[test]
#[ignore = "changes your password: needs LLMRC_TEST_LOCKSCREEN=1 and administrator rights"]
fn a_locked_computer() {
    assert_eq!(
        std::env::var("LLMRC_TEST_LOCKSCREEN").as_deref(),
        Ok("1"),
        "this locks the computer and changes your password; set LLMRC_TEST_LOCKSCREEN=1 if that is all right here"
    );
    let (ours, console) = sessions();
    assert_eq!(ours, console, "this must run on the computer's own screen");
    assert!(!Path::new(FOLDER).exists(), "it is already on here");
    assert!(lockscreen("off").contains("was not on"));

    let random = || RandomState::new().hash_one(0);
    let password = format!("Aa1-{:x}{:x}", random(), random());
    let mut wrong = Wrong::default();
    let undo = Undo::new();
    // Past the test's own collecting, and while it can still be read.
    writeln!(
        std::io::stderr(),
        "From now on the password of this Windows user is {password} . This locks the computer in 10 seconds."
    )
    .unwrap();
    std::thread::sleep(Duration::from_secs(10));
    ps(
        &format!(
            r"$word = ConvertTo-SecureString $env:SECRET -AsPlainText -Force
        Set-LocalUser $env:USERNAME -Password $word
        New-LocalUser llmrcasker -Password $word | Out-Null
        Add-LocalGroupMember -SID S-1-5-32-545 -Member llmrcasker
        # Or the lock screen wants Ctrl+Alt+Del, which no program can press.
        Set-ItemProperty '{RULES}' DisableCAD 1 -Type DWord
        # Ask other users for an administrator's password, on the desktop of the
        # lock screen, as Windows at home does.
        Set-ItemProperty '{RULES}' ConsentPromptBehaviorUser 1 -Type DWord
        Set-ItemProperty '{RULES}' PromptOnSecureDesktop 1 -Type DWord
        # Such computers sign in by themselves, with the password from before.
        Set-ItemProperty '{LOGON}' AutoAdminLogon '0'"
        ),
        &password,
    );

    let (pc, me) = (Pc::new("host"), Pc::new("me"));
    let port = pc.0.join(r"state\port.json");
    let mut host = pc.cmd(&["host", "--service"]);
    let _host = Running(host.stdout(Stdio::null()).spawn().unwrap());
    eventually("the host", || {
        port.exists().then_some(()).ok_or("no port".into())
    });
    let said = pc.ok(&["pair"]);
    let code = said.split_whitespace().find(|w| w.starts_with("llmrc-"));
    me.ok(&["add", code.unwrap(), "--name", "office", "--mine"]);
    let desktop = me.shot("1-desktop");

    step("without the helper: what to do about it");
    lock();
    eventually("locked", || {
        let o = me.cmd(&["shot", "office"]).output().unwrap();
        let said = text(&o);
        (!o.status.success() && said.contains("llmrc lockscreen on"))
            .then_some(())
            .ok_or(said)
    });
    me.no(&["key", "office", "shift"], "llmrc lockscreen on");
    {
        let _fake = posing("$me");
        me.no(&["shot", "office"], "pretending");
    }
    {
        let admins = "(New-Object Security.Principal.SecurityIdentifier('S-1-5-32-544'))";
        let _old = posing(admins);
        me.no(&["shot", "office"], "another version");
    }

    step("somebody else has the helper's name");
    {
        let _fake = posing("$me");
        let o = Command::new(BIN)
            .args(["lockscreen", "on"])
            .output()
            .unwrap();
        let said = text(&o);
        wrong.same("`on` with a stranger", o.status.success(), false);
        wrong.same(&said, said.contains("another program"), true);
        let _ = Command::new(BIN).args(["lockscreen", "off"]).status();
        wrong.same("something is left", Path::new(FOLDER).exists(), false);
    }
    lockscreen("on");
    drop(when(READY));
    {
        ps(
            "Get-CimInstance Win32_Process -Filter \"Name='llmrc.exe'\" | Where-Object CommandLine -like '*lockscreen serve*' | ForEach-Object { Stop-Process -Force -Id $_.ProcessId }",
            "",
        );
        let _fake = posing("$me");
        let o = Command::new(BIN)
            .args(["lockscreen", "off"])
            .output()
            .unwrap();
        wrong.same(&text(&o), o.status.success(), true);
        wrong.same("something is left", Path::new(FOLDER).exists(), false);
    }

    step("with it");
    lockscreen("on");
    let mut line = when(READY);
    assert_eq!(ask(&mut line, LOOK), Some(0));
    let locked = me.shot("2-locked");
    assert_ne!(locked, desktop);

    // Nobody else gets in.
    let out = as_asker(
        &password,
        r"[IO.File]::Open('\\.\pipe\llmrc-lockscreen', 'Open', 'Read')",
    );
    eventually("denied", || {
        // In one of two encodings. Only plain letters matter here.
        let said = std::fs::read(out).map_err(|e| e.to_string())?;
        let said = said.iter().filter(|b| b.is_ascii_graphic());
        let said: String = said.map(|b| *b as char).collect();
        said.contains("denied").then_some(()).ok_or(said)
    });

    // Nonsense is refused, and hurts nobody.
    for bad in [[0xff; 6], [0; 6], *b"l\0\0\0\0\x01", *b"k\x01\0A\0\0"] {
        assert_eq!(ask(&mut line, bad), Some(BAD), "{bad:?}");
    }
    assert_eq!(ask(&mut line, LOOK), Some(0));
    drop(line);
    for some in [&b"l"[..], &[0xff; 5], &[0xff; 4099], b""] {
        let mut f = when(READY);
        // It may hang up while we still talk.
        let _ = f.write_all(some);
    }
    drop(when(READY));

    // Only so many at once, and a place is free again after use.
    let mut all = vec![];
    for _ in 0..8 {
        all.push(when(READY));
    }
    assert_eq!(open().unwrap_err().raw_os_error(), Some(231));
    drop(all);

    step("a permission prompt, which is on the same desktop");
    let mut line = when(READY);
    let mut view = Watching::new(&me);
    let note = view.told();
    assert!(note.contains("This is the lock screen of"), "{note}");
    prompt(&password);
    for what in [LOOK, SHIFT_DOWN, SHIFT_UP] {
        assert_eq!(ask(&mut line, what), Some(PROMPT));
    }
    drop(when([1, PROMPT]));
    me.no(&["shot", "office"], "asking for a permission");
    // Somebody who takes control now keeps it.
    view.say(b'c', &[1]);
    view.act(serde_json::json!([{"KeyDown": "Shift"}, {"KeyUp": "Shift"}]));
    let said = view.told();
    wrong.same(&said, said.starts_with("NOT_DONE"), true);
    ps("Stop-Process -Name consent -Force", "");
    drop(when(READY));
    assert_eq!(ask(&mut line, LOOK), Some(0));

    step("Ctrl+Alt+Del, as the older setting wants it");
    view.picture();
    ps(
        &format!(
            "Remove-ItemProperty '{RULES}' DisableCAD; Set-ItemProperty '{LOGON}' DisableCAD 0 -Type DWord"
        ),
        "",
    );
    view.say(b'k', &[]);
    let note = view
        .told_within(Duration::from_secs(10))
        .unwrap_or_default();
    wrong.same(&note, note.contains("Ctrl+Alt+Del"), true);
    ps(
        &format!("Set-ItemProperty '{RULES}' DisableCAD 1 -Type DWord"),
        "",
    );

    step("signing in, in a live view that goes on");
    view.sign_in(&password);
    let typed = me.shot("3-typed");
    assert_ne!(typed, locked);

    step("nobody sees what the eye and Alt+F8 show");
    let mut other = when(READY);
    assert_eq!(ask(&mut line, to(EYE.0, EYE.1)), Some(0));
    for (down, up) in [(MOUSE_DOWN, MOUSE_UP), (ALT_DOWN, ALT_UP)] {
        assert_eq!(ask(&mut line, down), Some(0));
        // Long enough for Windows to show it.
        std::thread::sleep(Duration::from_millis(300));
        wrong.same("while it is held", ask(&mut line, LOOK), Some(PRESSED));
        wrong.same("and from elsewhere", ask(&mut other, LOOK), Some(PRESSED));
        assert_eq!(ask(&mut line, up), Some(0));
        let start = Instant::now();
        assert_eq!(ask(&mut other, LOOK), Some(0));
        wrong.same("too soon after", start.elapsed().as_millis() < 100, false);
    }
    wrong.same("F8", ask(&mut line, F8_DOWN), Some(BAD));
    drop(other);
    view.act(serde_json::json!([{"KeyDown": "F8"}, {"KeyUp": "F8"}]));
    let said = view
        .told_within(Duration::from_secs(10))
        .unwrap_or_default();
    wrong.same(&said, said.contains("F8"), true);

    step("in");
    let time = |line: &mut File, what, n: u32| {
        let start = Instant::now();
        for _ in 0..n {
            assert_eq!(ask(line, what), Some(0));
        }
        start.elapsed() / n
    };
    println!("one key takes {:?}", time(&mut line, SHIFT_UP, 100));
    std::thread::sleep(Duration::from_millis(300));
    println!("a picture takes {:?}", time(&mut line, LOOK, 20));
    // Held down through it, from both sides.
    assert_eq!(ask(&mut line, SHIFT_DOWN), Some(0));
    view.act(serde_json::json!([{"KeyDown": "Shift"}]));
    view.enter();
    drop(when([1, UNLOCKED]));
    eventually("Shift let go", || {
        (!shift()).then_some(()).ok_or(String::new())
    });
    // The connection from before is of no use any more.
    for what in [LOOK, SHIFT_DOWN, SHIFT_UP] {
        assert_ne!(ask(&mut line, what), Some(0), "{what:?} while unlocked");
    }
    drop(line);
    view.picture();
    me.shot("4-unlocked");

    step("locked again, with a key down");
    view.act(serde_json::json!([{"KeyDown": "Shift"}]));
    eventually("Shift", || shift().then_some(()).ok_or(String::new()));
    lock();
    let mut line = when(READY);
    view.act(serde_json::json!([{"Move": {"x": 0.5, "y": 0.5}}]));
    // There is no picture while a key is down.
    eventually("Shift let go", || match ask(&mut line, LOOK) {
        Some(0) => Ok(()),
        no => Err(format!("{no:?}")),
    });
    view.sign_in(&password);
    assert_eq!(ask(&mut line, SHIFT_DOWN), Some(0));
    view.enter();
    drop(when([1, UNLOCKED]));
    drop(line);
    eventually("Shift let go", || {
        (!shift()).then_some(()).ok_or(String::new())
    });
    view.say(b'c', &[0]);
    eventually("control to return", || {
        let o = me.cmd(&["move", "office", "100", "100"]).output().unwrap();
        o.status.success().then_some(()).ok_or(text(&o))
    });

    step("and a prompt on an unlocked desktop");
    prompt(&password);
    drop(when([1, PROMPT]));
    ps("Stop-Process -Name consent -Force", "");
    drop(when([1, UNLOCKED]));
    view.picture();

    step("Remote Desktop is closed: another session gets the screen");
    // SAFETY: only takes numbers.
    let gone = unsafe { WTSDisconnectSession(WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, 1) };
    assert_ne!(gone, 0, "{}", std::io::Error::last_os_error());
    let line = when(READY);
    let (_, console) = sessions();
    assert_ne!(ours, console);
    view.picture();
    me.shot("5-nobody");
    view.sign_in(&password);
    me.shot("6-nobody-typed");
    view.enter();
    eventually("our session back on the screen", || {
        let (_, now) = sessions();
        (now == ours).then_some(()).ok_or(format!("{now}"))
    });
    drop(when([1, UNLOCKED]));
    // Its program went with the session it was in.
    let mut line = line;
    assert_ne!(ask(&mut line, LOOK), Some(0));
    drop(line);
    view.picture();
    me.shot("7-back");
    drop(view);

    step("somebody else signs in at the computer");
    // SAFETY: only takes numbers.
    unsafe { WTSDisconnectSession(WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, 1) };
    let mut line = when(READY);
    me.shot("8-who");
    let typed = password.chars().map(|c| {
        let [a, b, c, d] = u32::from(c).to_be_bytes();
        [b't', 0, a, b, c, d]
    });
    // In the list of users, below the one who runs this.
    let steps = [[b'k', 1, 0, 0x1b, 0, 0], [b'k', 0, 0, 0x1b, 0, 0]];
    for what in steps {
        assert_eq!(ask(&mut line, what), Some(0));
    }
    let list = me.settled("8-list");
    for what in [to(ASKER.0, ASKER.1), MOUSE_DOWN, MOUSE_UP] {
        assert_eq!(ask(&mut line, what), Some(0));
    }
    let chosen = me.settled("8-chosen");
    assert!(!alike(&list, &chosen), "the other user was not chosen");
    for what in typed {
        assert_eq!(ask(&mut line, what), Some(0));
    }
    me.shot("9-asker");
    for down in [1, 0] {
        assert_eq!(ask(&mut line, [b'k', down, 0, 0x0d, 0, 0]), Some(0));
    }
    drop(when([1, OTHER_USER]));
    assert_ne!(ask(&mut line, LOOK), Some(0));
    me.no(&["shot", "office"], "somebody else is signed in");
    me.no(&["key", "office", "shift"], "somebody else is signed in");
    let (_, theirs) = sessions();
    assert_ne!(ours, theirs);
    // SAFETY: only takes numbers.
    assert_ne!(
        unsafe { WTSLogoffSession(WTS_CURRENT_SERVER_HANDLE, theirs, 1) },
        0
    );
    drop(when(READY));
    // Back to ours, which only the system can do without a password.
    ps(
        &format!(
            r"$do = New-ScheduledTaskAction 'C:\Windows\System32\tscon.exe' '{ours} /dest:console'
            Register-ScheduledTask llmrctest-back -Action $do -User S-1-5-18 | Start-ScheduledTask"
        ),
        "",
    );
    drop(when([1, UNLOCKED]));
    ps(
        "Unregister-ScheduledTask llmrctest-back -Confirm:$false",
        "",
    );

    step("it and the private network do not touch each other");
    let network = |what: &str| {
        let o = Command::new(BIN).args(["network", what]).output().unwrap();
        assert!(o.status.success(), "{what}: {}", text(&o));
    };
    network("on");
    drop(when([1, UNLOCKED]));
    lockscreen("on"); // a second time updates it
    drop(when([1, UNLOCKED]));
    network("off");
    drop(when([1, UNLOCKED]));
    network("on");
    lockscreen("off");
    assert!(Path::new(r"C:\Program Files\llmrc\llmrc.exe").exists());
    let netd = "@(Get-CimInstance Win32_Process -Filter \"Name='llmrc.exe'\" | Where-Object CommandLine -like '*netd*').Count";
    assert_eq!(ps(netd, "").trim(), "1");
    network("off");

    step("and nothing is left");
    assert!(!Path::new(FOLDER).exists());
    assert_eq!(
        open().unwrap_err().kind(),
        std::io::ErrorKind::NotFound,
        "the pipe"
    );
    let left = ps(
        "@(Get-CimInstance Win32_Process -Filter \"Name='llmrc.exe'\" | Where-Object CommandLine -like '*lockscreen*').Count
        @(Get-ScheduledTask | Where-Object TaskName -like 'llmrc*').Count",
        "",
    );
    assert_eq!(left.split_whitespace().collect::<Vec<_>>(), ["0", "0"]);
    assert!(lockscreen("off").contains("was not on"));
    let before = undo.0.clone();
    drop(undo);
    assert_eq!(Undo::new().0, before, "the settings are not back");
    let left = ps(
        "@(Get-LocalUser | Where-Object Name -eq 'llmrcasker').Count",
        "",
    );
    assert_eq!(left.trim(), "0", "the other user is not removed");
    assert!(wrong.0.is_empty(), "{:#?}", wrong.0);
}
