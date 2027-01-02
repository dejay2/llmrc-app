//! Runs the real program as two separate computers on this machine, linked
//! directly without any relay. Needs no internet.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio_tungstenite::tungstenite::{
    Message,
    client::client,
    handshake::client::{Request, generate_key},
};

#[path = "parts/update.rs"]
mod update;

const BIN: &str = env!("CARGO_BIN_EXE_llmrc");

struct Pc(PathBuf);

impl Pc {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("llmrc-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pc = Pc(dir);
        // Tests have no business opening ports on a real router.
        pc.ok(&["router", "off"]);
        pc
    }
    /// llmrc's own folder on this computer.
    fn state(&self) -> PathBuf {
        self.0.join("state")
    }
    fn log(&self) -> String {
        std::fs::read_to_string(self.state().join("audit.log")).unwrap_or_default()
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(BIN);
        c.args(args)
            .env("LLMRC_HOME", self.state())
            .stdin(Stdio::null());
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(
            o.status.success(),
            "{args:?}: {}{}",
            text(&o.stdout),
            text(&o.stderr)
        );
        text(&o.stdout)
    }
    /// Must fail, and say why with this code.
    #[track_caller]
    fn no(&self, args: &[&str], code: &str) {
        let o = self.run(args);
        assert!(!o.status.success(), "{args:?} should have failed");
        assert!(
            text(&o.stderr).contains(code),
            "{args:?}: {}",
            text(&o.stderr)
        );
    }
    /// The names of the other computers in its group.
    fn others(&self) -> Vec<String> {
        let all = self.ok(&[]);
        let ours = all
            .lines()
            .skip_while(|l| !l.starts_with("your other computers:"));
        let names = ours.skip(1).take_while(|l| l.starts_with("  "));
        names
            .map(|l| l.split_whitespace().next().unwrap().into())
            .collect()
    }
    fn json(&self, file: &str) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(self.state().join(file)).unwrap()).unwrap()
    }
    /// The key others know it by.
    fn id(&self) -> String {
        // Its own note is the only one nobody told it about.
        let g = self.json("group.json");
        let heard = |id: &str| g["heard"].as_array().unwrap().iter().any(|h| h[0] == id);
        let mut ids = g["notes"].as_object().unwrap().keys();
        ids.find(|id| !heard(id)).unwrap().clone()
    }
    /// What this computer calls another.
    fn name_of(&self, other: &Pc) -> String {
        let (hosts, id) = (self.json("hosts.json"), other.id());
        let mut all = hosts.as_object().unwrap().iter();
        all.find(|(_, h)| h["id"] == id).unwrap().0.clone()
    }
    fn host(&self) -> Sharing {
        let port = self.state().join("port.json");
        let written = || std::fs::metadata(&port).and_then(|m| m.modified()).ok();
        let before = written(); // by an earlier start
        // As a service, so that it does not replace our codes with its own.
        let mut c = self.cmd(&["host", "--service"]);
        let h = Sharing(c.stdout(Stdio::null()).spawn().unwrap());
        wait_for("the host to start", || written() != before);
        h
    }
    fn code(&self, args: &[&str]) -> String {
        find_code(&self.ok(&[&["pair"], args].concat())).unwrap()
    }
}

fn find_code(said: &str) -> Option<String> {
    let mut words = said.split_whitespace();
    words.find(|w| w.starts_with("llmrc-")).map(String::from)
}

impl Drop for Pc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Sharing(Child);

impl Drop for Sharing {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).replace("\r\n", "\n")
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    // Only so that a test does not hang. Starting PowerShell alone has taken more
    // than 20 seconds on a slow Windows computer.
    let end = Instant::now() + Duration::from_secs(if cfg!(windows) { 60 } else { 20 });
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn sh<'a>(unix: &'a str, windows: &'a str) -> &'a str {
    if cfg!(windows) { windows } else { unix }
}

fn path(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// A shared computer called "office" and one device allowed to do anything.
fn paired(name: &str) -> (Pc, Pc, Sharing) {
    let (pc, me) = (
        Pc::new(&format!("{name}-host")),
        Pc::new(&format!("{name}-me")),
    );
    let host = pc.host();
    me.ok(&["add", &pc.code(&[]), "--name", "office", "--mine"]);
    (pc, me, host)
}

#[test]
fn letting_devices_in() {
    let (pc, me, other) = (Pc::new("in-host"), Pc::new("in-me"), Pc::new("in-other"));
    let _host = pc.host();
    let code = pc.code(&[]);
    assert!(
        me.ok(&["add", &code, "--name", "office", "--mine"])
            .contains("everything")
    );
    other.no(&["add", &code, "--mine"], "BAD_CODE"); // works once only
    let old = pc.code(&[]);
    let code = pc.code(&["--allow", "view,files"]);
    other.no(&["add", &old, "--mine"], "BAD_CODE"); // replaced by the newer one
    other.ok(&["add", &code, "--name", "office", "--mine"]);
    other.no(&["exec", "office", "echo hi"], "NOT_ALLOWED");
    other.no(&["op", "office"], "NOT_ALLOWED");
    other.no(&["forward", "office", "47999:1"], "NOT_ALLOWED");
    other.no(&["type", "office", "x"], "NOT_ALLOWED");
    me.no(&["exec", "nowhere", "echo hi"], "UNKNOWN_HOST");

    for line in pc.ok(&["devices"]).lines() {
        let id = line.split_whitespace().nth(1).unwrap();
        pc.ok(&["revoke", id]);
    }
    // One of our own is still known there, but may do nothing.
    me.no(&["exec", "office", "echo hi"], "NOT_ALLOWED");
    other.no(&["shot", "office"], "NOT_PAIRED");
}

#[test]
fn computers_introduce_each_other() {
    let [a, b, c, d, e, guest] =
        ["a", "b", "c", "d", "e", "guest"].map(|n| Pc::new(&format!("group-{n}")));
    let _on = [&a, &b, &c, &d].map(Pc::host);
    let hi = ["exec", "x", "echo hi"];
    let say_hi = |name| [hi[0], name, hi[2]];
    b.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    c.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);

    // b and c hear of each other through a, but may do nothing yet.
    let third = |pc: &Pc| {
        let mut name = None;
        wait_for("the third computer to appear", || {
            name = pc.others().into_iter().find(|n| n != "a");
            name.is_some()
        });
        name.unwrap()
    };
    let (c_at_b, b_at_c) = (third(&b), third(&c));
    b.no(&say_hi(&c_at_b), "NOT_ALLOWED");
    c.ok(&["allow", &b_at_c]);
    assert_eq!(b.ok(&say_hi(&c_at_b)), "hi\n");
    c.no(&say_hi(&b_at_c), "NOT_ALLOWED"); // one way only
    c.ok(&["allow", &b_at_c, "--only", "view,files"]);
    b.no(&say_hi(&c_at_b), "NOT_ALLOWED");
    c.ok(&["revoke", &b_at_c]);

    // A guest sees one computer and learns nothing of the rest.
    guest.ok(&["add", &a.code(&["--allow", "view"]), "--name", "a"]);
    assert!(guest.others().is_empty());
    let known = std::fs::read_to_string(guest.state().join("group.json")).unwrap();
    assert_eq!(known.matches("\"device\"").count(), 1, "{known}");
    assert_eq!(a.others().len(), 2);

    // Two groups become one only when the owner says so.
    e.ok(&["add", &d.code(&[]), "--name", "d", "--mine"]);
    let code = d.code(&[]);
    b.no(&["add", &code, "--name", "d"], "WHOSE");
    b.ok(&["add", &code, "--name", "d", "--mine"]); // the code was not used up
    wait_for("everyone to know everyone", || {
        [&a, &b, &c, &d].iter().all(|pc| pc.others().len() == 4)
    });

    // Taken out by one, gone for all, and shut out.
    assert_eq!(b.ok(&say_hi("a")), "hi\n");
    let b_at_d = d.name_of(&b);
    d.ok(&["remove", &b_at_d]);
    wait_for("everyone to hear that b is gone", || {
        [&a, &c, &d].iter().all(|pc| pc.others().len() == 3)
    });
    // From that moment. Why, it hears a moment later.
    b.no(&say_hi("a"), "error");
    wait_for("b to hear that it was removed", || {
        let o = b.run(&say_hi("a"));
        assert!(!o.status.success());
        text(&o.stderr).contains("REMOVED")
    });
    b.no(&["add", &a.code(&[]), "--mine"], "REMOVED");

    // Starting afresh, it is a new computer with no rights but a new code.
    b.ok(&["leave"]);
    assert!(b.others().is_empty());
    b.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    assert_eq!(b.ok(&say_hi("a")), "hi\n");

    // Leaving is heard by the others too.
    e.ok(&["leave"]);
    wait_for("everyone to hear that e left", || {
        [&a, &c, &d].iter().all(|pc| pc.others().len() == 3)
    });
}

#[test]
fn news_cannot_give_anybody_control() {
    let (a, b) = (Pc::new("news-a"), Pc::new("news-b"));
    let _on = [&a, &b].map(Pc::host);
    b.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    let allowed = || std::fs::read_to_string(b.state().join("peers.json")).unwrap_or_default();
    wait_for("the two to link", || b.ok(&[]).contains("direct"));
    assert_eq!(allowed(), "");
    // Changing a signed note does not work either. The removed computer that
    // comes with it shows that b has read the news.
    let (id, marker) = (a.id(), "0".repeat(64));
    let mut news = a.json("group.json");
    let note = &mut news["notes"][&id];
    note["os"] = "forged".into();
    note["n"] = (note["n"].as_u64().unwrap() + 5).into();
    news["removed"] = [marker.as_str()].into();
    std::fs::write(a.state().join("group.json"), news.to_string()).unwrap();
    wait_for("the news to arrive", || {
        b.json("group.json")["removed"][0] == marker.as_str()
    });
    assert_ne!(b.json("group.json")["notes"][&id]["os"], "forged");
    assert_eq!(allowed(), "");
}

#[test]
fn somebody_elses_computer_learns_nothing() {
    let [me, mine, friend] = ["own-me", "own-mine", "own-friend"].map(Pc::new);
    let _on = [&mine, &friend].map(Pc::host);
    me.ok(&["add", &mine.code(&[]), "--name", "mine", "--mine"]);
    // A code that would let me join, but I say that it is not mine.
    me.ok(&["add", &friend.code(&[]), "--name", "friend", "--not-mine"]);
    assert_eq!(me.ok(&["exec", "friend", "echo hi"]), "hi\n");
    assert_eq!(me.others(), ["mine"]);
    assert!(friend.others().is_empty());
    let known = friend.json("group.json").to_string();
    assert!(!known.contains(&me.id()) && !known.contains(&mine.id()));
    // It has no say over the group, and hints fit the kind of computer.
    let code = friend.code(&["--allow", "view"]);
    me.ok(&["add", &code, "--name", "friend"]);
    me.no(&["exec", "friend", "echo hi"], "llmrc pair --allow");
    let name = mine.name_of(&me);
    mine.ok(&["revoke", &name]);
    me.no(
        &["exec", "mine", "echo hi"],
        &format!("llmrc allow {name}\n"),
    );
}

#[test]
fn a_removed_computer_loses_access_whatever_else_fails() {
    let [a, b, c] = ["cut-a", "cut-b", "cut-c"].map(Pc::new);
    let _on = [&a, &c].map(Pc::host);
    b.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    c.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    let mut b_at_c = None;
    wait_for("c to hear of b", || {
        b_at_c = c.others().into_iter().find(|n| n != "a");
        b_at_c.is_some()
    });
    let device = a.json("group.json")["notes"][b.id()]["device"].clone();
    let allowed = || !a.json("peers.json")[device.as_str().unwrap()].is_null();
    assert!(allowed());
    // As after a crash or with a full disk.
    let hosts = a.state().join("hosts.json");
    let good = std::fs::read(&hosts).unwrap();
    std::fs::write(&hosts, "damaged").unwrap();
    c.ok(&["remove", &b_at_c.unwrap()]);
    wait_for("a to shut b out", || !allowed());
    // And the rest follows once it can.
    std::fs::write(&hosts, good).unwrap();
    wait_for("a to forget b", || a.others().len() == 1);
}

/// Keys that lead to the same private address. The second was ground out to do
/// so, which takes seconds, and goes before the first in every order.
const SAME_ADDRESS: [[u8; 32]; 2] = [[200; 32], {
    let mut k = [0; 32];
    [k[0], k[1]] = 47473u16.to_le_bytes();
    k
}];

#[test]
fn a_ground_key_takes_no_private_address() {
    let [a, victim, thief] = ["ip-a", "ip-victim", "ip-thief"].map(Pc::new);
    for (pc, key) in [&victim, &thief].into_iter().zip(SAME_ADDRESS) {
        let key = data_encoding::HEXLOWER.encode(&key);
        let file = pc.state().join("host.key");
        std::fs::write(file, key).unwrap();
    }
    let _on = [&a, &victim, &thief].map(Pc::host);
    victim.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    let ip = |at: &Pc, of: &Pc| at.json("group.json")["notes"][of.id()]["ip"].clone();
    let first = ip(&victim, &victim);
    assert_eq!(ip(&thief, &thief), first);
    wait_for("a to hear from the first", || ip(&a, &victim) == first);

    thief.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    // An honest newcomer takes another. Nobody has to make room for it.
    wait_for("the newcomer to move", || {
        let new = ip(&victim, &thief);
        !new.is_null() && new != first && ip(&a, &thief) == new
    });
    for pc in [&a, &victim, &thief] {
        assert_eq!(ip(pc, &victim), first);
        let holder = &pc.json("group.json")["ips"][first.as_str().unwrap()];
        assert_eq!(*holder, victim.id().as_str());
    }
}

#[test]
fn what_a_stolen_computer_brought_in_does_not_stay_unseen() {
    let [a, stolen, twin, printer] = [
        "brought-a",
        "brought-stolen",
        "brought-twin",
        "brought-printer",
    ]
    .map(Pc::new);
    let on = [&a, &stolen].map(Pc::host);
    stolen.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    // A second identity with the same login key, and one with its own.
    std::fs::copy(
        stolen.state().join("device.key"),
        twin.state().join("device.key"),
    )
    .unwrap();
    twin.ok(&["add", &stolen.code(&[]), "--name", "x", "--mine"]);
    printer.ok(&["add", &stolen.code(&[]), "--name", "x", "--mine"]);
    wait_for("a to hear of all", || a.others().len() == 3);
    let names = [&stolen, &twin, &printer].map(|pc| a.name_of(pc));
    let of_printer = |said: String| {
        let mut lines = said.lines();
        let line = lines.find(|l| l.starts_with(&format!("  {}  ", names[2])));
        line.unwrap().to_string()
    };
    let by = format!("introduced by {}", names[0]);
    assert!(of_printer(a.ok(&[])).ends_with(&by));

    // The window shows it next to the box that lets it in.
    let mut window = Clicks::new(&a);
    window.sees("who introduced it", |s| {
        let mut ours = s["ours"].as_array().into_iter().flatten();
        ours.any(|c| c["name"] == *names[2] && c["introduced_by"] == *names[0])
    });
    drop(window);

    let said = a.ok(&["remove", &names[0]]);
    // The one that is the same computer went with it. The other may be honest.
    assert_eq!(a.others(), [names[2].as_str()]);
    assert!(
        said.contains(&format!("llmrc remove {}\n", names[2])),
        "{said}"
    );
    assert!(
        said.contains(&format!("{} went with it", names[1])),
        "{said}"
    );
    assert!(of_printer(a.ok(&[])).ends_with(&format!("{by} (since removed)")));
    let said = a.ok(&["allow", &names[2]]);
    assert!(said.contains(&by), "{said}");

    // It cannot come back under that key either.
    drop(on);
    let _on = a.host();
    twin.no(&["add", &a.code(&[]), "--name", "a", "--mine"], "REMOVED");
}

#[test]
fn removal_reaches_one_that_knew_it_only_as_a_strangers() {
    let [a, b, lost] = ["stranger-a", "stranger-b", "stranger-lost"].map(Pc::new);
    let _on = a.host();
    b.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    let at_b = b.host();
    lost.ok(&["add", &b.code(&[]), "--name", "b", "--not-mine"]);
    let allowed = || b.json("peers.json").as_object().unwrap().len();
    assert_eq!(allowed(), 1);
    // It joins, and is removed again, while b is off.
    drop(at_b);
    lost.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    a.ok(&["remove", &a.name_of(&lost)]);
    let _at_b = b.host();
    wait_for("b to shut it out", || allowed() == 0);
}

#[test]
fn a_computer_that_was_removed_can_still_shut_others_out() {
    let [a, thief, c] = ["out-a", "out-thief", "out-c"].map(Pc::new);
    let _on = [&a, &thief].map(Pc::host);
    thief.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    assert_eq!(thief.ok(&["exec", "a", "echo hi"]), "hi\n");
    let group = a.json("group.json");
    let device = group["notes"][thief.id()]["device"].clone();
    let allowed = || !a.json("peers.json")[device.as_str().unwrap()].is_null();
    let name = a.name_of(&thief);
    // The thief is first.
    thief.ok(&["remove", "a"]);
    wait_for("a to hear that it was removed", || {
        a.ok(&[]).contains("It was removed")
    });
    assert!(allowed());
    let said = a.ok(&["remove", &name]);
    assert!(said.contains("llmrc leave"), "{said}");
    assert!(!allowed());
    // It cannot let anybody join either, and says what to do.
    let code = a.code(&[]);
    c.no(&["add", &code, "--mine"], "llmrc leave");
    c.no(&["add", &code, "--mine"], "llmrc leave"); // not used up
}

#[test]
fn commands() {
    let (pc, me, _host) = paired("cmd");
    let line = sh(
        "echo out; echo err >&2; exit 7",
        "echo out; [Console]::Error.WriteLine('err'); exit 7",
    );
    let o = me.run(&["exec", "office", line]);
    assert_eq!(
        (o.status.code(), text(&o.stdout), text(&o.stderr)),
        (Some(7), "out\n".into(), "err\n".into())
    );
    let quoted = me.ok(&["exec", "office", sh("echo \"it's £5\"", "echo \"it's £5\"")]);
    assert_eq!(quoted, "it's £5\n");
    let bad = me.run(&[
        "exec",
        "office",
        sh("ls /no/such/folder", "Get-Item C:\\no\\such\\folder"),
    ]);
    assert!(!bad.status.success());
    if cfg!(unix) {
        assert_eq!(
            me.ok(&["exec", "office", "--", "printf", "%s|", "a b", "$HOME"]),
            "a b|$HOME|"
        );
    }
    let mut c = me
        .cmd(&[
            "exec",
            "office",
            "--stdin",
            sh("tr a-z A-Z", "$input | % { $_.ToUpper() }"),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(b"hello\n").unwrap();
    assert_eq!(text(&c.wait_with_output().unwrap().stdout), "HELLO\n");
    let nap = sh("sleep 30", "Start-Sleep 30");
    assert_eq!(
        me.run(&["exec", "office", "--timeout", "1", nap])
            .status
            .code(),
        Some(124)
    );
    me.no(
        &["exec", "office", "--cwd", "/no/such", "echo hi"],
        "NO_SUCH_FOLDER",
    );

    // A lot of output arrives whole and in order.
    let many = me.ok(&["exec", "office", sh("seq 1 200000", "1..20000")]);
    let want = if cfg!(windows) { 20_000 } else { 200_000 };
    assert!(
        many.lines()
            .enumerate()
            .all(|(i, l)| l == (i + 1).to_string())
    );
    assert_eq!(many.lines().count(), want);

    // Started, left, and picked up later with nothing lost.
    let out = me.ok(&[
        "exec",
        "office",
        "--detach",
        sh(
            "echo one; sleep 1; echo two; exit 3",
            "echo one; Start-Sleep 1; echo two; exit 3",
        ),
    ]);
    let id = out
        .lines()
        .next()
        .unwrap()
        .strip_prefix("started: ")
        .unwrap()
        .to_string();
    for _ in 0..2 {
        let o = me.run(&["op", "office", &id]);
        assert_eq!(
            (o.status.code(), text(&o.stdout)),
            (Some(3), "one\ntwo\n".into())
        );
    }
    assert!(me.ok(&["op", "office"]).contains(&format!("{id}  exit 3")));
    me.no(&["op", "office", "nosuchid"], "UNKNOWN_OP");

    // Another device, even with every permission, cannot see or touch it.
    let other = Pc::new("cmd-other");
    let mut add = other
        .cmd(&["add", "-", "--name", "office", "--mine"]) // the code can be piped in
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(add.stdin.take().unwrap(), "{}", pc.code(&[])).unwrap();
    assert!(add.wait().unwrap().success());
    assert!(!other.ok(&["op", "office"]).contains(&id));
    other.no(&["op", "office", &id], "UNKNOWN_OP");
    other.no(&["op", "office", &id, "--kill"], "UNKNOWN_OP");

    // Exit codes too big for this side still count as failures.
    if cfg!(windows) {
        let o = me.run(&["exec", "office", "exit 256"]);
        assert_eq!(o.status.code(), Some(1), "{}", text(&o.stderr));
    }
    // A full disk here is reported once, not retried for ever.
    if cfg!(target_os = "linux") {
        let full = std::fs::File::options().write(true).open("/dev/full");
        let mut c = me.cmd(&["exec", "office", "echo hi"]);
        let o = c.stdout(full.unwrap()).stderr(Stdio::piped()).spawn();
        let o = o.unwrap().wait_with_output().unwrap();
        assert!(text(&o.stderr).contains("OUTPUT_FAILED"));
    }

    // The activity log says what happened without the private parts.
    let log = pc.log();
    assert!(log.contains("\"echo\""));
    assert!(!log.contains("it's £5"));
}

#[test]
fn files_and_ports() {
    let (pc, me, _host) = paired("files");
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i * 7 % 251) as u8).collect();
    let (src, back) = (me.0.join("big.bin"), me.0.join("back.bin"));
    std::fs::write(&src, &big).unwrap();
    let there = format!("office:{}/", path(&pc.0));
    me.ok(&["cp", path(&src), &there]);
    assert_eq!(std::fs::read(pc.0.join("big.bin")).unwrap(), big);
    me.ok(&["cp", &format!("{there}big.bin"), path(&back)]);
    assert_eq!(std::fs::read(&back).unwrap(), big);
    me.no(&["cp", &format!("{there}missing"), "x"], "NOT_FOUND");
    me.no(&["cp", &there, "x"], "NOT_A_FILE");

    // Being allowed to copy files must not lead to every other permission.
    let some = Pc::new("files-only");
    some.ok(&["add", &pc.code(&["--allow", "files"]), "--name", "office"]);
    let state = pc.state();
    let before = std::fs::read(state.join("peers.json")).unwrap();
    std::fs::create_dir(pc.0.join("sub")).unwrap();
    let sly = pc.0.join("sub").join("..").join("state");
    let ways = vec![state.clone(), sly];
    #[cfg(unix)]
    let ways = {
        let link = pc.0.join("link");
        std::os::unix::fs::symlink(&state, &link).unwrap();
        [ways, vec![link]].concat()
    };
    // Every file on a Mac has a number, which is a name too.
    #[cfg(target_os = "macos")]
    let ways = {
        use std::os::unix::fs::MetadataExt;
        let vol = |p: &Path| {
            let m = std::fs::metadata(p).unwrap();
            PathBuf::from(format!("/.vol/{}/{}", m.dev(), m.ino()))
        };
        for file in ["peers.json", "host.key", "device.key"] {
            let there = format!("office:{}", path(&vol(&state.join(file))));
            some.no(&["cp", &there, path(&some.0.join("got"))], "NO_ACCESS");
        }
        [ways, vec![vol(&state)]].concat()
    };
    // One file with a second name elsewhere.
    #[cfg(unix)]
    {
        let twin = pc.0.join("twin");
        std::fs::hard_link(state.join("host.key"), &twin).unwrap();
        let there = format!("office:{}", path(&twin));
        some.no(&["cp", &there, path(&some.0.join("got"))], "NO_ACCESS");
    }
    for dir in &ways {
        for file in ["peers.json", "host.key", "device.key", "new"] {
            let there = format!("office:{}", path(&dir.join(file)));
            some.no(&["cp", &there, path(&some.0.join("got"))], "NO_ACCESS");
            some.no(&["cp", path(&src), &there], "NO_ACCESS");
        }
        some.no(
            &["cp", path(&src), &format!("office:{}/", path(dir))],
            "NO_ACCESS",
        );
    }
    assert!(!some.0.join("got").exists() && !state.join("new").exists());
    assert_eq!(std::fs::read(state.join("peers.json")).unwrap(), before);

    let far = TcpListener::bind("127.0.0.1:0").unwrap();
    let far_port = far.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in far.incoming() {
            let mut c = c.unwrap();
            let mut b = vec![];
            c.read_to_end(&mut b).unwrap();
            b.reverse();
            c.write_all(&b).unwrap();
        }
    });
    let near = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let _fwd = Sharing(
        me.cmd(&["forward", "office", &format!("{near}:{far_port}")])
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let mut c = None;
    wait_for("the forwarded port", || {
        c = TcpStream::connect(("127.0.0.1", near)).ok();
        c.is_some()
    });
    let mut c = c.unwrap();
    c.write_all(b"abc").unwrap();
    c.shutdown(std::net::Shutdown::Write).unwrap();
    let mut got = String::new();
    c.read_to_string(&mut got).unwrap();
    assert_eq!(got, "cba");

    // A program that hangs up is passed on, with nothing of ours mixed in,
    // and is not an error worth noting.
    let rude = TcpListener::bind("127.0.0.1:0").unwrap();
    let rude_port = rude.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for c in rude.incoming() {
            let mut c = c.unwrap();
            c.write_all(b"some").unwrap();
            // The wait lets "some" arrive first.
            c.peek(&mut [0]).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            hang_up(c);
        }
    });
    let near = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let spec = format!("{near}:{rude_port}");
    let mut fwd = me.cmd(&["forward", "office", &spec]);
    let _fwd = Sharing(fwd.stdout(Stdio::null()).spawn().unwrap());
    let mut c = None;
    wait_for("the second forwarded port", || {
        c = TcpStream::connect(("127.0.0.1", near)).ok();
        c.is_some()
    });
    let mut c = c.unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    c.write_all(b"never read").unwrap();
    let (mut got, mut b) = (vec![], [0; 256]);
    let end = loop {
        match c.read(&mut b) {
            Ok(n @ 1..) => got.extend(&b[..n]),
            end => break end,
        }
    };
    assert_eq!(text(&got), "some");
    // A tidy end here would make cut data look complete.
    let end = end.map_err(|e| e.kind());
    assert_eq!(end, Err(std::io::ErrorKind::ConnectionReset));
    assert!(!pc.state().join("error.log").exists());

    // Linux says this file is longer than it is, like one cut short halfway.
    if cfg!(target_os = "linux") {
        let half = me.0.join("half");
        let from = "office:/sys/class/net/lo/mtu";
        me.no(&["cp", from, path(&half)], "CUT_SHORT");
        assert!(!half.exists());
    }
}

#[test]
fn emergency_stop() {
    let (pc, me, _host) = paired("stop");
    let marker = pc.0.join("still-running");
    let touch = if cfg!(windows) {
        format!("Start-Sleep 4; Set-Content '{}' x", path(&marker))
    } else {
        format!("sleep 4; echo x > '{}'", path(&marker))
    };
    let mut long = me
        .cmd(&["exec", "office", &touch])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the long command", || {
        me.ok(&["op", "office"]).contains("running")
    });
    pc.ok(&["stop"]);
    wait_for("the link to be cut", || long.try_wait().unwrap().is_some());
    assert!(!long.wait().unwrap().success());
    me.no(&["exec", "office", "echo hi"], "STOPPED");
    std::thread::sleep(Duration::from_secs(4));
    assert!(!marker.exists(), "the command kept running after stop");
    pc.ok(&["resume"]);
    me.ok(&["exec", "office", "echo hi"]);
}

// ---- callers and hosts that do not behave ----

use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey,
    endpoint::{Connection, RecvStream, SendStream, presets},
};
use serde_json::{Value, json};

const ALPN: &[u8] = b"llmrc/2";

/// An endpoint at this address, which knows nothing of llmrc's own rules.
async fn endpoint(at: &str, key: SecretKey) -> Endpoint {
    let b = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled);
    let b = b.secret_key(key).alpns(vec![ALPN.to_vec()]);
    let b = b.clear_ip_transports().bind_addr((at, 0)).unwrap();
    b.bind().await.unwrap()
}

/// Where the host of this computer listens, on this computer.
fn local(pc: &Pc) -> EndpointAddr {
    let id: EndpointId = pc.id().parse().unwrap();
    let port = pc.json("port.json").as_u64().unwrap() as u16;
    EndpointAddr::new(id).with_ip_addr(([127, 0, 0, 1], port).into())
}

async fn put(s: &mut SendStream, v: &Value) {
    let b = serde_json::to_vec(v).unwrap();
    let _ = s.write_all(&(b.len() as u32).to_be_bytes()).await;
    let _ = s.write_all(&b).await;
}

async fn get(r: &mut RecvStream) -> Value {
    let mut head = [0; 4];
    r.read_exact(&mut head).await.unwrap();
    let mut b = vec![0; u32::from_be_bytes(head) as usize];
    r.read_exact(&mut b).await.unwrap();
    serde_json::from_slice(&b).unwrap()
}

/// Logs in as this computer, and gives the answer.
async fn login(ep: &Endpoint, me: &Pc, to: &EndpointAddr) -> (Connection, Value) {
    let key = std::fs::read_to_string(me.state().join("device.key")).unwrap();
    let key = data_encoding::HEXLOWER
        .decode(key.trim().as_bytes())
        .unwrap();
    let key = SecretKey::from_bytes(&key.try_into().unwrap());
    let conn = ep.connect(to.clone(), ALPN).await.unwrap();
    let mut binding = [0; 32];
    conn.export_keying_material(&mut binding, b"llmrc-auth-v1", b"")
        .unwrap();
    let (host, from) = (to.id, ep.id());
    let msg = [
        &b"llmrc-auth-v1"[..],
        host.as_bytes(),
        from.as_bytes(),
        &binding,
    ]
    .concat();
    let sig = data_encoding::HEXLOWER.encode(&key.sign(&msg).to_bytes());
    let (mut s, mut r) = conn.open_bi().await.unwrap();
    let hello = json!({ "device": key.public().to_string(), "name": "x", "sig": sig });
    put(&mut s, &hello).await;
    (conn, get(&mut r).await)
}

async fn ask(conn: &Connection, req: &Value) -> Value {
    let (mut s, mut r) = conn.open_bi().await.unwrap();
    // It may answer before it has read all of it.
    let (_, answer) = tokio::join!(put(&mut s, req), get(&mut r));
    answer
}

fn run_async<T>(f: impl Future<Output = T>) -> T {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let out = rt.block_on(f);
    rt.shutdown_background();
    out
}

/// Somebody who only holds on to connections, from addresses we do not know.
#[cfg(target_os = "linux")] // elsewhere there is only 127.0.0.1
#[test]
fn idle_strangers_do_not_keep_the_owner_out() {
    let (pc, me, _host) = paired("idle");
    let to = local(&pc);
    run_async(async {
        let held = Arc::new(Mutex::new(0));
        for at in ["127.0.0.2", "127.0.0.3"] {
            let ep = endpoint(at, SecretKey::generate()).await;
            for _ in 0..40 {
                let (ep, to, held) = (ep.clone(), to.clone(), held.clone());
                tokio::spawn(async move {
                    loop {
                        if let Ok(c) = ep.connect(to.clone(), ALPN).await {
                            *held.lock().unwrap() += 1;
                            c.closed().await;
                            *held.lock().unwrap() -= 1;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                });
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        // No more than a few each.
        let now = *held.lock().unwrap();
        for _ in 0..5 {
            let start = Instant::now();
            assert_eq!(me.ok(&["exec", "office", "echo hi"]), "hi\n");
            assert!(start.elapsed() < Duration::from_secs(5));
        }
        assert!((8..=20).contains(&now), "{now} connections held");
    });
}

/// Even from the address that the owner uses too.
#[test]
fn idle_connections_make_way() {
    let (pc, me, _host) = paired("way");
    let to = local(&pc);
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        for _ in 0..40 {
            let (ep, to) = (ep.clone(), to.clone());
            tokio::spawn(async move {
                let c = ep.connect(to, ALPN).await;
                std::future::pending::<()>().await;
                drop(c);
            });
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let start = Instant::now();
        assert_eq!(me.ok(&["exec", "office", "echo hi"]), "hi\n");
        assert!(start.elapsed() < Duration::from_secs(4));
    });
}

/// As an agent may, and all from one address.
#[test]
fn many_commands_at_once_all_get_in() {
    let (_pc, me, _host) = paired("many");
    let start = |_| {
        let mut c = me.cmd(&["exec", "office", "echo hi"]);
        c.stdout(Stdio::piped()).spawn().unwrap()
    };
    let all: Vec<_> = (0..40).map(start).collect();
    for c in all {
        assert_eq!(text(&c.wait_with_output().unwrap().stdout), "hi\n");
    }
}

/// Hands on what arrives a second later, and remembers who sent it.
fn slowly(
    from: Arc<std::net::UdpSocket>,
    seen: Arc<Mutex<Option<std::net::SocketAddr>>>,
    send: impl Fn(&[u8]) + Send + 'static,
) {
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
    std::thread::spawn(move || {
        for (at, p) in rx {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            send(&p);
        }
    });
    std::thread::spawn(move || {
        let mut b = [0; 2000];
        loop {
            let Ok((n, a)) = from.recv_from(&mut b) else {
                continue;
            };
            *seen.lock().unwrap() = Some(a);
            let at = Instant::now() + Duration::from_secs(1);
            if tx.send((at, b[..n].to_vec())).is_err() {
                return;
            }
        }
    });
}

/// One second each way, as by satellite on a bad day.
#[test]
fn a_slow_link_still_gets_in() {
    let (pc, me) = (Pc::new("slow-host"), Pc::new("slow-me"));
    let _host = pc.host();
    me.ok(&["add", &pc.code(&[]), "--name", "office", "--not-mine"]);
    let port = pc.json("port.json").as_u64().unwrap() as u16;
    let front = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    let back = Arc::new(std::net::UdpSocket::bind("127.0.0.1:0").unwrap());
    back.connect(("127.0.0.1", port)).unwrap();
    let caller = Arc::new(Mutex::new(None));
    let (f, b, c) = (front.clone(), back.clone(), caller.clone());
    slowly(front.clone(), caller, move |p| drop(b.send(p)));
    let to_caller = move |p: &[u8]| {
        if let Some(a) = *c.lock().unwrap() {
            let _ = f.send_to(p, a);
        }
    };
    slowly(back, Arc::default(), to_caller);
    let mut hosts = me.json("hosts.json");
    hosts["office"]["addrs"] = json!([front.local_addr().unwrap()]);
    std::fs::write(me.state().join("hosts.json"), hosts.to_string()).unwrap();
    let start = Instant::now();
    assert_eq!(me.ok(&["exec", "office", "echo hi"]), "hi\n");
    assert!(start.elapsed() > Duration::from_secs(3), "it was not slow");
}

#[test]
fn a_wrong_code_changes_and_holds_up_nothing() {
    let (pc, other) = (Pc::new("wrong-host"), Pc::new("wrong-other"));
    let _host = pc.host();
    let old = pc.code(&[]);
    let code = pc.code(&[]);
    let file = pc.state().join("pairing.json");
    let written = || std::fs::metadata(&file).unwrap().modified().unwrap();
    let before = written();
    // While another llmrc there is busy with its files.
    let lock = std::fs::File::options()
        .append(true)
        .read(true)
        .open(pc.state().join("state.lock"))
        .unwrap();
    lock.lock().unwrap();
    other.no(&["add", &old, "--mine"], "BAD_CODE");
    lock.unlock().unwrap();
    other.no(&["add", &old, "--mine"], "BAD_CODE");
    assert_eq!(written(), before);
    other.ok(&["add", &code, "--mine"]);
}

#[test]
fn strangers_do_not_hear_that_sharing_is_stopped() {
    let (pc, me, _host) = paired("quiet");
    let (guest, other) = (Pc::new("quiet-guest"), Pc::new("quiet-other"));
    guest.ok(&["add", &pc.code(&["--allow", "view"]), "--name", "office"]);
    for line in pc.ok(&["devices"]).lines().filter(|l| l.ends_with("view")) {
        pc.ok(&["revoke", line.split_whitespace().nth(1).unwrap()]);
    }
    let old = pc.code(&[]);
    let code = pc.code(&[]);
    pc.ok(&["stop"]);
    guest.no(&["ping", "office"], "NOT_PAIRED");
    other.no(&["add", &old, "--mine"], "BAD_CODE");
    me.no(&["ping", "office"], "STOPPED");
    other.no(&["add", &code, "--mine"], "STOPPED");
    pc.ok(&["resume"]);
    other.ok(&["add", &code, "--mine"]); // not used up
}

#[test]
fn a_guest_has_a_limited_share() {
    let (pc, guest) = (Pc::new("share-host"), Pc::new("share-guest"));
    let _host = pc.host();
    guest.ok(&["add", &pc.code(&["--allow", "view"]), "--name", "office"]);
    let to = local(&pc);
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        let (conn, hi) = login(&ep, &guest, &to).await;
        assert!(hi["Ok"].is_object(), "{hi}");
        // More than it could need, and then much more than that.
        let spawn = json!({ "cmd": ["x".repeat(3 << 20)] });
        let long = json!({ "Exec": { "op": "a", "spawn": spawn, "from": 0 } });
        let no = ask(&conn, &long).await;
        assert_eq!(no["Err"]["code"], "NOT_ALLOWED", "{no}");
        assert!(no.to_string().contains("that much"), "{no}");

        let mut all = vec![];
        for _ in 0..40 {
            let (conn, hi) = login(&ep, &guest, &to).await;
            if let Some(no) = hi.get("Err") {
                assert_eq!(no["code"], "TOO_MANY", "{no}");
                break;
            }
            all.push(conn);
        }
        assert_eq!(all.len(), 31);
        drop((conn, all));
        // And it can come back once those have ended.
        let mut hi = Value::Null;
        for _ in 0..50 {
            hi = login(&ep, &guest, &to).await.1;
            if hi["Ok"].is_object() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(hi["Ok"].is_object(), "{hi}");

        // Requests that never arrive in full.
        let conns = [0; 5].map(|_| login(&ep, &guest, &to));
        let mut open = vec![];
        for c in conns {
            let (c, _) = c.await;
            for _ in 0..15 {
                let (mut s, r) = c.open_bi().await.unwrap();
                s.write_all(&[0]).await.unwrap();
                open.push((c.clone(), s, r));
            }
        }
        let (_, _, r) = open.last_mut().unwrap();
        let no = get(r).await;
        assert_eq!(no["Err"]["code"], "TOO_MANY", "{no}");
    });
}

#[test]
fn news_has_a_limit_too() {
    let (pc, me, _host) = paired("gossip");
    let to = local(&pc);
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        let (conn, _) = login(&ep, &me, &to).await;
        let news = |n| json!({ "News": { "notes": [], "removed": ["x".repeat(n)] } });
        assert!(ask(&conn, &news(900_000)).await["Ok"].is_object());
        let no = ask(&conn, &news(1_100_000)).await;
        assert_eq!(no["Err"]["code"], "TOO_LARGE", "{no}");
        // Long input for a command is another matter.
        let input = vec![b'x'; 4 << 20];
        let spawn = json!({ "cmd": ["wc", "-c"], "stdin": input });
        let run = json!({ "Exec": { "op": "a", "spawn": spawn, "from": 0 } });
        if cfg!(unix) {
            assert!(ask(&conn, &run).await.get("Ok").is_some());
        }
    });
}

#[cfg(unix)]
#[test]
fn a_guest_cannot_flood_the_log() {
    let (pc, guest) = (Pc::new("flood-host"), Pc::new("flood-guest"));
    let mut host = pc.host();
    guest.ok(&["add", &pc.code(&["--allow", "view"]), "--name", "office"]);
    let to = local(&pc);
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        for _ in 0..3 {
            let (conn, _) = login(&ep, &guest, &to).await;
            for _ in 0..15 {
                // Allowed: a picture, of no part of the screen.
                let shot = json!({ "max_width": 64, "region": [2, 0, 0, 0], "jpeg": true, "settle_ms": 0 });
                ask(&conn, &json!({ "Act": { "events": [], "shot": shot } })).await;
                // Not allowed.
                ask(&conn, &json!("Ops")).await;
            }
        }
    });
    let lines = |what: &str| pc.log().lines().filter(|l| l.contains(what)).count();
    assert_eq!(lines(") act 0 actions, picture: true"), 5);
    assert_eq!(lines(") refused ops"), 5);
    // What was only counted is there at the end at the latest.
    assert_eq!(unsafe { libc::kill(host.0.id() as i32, libc::SIGTERM) }, 0);
    host.0.wait().unwrap();
    for what in ["act 0 actions, picture: true", "refused ops"] {
        let all = pc.log();
        let more = all
            .lines()
            .find(|l| l.contains(" more like this") && l.ends_with(what));
        assert!(more.is_some_and(|l| l.contains(" 40 more")), "{all}");
    }
}

/// A host that lets us in and then does `next`.
fn bad_host<F: Future<Output = ()> + Send>(
    me: &Pc,
    next: impl Fn(Connection, SendStream) -> F + Send + Sync + 'static,
    test: impl FnOnce(),
) {
    run_async(async {
        let key = SecretKey::generate();
        let ep = endpoint("127.0.0.1", key.clone()).await;
        let at = ep.bound_sockets()[0];
        let known = json!({ "bad": { "id": key.public().to_string(), "relay": "none", "addrs": [at], "os": "" } });
        std::fs::write(me.state().join("hosts.json"), known.to_string()).unwrap();
        let next = Arc::new(next);
        tokio::spawn(async move {
            while let Some(c) = ep.accept().await {
                let Ok(c) = c.await else { continue };
                let (mut s, mut r) = c.accept_bi().await.unwrap();
                get(&mut r).await;
                let all = ["view", "control", "shell", "files", "forward"];
                put(&mut s, &json!({ "Ok": { "name": "bad", "os": "x", "run": "1", "scopes": all, "addrs": [at], "group": null } })).await;
                s.finish().unwrap();
                let (s, mut r) = c.accept_bi().await.unwrap();
                get(&mut r).await;
                next(c, s).await;
            }
        });
        tokio::task::block_in_place(test);
    });
}

#[test]
fn a_bad_host_cannot_crash_or_fill_this_side() {
    let me = Pc::new("bad-me");
    let run = ["exec", "bad", "--patience", "0", "echo hi"];
    let calm = |said: &str| !said.contains("panicked") && !said.contains('\x1b');

    // "Yes" where there is nothing to say yes to.
    let yes_yes = |c: Connection, mut s: SendStream| async move {
        put(&mut s, &json!({ "Ok": null })).await;
        put(&mut s, &json!({ "Ok": null })).await;
        c.closed().await;
    };
    bad_host(&me, yes_yes, || {
        let o = me.run(&run);
        let said = text(&o.stderr);
        assert!(!o.status.success() && calm(&said), "{said}");
        assert!(said.contains("unexpected"), "{said}");
    });

    // The reason for hanging up is for a terminal to show.
    let rude = |c: Connection, s: SendStream| async move {
        c.close(7u32.into(), b"\x1b[2J\x1b]0;owned\x07bye");
        drop(s); // sooner, it could be a tidy end, without a reason
    };
    bad_host(&me, rude, || {
        for cmd in [
            &run[..],
            &["shot", "bad"],
            &["cp", "bad:x", "y"],
            &["op", "bad"],
        ] {
            let said = text(&me.run(cmd).stderr);
            assert!(said.contains("bye"), "{said}");
            assert!(calm(&said), "{said:?}");
        }
    });

    // A piece of output of 4 GB, which is never complete.
    let endless = |c: Connection, mut s: SendStream| async move {
        put(&mut s, &json!({ "Ok": null })).await;
        let mut part = vec![b'x'; 1 << 20];
        part[..6].copy_from_slice(&[b'd', 1, 0xff, 0xff, 0xff, 0xff]);
        for _ in 0..200 {
            let _ = s.write_all(&(part.len() as u32).to_be_bytes()).await;
            if s.write_all(&part).await.is_err() {
                break;
            }
            part[1..].fill(b'x');
        }
        c.closed().await;
    };
    bad_host(&me, endless, || {
        let mut c = me.cmd(&run).stderr(Stdio::piped()).spawn().unwrap();
        wait_for("it to be refused", || c.try_wait().unwrap().is_some());
        let said = text(&c.wait_with_output().unwrap().stderr);
        assert!(said.contains("larger than"), "{said}");
    });
}

/// Live views, and pictures that take their time.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Xvfb; run with --include-ignored"]
fn a_device_cannot_watch_without_end() {
    let (pc, me, first) = paired("watch");
    drop(first);
    let (_screen, name) = own_screen(&[]);
    let port = pc.state().join("port.json");
    let written = || std::fs::metadata(&port).and_then(|m| m.modified()).ok();
    let before = written();
    let mut c = pc.cmd(&["host", "--service"]);
    c.env_remove("WAYLAND_DISPLAY")
        .env_remove("XDG_SESSION_TYPE");
    let c = c.env("DISPLAY", &name).stdout(Stdio::null());
    let _host = Sharing(c.spawn().unwrap());
    wait_for("the host to start", || written() != before);
    let to = local(&pc);
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        let (conn, _) = login(&ep, &me, &to).await;
        let view = json!({ "View": { "max_width": 320, "fps": 1 } });
        let wait = json!({ "Act": { "events": [{ "Wait": 4000 }], "shot": null } });
        for (req, name) in [(view, "live views"), (wait, "pictures")] {
            let mut open = vec![];
            for _ in 0..4 {
                let (mut s, r) = conn.open_bi().await.unwrap();
                put(&mut s, &req).await;
                open.push((s, r));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            let no = ask(&conn, &req).await;
            assert_eq!(no["Err"]["code"], "TOO_MANY", "{no}");
            assert!(no.to_string().contains(name), "{no}");
            for (_, r) in &mut open {
                assert!(get(r).await.get("Ok").is_some());
            }
        }
    });
}

/// The host freezes for longer than a link can stay silent, as if a laptop
/// had changed networks. The command must finish once, with all its output.
#[cfg(unix)]
#[test]
fn a_dropped_link_loses_nothing() {
    let (pc, me, host) = paired("drop");
    let signal = |s: i32| assert_eq!(unsafe { libc::kill(host.0.id() as i32, s) }, 0);
    let count = pc.0.join("runs");
    let line = format!(
        "echo x >> '{}'; for i in $(seq 1 40); do echo $i; sleep 0.1; done; exit 9",
        path(&count)
    );
    let run = me
        .cmd(&["exec", "office", &line])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for("the command to start", || count.exists());
    std::thread::sleep(Duration::from_secs(1));
    signal(libc::SIGSTOP);
    // The link ends after 15 silent seconds, counted from the last thing heard or
    // from the sign of life sent up to 4 seconds after that.
    std::thread::sleep(Duration::from_secs(21));
    signal(libc::SIGCONT);
    let o = run.wait_with_output().unwrap();
    let want: String = (1..=40).map(|i| format!("{i}\n")).collect();
    assert!(
        text(&o.stderr).contains("link lost"),
        "the link never dropped: {}",
        text(&o.stderr)
    );
    assert_eq!((o.status.code(), text(&o.stdout)), (Some(9), want));
    assert_eq!(std::fs::read_to_string(count).unwrap(), "x\n");
}

/// If the host itself is restarted, its commands are gone. The caller must be
/// told the result is unknown, never have the command run a second time.
#[test]
fn a_restarted_host_never_repeats_a_command() {
    let (pc, me, host) = paired("again");
    let count = pc.0.join("runs");
    let line = if cfg!(windows) {
        format!("Add-Content '{}' x; Start-Sleep 60", path(&count))
    } else {
        format!("echo x >> '{}'; sleep 60", path(&count))
    };
    let mut run = me.cmd(&["exec", "office", &line]);
    let run = run.stderr(Stdio::piped()).spawn().unwrap();
    wait_for("the command to start", || count.exists());
    std::thread::sleep(Duration::from_millis(500));
    drop(host); // killed, as in a crash
    let _host = pc.host();
    let o = run.wait_with_output().unwrap();
    assert!(!o.status.success());
    let said = text(&o.stderr);
    assert!(said.contains("UNKNOWN_OP"), "{said}");
    assert_eq!(text(&std::fs::read(count).unwrap()), "x\n");
}

/// Stopping the host ends its commands, even one that ignores polite requests.
#[cfg(unix)]
#[test]
fn stopping_the_host_ends_stubborn_commands() {
    let (pc, me, mut host) = paired("stubborn");
    let (up, late) = (pc.0.join("up"), pc.0.join("late"));
    let line = format!(
        "trap '' TERM; echo x > '{}'; sleep 5; echo x > '{}'",
        path(&up),
        path(&late)
    );
    me.ok(&["exec", "office", "--detach", &line]);
    wait_for("the command to start", || up.exists());
    let started = Instant::now();
    assert_eq!(unsafe { libc::kill(host.0.id() as i32, libc::SIGTERM) }, 0);
    assert!(host.0.wait().unwrap().success());
    std::thread::sleep(Duration::from_secs(6).saturating_sub(started.elapsed()));
    assert!(!late.exists(), "the command outlived the host");
}

/// Only a person starting `llmrc host` gets a code without asking.
#[test]
fn starting_by_itself_opens_no_door() {
    let (pc, me) = (Pc::new("door-host"), Pc::new("door-me"));
    let pending = pc.state().join("pairing.json");
    let mut c = pc.cmd(&["host", "--service"]);
    let service = Sharing(c.stdout(Stdio::null()).spawn().unwrap());
    let port = pc.state().join("port.json");
    wait_for("the service to start", || port.exists());
    std::thread::sleep(Duration::from_secs(1));
    assert!(!pending.exists());
    // So the code the owner asks for is the only one, with their limits.
    let code = pc.code(&["--allow", "view"]);
    let said = me.ok(&["add", &code, "--name", "office", "--mine"]);
    assert!(said.contains("You may use: view."), "{said}");
    me.no(&["exec", "office", "echo hi"], "NOT_ALLOWED");
    drop(service);

    let pc = Pc::new("door-person");
    let mut c = pc.cmd(&["host"]);
    let mut host = Sharing(c.stdout(Stdio::piped()).spawn().unwrap());
    let mut out = BufReader::new(host.0.stdout.take().unwrap()).lines();
    let code = out.find_map(|l| find_code(&l.unwrap())).unwrap();
    me.ok(&["add", &code, "--name", "second", "--mine"]);
}

/// On Windows sharing belongs to the icon next to the clock, and must never go on
/// without it.
#[test]
fn sharing_can_end_with_whoever_started_it() {
    let pc = Pc::new("tied");
    let port = pc.state().join("port.json");
    let mut c = pc.cmd(&["host", "--service", "--tied"]);
    c.stdin(Stdio::piped()).stdout(Stdio::null());
    let mut host = Sharing(c.spawn().unwrap());
    wait_for("the host to start", || port.exists());
    std::thread::sleep(Duration::from_secs(1));
    assert!(host.0.try_wait().unwrap().is_none());
    drop(host.0.stdin.take());
    wait_for("the host to end", || host.0.try_wait().unwrap().is_some());
    assert!(host.0.wait().unwrap().success());
}

#[test]
fn the_guide_for_agents_replaces_only_its_own() {
    let pc = Pc::new("guide");
    let claude = pc.0.join("claude");
    let file = claude.join("skills/llmrc/SKILL.md");
    let aside = file.with_file_name("SKILL.old.md");
    let run = |args: &[&str]| {
        let mut c = pc.cmd(&[&["installer", "skill"], args].concat());
        c.env("CLAUDE_CONFIG_DIR", &claude).output().unwrap()
    };
    let good = |args: &[&str]| {
        let o = run(args);
        assert!(o.status.success(), "{}", text(&o.stderr));
    };
    let read = |f: &Path| std::fs::read_to_string(f).unwrap();
    let guide = pc.ok(&["skill"]);

    good(&[]);
    good(&[]);
    assert_eq!(read(&file), guide);
    // One of an older version, which we wrote ourselves.
    std::fs::write(&file, "older").unwrap();
    std::fs::write(pc.state().join("skill.json"), "\"older\"").unwrap();
    good(&[]);
    assert_eq!(read(&file), guide);
    assert!(!aside.exists());
    good(&["--off"]);
    assert!(!file.parent().unwrap().exists());

    // Put there by hand, before the installer did it.
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "by hand").unwrap();
    good(&["--off"]);
    assert_eq!(read(&file), "by hand");
    good(&[]);
    assert_eq!((read(&file), read(&aside)), (guide, "by hand".into()));

    // Changed since.
    std::fs::write(&file, "my own").unwrap();
    let o = run(&[]);
    assert!(text(&o.stderr).contains("was changed by somebody"));
    assert!(!o.status.success());
    good(&["--off"]);
    assert_eq!(read(&file), "my own");
    // Also if it is switched on again, as by installing anew.
    assert!(!run(&[]).status.success());
    assert_eq!(
        (read(&file), read(&aside)),
        ("my own".into(), "by hand".into())
    );
    // Nor is the one set aside ever written over.
    std::fs::remove_file(pc.state().join("skill.json")).unwrap();
    assert!(text(&run(&[]).stderr).contains("is not ours"));
    assert_eq!(
        (read(&file), read(&aside)),
        ("my own".into(), "by hand".into())
    );
}

/// A terminal on this side, as a person would have.
struct Screenful {
    out: Arc<Mutex<Vec<u8>>>,
    keys: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    _pair: portable_pty::PtyPair,
}

impl Drop for Screenful {
    fn drop(&mut self) {
        // Windows waits for the program when its terminal is closed.
        let _ = self.child.kill();
    }
}

impl Screenful {
    fn open(pc: &Pc) -> Self {
        let pair = portable_pty::native_pty_system()
            .openpty(Default::default())
            .unwrap();
        let mut c = portable_pty::CommandBuilder::new(BIN);
        c.args(["shell", "office"]);
        c.env("LLMRC_HOME", pc.state());
        let child = pair.slave.spawn_command(c).unwrap();
        let out = Arc::new(Mutex::new(vec![]));
        let (mut r, o) = (pair.master.try_clone_reader().unwrap(), out.clone());
        std::thread::spawn(move || {
            let mut b = [0; 4096];
            while let Ok(n @ 1..) = r.read(&mut b) {
                o.lock().unwrap().extend(&b[..n]);
            }
        });
        let mut keys = pair.master.take_writer().unwrap();
        if cfg!(windows) {
            // The console asks where the cursor is before it shows anything.
            keys.write_all(b"\x1b[1;1R").unwrap();
        }
        Self {
            out,
            keys,
            child,
            _pair: pair,
        }
    }
    fn sees(&self, want: &str) {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            let screen = text(&self.out.lock().unwrap());
            if screen.contains(want) {
                return;
            }
            assert!(Instant::now() < end, "no {want:?} in: {screen:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// The exit code, or what was on the screen if it never ends.
    fn ends(&mut self) -> u32 {
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s.exit_code();
            }
            let screen = text(&self.out.lock().unwrap());
            assert!(Instant::now() < end, "still open, showing: {screen:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn enter(&mut self, line: &str) {
        self.keys.write_all(line.as_bytes()).unwrap();
        self.keys.write_all(b"\r").unwrap();
    }
}

#[test]
fn terminal() {
    let (pc, me, _host) = paired("term");
    let mut t = Screenful::open(&me);
    t.enter(sh("echo first-$((40+2))", "echo first-$(40+2)"));
    t.sees("first-42");
    t.keys.write_all(b"\x1d").unwrap(); // Ctrl+] leaves it running
    assert_eq!(t.ends(), 0);

    let mut t = Screenful::open(&me);
    t.sees("first-42"); // the earlier screen is still there
    t.enter("exit 5");
    assert_eq!(t.ends(), 5);
    // Coming and going is not an error.
    assert!(!pc.state().join("error.log").exists());
}

#[cfg(unix)]
#[test]
fn a_lost_terminal_can_be_left() {
    let (_pc, me, host) = paired("leave");
    let mut t = Screenful::open(&me);
    t.enter("echo first-$((40+2))");
    t.sees("first-42");
    drop(host);
    t.sees("reconnecting");
    t.keys.write_all(b"\x1d").unwrap();
    let started = Instant::now();
    assert_eq!(t.ends(), 0);
    assert!(started.elapsed() < Duration::from_secs(5));

    // Giving up before there ever was a terminal is not a success.
    let mut t = Screenful::open(&me);
    std::thread::sleep(Duration::from_secs(1));
    t.keys.write_all(b"\x1d").unwrap();
    assert_ne!(t.ends(), 0);
    t.sees("CANCELLED");
}

#[test]
#[ignore = "uses the real mouse and screen; run with --include-ignored"]
fn desktop() {
    let (pc, me, _host) = paired("desk");
    me.no(&["click", "office", "1", "1"], "NO_PICTURE");
    let png = me.0.join("a.png");
    let said = me.ok(&["shot", "office", "--width", "800", "-o", path(&png)]);
    let img = image::open(&png).unwrap().to_rgb8();
    assert!(
        said.contains(&format!("size: {}x{}", img.width(), img.height())),
        "{said}"
    );
    assert!(img.width() <= 800 && img.height() > 100);
    let zoom = me.0.join("z.jpg");
    me.ok(&[
        "shot",
        "office",
        "--region",
        "0,0,200,100",
        "-o",
        path(&zoom),
    ]);
    me.no(&["click", "office", "9999", "1"], "OFF_SCREEN");
    me.no(&["key", "office", "ctrl+nope"], "BAD_KEY");
    assert!(me.ok(&["move", "office", "300", "200"]).contains("done: 1"));
    let said = me.ok(&[
        "click", "office", "310", "210", "--button", "right", "--shot",
    ]);
    assert!(
        said.contains("screen changed: ") && said.contains("picture: "),
        "{said}"
    );
    me.ok(&["key", "office", "esc"]);

    // Stopping also stops a script that is halfway.
    let script = |lines: &str| {
        let mut c = me
            .cmd(&["do", "office"])
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = c.stdin.take().unwrap();
        stdin.write_all(lines.as_bytes()).unwrap();
        c
    };
    let slow = "move 5 5\nwait 30000\nmove 9 9\nmove 8 8";
    let run = script(slow);
    wait_for("the script to start", || pc.log().contains("act 4 actions"));
    std::thread::sleep(Duration::from_millis(500));
    let asked = Instant::now();
    pc.ok(&["stop"]);
    wait_for("the script to stop", || {
        pc.log().contains("stopped at action 2 of 4")
    });
    assert!(asked.elapsed() < Duration::from_secs(5));
    assert!(!run.wait_with_output().unwrap().status.success());
    pc.ok(&["resume"]);
    let many = "move 1 1\n".repeat(1001);
    let o = script(&many).wait_with_output().unwrap();
    assert!(text(&o.stderr).contains("at most 1000 actions"));

    // ---- the live view ----
    let view = |pc: &Pc| {
        let mut v = Sharing(
            pc.cmd(&["view", "office", "--no-open", "--width", "640"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(v.0.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let url = line.split_whitespace().last().unwrap();
        let (at, token) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once("/#")
            .unwrap();
        (v, at.to_string(), token.to_string())
    };
    let (_v, at, token) = view(&me);
    #[cfg(target_os = "linux")]
    browser_address_works_once(&me);
    let get = |host: &str| {
        let mut c = TcpStream::connect(&at).unwrap();
        write!(c, "GET / HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
        let mut s = String::new();
        c.read_to_string(&mut s).unwrap();
        s
    };
    assert!(get(&at).starts_with("HTTP/1.1 200"));
    assert!(!get(&at).contains(&token));
    assert!(get("evil.example").starts_with("HTTP/1.1 403"));
    let mut c = TcpStream::connect(&at).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let odd = format!("GET / HTTP/1.1\r\nHost: {at}\r\nX: \u{1}\r\n\r\n");
    let odd: Vec<u8> = odd.bytes().map(|b| if b == 1 { 0xff } else { b }).collect();
    c.write_all(&odd).unwrap();
    let mut s = String::new();
    c.read_to_string(&mut s).unwrap();
    assert!(s.starts_with("HTTP/1.1 200"), "{s}");

    let join = |origin: &str, token: &str| {
        let req = Request::builder()
            .uri(format!("ws://{at}/ws"))
            .header("Host", &at)
            .header("Origin", origin)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", generate_key())
            .body(())
            .unwrap();
        let c = TcpStream::connect(&at).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let (mut ws, _) = client(req, c).ok()?;
        ws.send(Message::text(token)).unwrap();
        Some(ws)
    };
    let mine = format!("http://{at}");
    assert!(join("http://evil.example", &token).is_none());
    assert!(!matches!(
        join(&mine, "wrong").unwrap().read(),
        Ok(Message::Text(_) | Message::Binary(_))
    ));

    let mut ws = join(&mine, &token).unwrap();
    assert_eq!(ws.read().unwrap(), Message::text("ready control"));
    let first = ws.read().unwrap().into_data();
    assert_eq!(
        (first[0], first[5]),
        (b'v', 1),
        "must start with a full picture"
    );
    let (w, h) = (
        u16::from_be_bytes([first[6], first[7]]),
        u16::from_be_bytes([first[8], first[9]]),
    );
    let mut dec = openh264::decoder::Decoder::new().unwrap();
    let pic = dec.decode(&first[10..]).unwrap().expect("a picture");
    assert_eq!(
        openh264::formats::YUVSource::dimensions(&pic),
        (w.into(), h.into())
    );
    assert!(w <= 640);

    // While a person is in control, the agent has to wait, even if it was
    // halfway through something.
    let halfway = script(slow);
    wait_for("the second script", || {
        pc.log().matches("act 4 actions").count() == 2
    });
    std::thread::sleep(Duration::from_millis(500));
    let mut say = |tag: u8, body: &[u8]| ws.send(Message::binary([&[tag], body].concat())).unwrap();
    say(b'c', &[1]);
    let o = halfway.wait_with_output().unwrap();
    let said = text(&o.stderr);
    assert!(
        said.contains("HUMAN_IN_CONTROL") && said.contains("action 2 of 4"),
        "{said}"
    );
    say(b'e', br#"[{"Move":{"x":0.5,"y":0.5}},{"KeyDown":"Shift"}]"#);
    wait_for("control to pass", || {
        let o = me.run(&["move", "office", "1", "1"]);
        text(&o.stderr).contains("HUMAN_IN_CONTROL")
    });

    // A second person is refused, but keeps their picture.
    let mut second = join(&mine, &token).unwrap();
    assert_eq!(second.read().unwrap(), Message::text("ready control"));
    second.send(Message::binary(vec![b'c', 1])).unwrap();
    let mut refused = false;
    for _ in 0..200 {
        match second.read().unwrap() {
            Message::Text(t) => {
                assert!(t.contains("HUMAN_IN_CONTROL"), "{t}");
                refused = true;
                second.send(Message::binary(vec![b'k'])).unwrap();
            }
            m => {
                let m = m.into_data();
                second
                    .send(Message::binary([b"a", &m[1..5]].concat()))
                    .unwrap();
                // A fresh full picture, asked for after the refusal.
                if refused && m[5] == 1 {
                    break;
                }
            }
        }
    }
    assert!(refused);
    drop(second);

    drop(ws);
    wait_for("control to return", || {
        me.run(&["move", "office", "1", "1"]).status.success()
    });
}

type Page = tokio_tungstenite::tungstenite::WebSocket<TcpStream>;

/// Talk to a page of llmrc's own as the browser would, from a site at `origin`.
fn knock(at: &str, origin: &str) -> Option<Page> {
    let req = Request::builder()
        .uri(format!("ws://{at}/ws"))
        .header("Host", at)
        .header("Origin", origin)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let tcp = TcpStream::connect(at).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
    client(req, tcp).ok().map(|(ws, _)| ws)
}

fn enter(at: &str, secret: &str) -> Page {
    let mut ws = knock(at, &format!("http://{at}")).unwrap();
    ws.send(Message::text(secret)).unwrap();
    ws
}

/// The llmrc window of a computer, and somebody clicking in it.
struct Clicks {
    at: String,
    page: Page,
    asked: u64,
    status: serde_json::Value,
    window: Sharing,
}

impl Clicks {
    fn new(pc: &Pc) -> Self {
        Self::with(pc, |_| {})
    }
    fn with(pc: &Pc, change: impl FnOnce(&mut Command)) -> Self {
        // Only Windows starts a browser by itself: elsewhere other users could
        // see the secret in its address.
        let args: &[_] = sh("window", "window --no-open")
            .split(' ')
            .collect::<Vec<_>>()
            .leak();
        let mut c = pc.cmd(args);
        change(&mut c);
        let mut window = Sharing(c.stdout(Stdio::piped()).spawn().unwrap());
        let mut out = BufReader::new(window.0.stdout.take().unwrap()).lines();
        let line = out.next().unwrap().unwrap();
        let (at, token) = line
            .strip_prefix("llmrc window: http://")
            .unwrap()
            .split_once("/#")
            .unwrap();
        let (at, page) = (at.to_string(), enter(at, token));
        let status = serde_json::Value::Null;
        Clicks {
            at,
            page,
            asked: 0,
            status,
            window,
        }
    }
    fn next(&mut self) -> serde_json::Value {
        let text = self.page.read().unwrap().into_text().unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        if !v["status"].is_null() {
            self.status = v["status"].clone();
        }
        v
    }
    fn click(&mut self, mut what: serde_json::Value) -> Result<serde_json::Value, String> {
        self.asked += 1;
        what["id"] = self.asked.into();
        self.page.send(Message::text(what.to_string())).unwrap();
        loop {
            let v = self.next();
            if v["id"] == self.asked {
                return match v["error"]["code"].as_str() {
                    Some(code) => Err(code.into()),
                    None => Ok(v["ok"].clone()),
                };
            }
        }
    }
    fn sees(&mut self, what: &str, f: impl Fn(&serde_json::Value) -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !f(&self.status) {
            assert!(Instant::now() < end, "never saw {what}: {}", self.status);
            self.next();
        }
    }
}

#[test]
fn the_window_does_it_by_clicking() {
    use serde_json::json;
    let (pc, me) = (Pc::new("window-host"), Pc::new("window-me"));
    let _host = pc.host();
    let (mut there, mut here) = (Clicks::new(&pc), Clicks::new(&me));

    // Another site in the same browser, or a wrong secret, gets nothing.
    assert!(knock(&here.at, "http://evil.example").is_none());
    let mut wrong = enter(&here.at, "0".repeat(32).as_str());
    assert!(!matches!(wrong.read(), Ok(Message::Text(_))));

    here.sees("itself", |s| {
        s["sharing"] == false && s["ours"] == json!([])
    });
    // Only Windows needs that, and nothing has switched it on.
    let locked = if cfg!(windows) {
        json!("off")
    } else {
        json!(null)
    };
    here.sees("the lock screen switch", |s| {
        s.as_object().unwrap().get("lockscreen") == Some(&locked)
    });
    there.sees("itself", |s| s["sharing"] == true);
    assert_eq!(here.click(json!({"do": "code"})), Err("NOT_SHARED".into()));

    let code = there.click(json!({"do": "code"})).unwrap();
    assert_eq!(code["seconds"], 600);
    there.sees("the code waiting", |s| s["code_unused"] == true);
    // As copied from a message, with the command around it.
    let line = format!("  llmrc add {}\n", code["code"].as_str().unwrap());
    let add = json!({"do": "add", "code": line, "mine": true});
    let added = here.click(add.clone()).unwrap();
    assert_eq!(here.click(add), Err("BAD_CODE".into()));
    let name = added["name"].as_str().unwrap().to_string();
    assert_eq!(me.ok(&["exec", &name, "echo hi"]), "hi\n");
    there.sees("the code used", |s| s["code_unused"] == false);

    // Knowing it is not letting it in. The box does that, and undoes it.
    here.sees("the other", |s| {
        s["ours"][0]["name"] == *name && s["ours"][0]["may"].is_null()
    });
    here.click(json!({"do": "allow", "computer": name, "on": true}))
        .unwrap();
    here.sees("it let in", |s| s["ours"][0]["may"] == "everything");
    here.click(json!({"do": "allow", "computer": name, "on": false}))
        .unwrap();
    here.sees("it shut out", |s| s["ours"][0]["may"].is_null());
    assert_eq!(
        here.click(json!({"do": "allow", "computer": "nobody", "on": true})),
        Err("UNKNOWN_HOST".into())
    );

    here.click(json!({"do": "remove", "computer": name}))
        .unwrap();
    here.sees("nobody", |s| s["ours"] == json!([]));

    // Closing the window ends the program behind it.
    let Clicks {
        page, mut window, ..
    } = here;
    drop(page);
    wait_for("the window to end", || {
        window.0.try_wait().unwrap().is_some()
    });
    assert!(window.0.wait().unwrap().success());
}

/// Somebody else's computers, and the way back after being removed.
#[test]
fn the_window_handles_guests_and_being_removed() {
    use serde_json::json;
    let [pc, me, guest] = ["guests-host", "guests-me", "guests-guest"].map(Pc::new);
    // Both, as one that is not shared does not hear that it was removed.
    let _on = [&pc, &me].map(Pc::host);
    let (mut there, mut here) = (Clicks::new(&pc), Clicks::new(&me));
    let add = |code: String, mine| json!({"do": "add", "code": code, "mine": mine});

    guest.ok(&["add", &pc.code(&["--allow", "files"]), "--name", "office"]);
    guest.no(&["view", "office", "--no-open"], "NOT_ALLOWED");
    there.sees("the guest", |s| s["guests"][0]["may"] == "files");
    let device = there.status["guests"][0]["id"].clone();
    there
        .click(json!({"do": "turn_away", "device": device}))
        .unwrap();
    there.sees("no guest", |s| s["guests"] == json!([]));
    guest.no(&["exec", "office", "echo hi"], "NOT_PAIRED");

    let name = here.click(add(pc.code(&[]), false)).unwrap()["name"].clone();
    here.sees("it as somebody else's", |s| {
        s["theirs"][0]["name"] == name && s["ours"] == json!([])
    });
    here.click(json!({"do": "forget", "computer": name}))
        .unwrap();
    here.sees("it forgotten", |s| s["theirs"] == json!([]));

    assert!(here.click(json!({"do": "start_afresh"})).is_err());
    here.click(add(pc.code(&[]), true)).unwrap();
    assert!(
        here.click(json!({"do": "forget", "computer": name}))
            .is_err()
    );
    // What the owner says counts, also when the group already knows better.
    let said = me.ok(&["add", &pc.code(&[]), "--not-mine"]);
    assert!(!said.contains("If you want that, run here"), "{said}");

    there.sees("it", |s| !s["ours"][0].is_null());
    let at_pc = there.status["ours"][0]["name"].clone();
    there
        .click(json!({"do": "remove", "computer": at_pc}))
        .unwrap();
    here.sees("itself removed", |s| s["removed"] == true);
    here.click(json!({"do": "start_afresh"})).unwrap();
    here.sees("a fresh start", |s| {
        s["removed"] == false && s["ours"] == json!([])
    });
}

/// On Windows these would change what starts when this user logs in; there the
/// test of the installer does it.
#[cfg(unix)]
#[test]
fn everything_ends_when_asked() {
    use serde_json::json;
    let pc = Pc::new("end");
    // So that it does not find what starts by itself for the real user.
    let home = |c: &mut Command| c.env("HOME", &pc.0).output().unwrap();

    let (mut host, mut w) = (pc.host(), Clicks::new(&pc));
    let o = home(&mut pc.cmd(&["installer", "close"]));
    assert_eq!(o.status.code(), Some(10), "{}", text(&o.stderr));
    assert!(host.0.wait().unwrap().success());
    assert!(w.window.0.wait().unwrap().success());
    // Nothing left to end, and nothing left behind that ends the next one.
    let o = home(&mut pc.cmd(&["installer", "close"]));
    assert_eq!(o.status.code(), Some(0), "{}", text(&o.stderr));

    let mut host = pc.host();
    let o = home(&mut pc.cmd(&["down"]));
    assert!(text(&o.stdout).contains("no longer shared"));
    assert!(host.0.wait().unwrap().success());

    // Gone at once, as after a click by mistake.
    let Clicks {
        page, mut window, ..
    } = Clicks::new(&pc);
    drop(page);
    wait_for("the window to end", || {
        window.0.try_wait().unwrap().is_some()
    });

    let _host = pc.host();
    w = Clicks::new(&pc);
    w.sees("it shared", |s| s["sharing"] == json!(true));
}

/// Writes what it is started with to a file. Returns that file, and the PATH
/// that finds this browser first.
#[cfg(target_os = "linux")]
fn fake_browser(me: &Pc) -> (PathBuf, String) {
    use std::os::unix::fs::PermissionsExt;
    let (bin, note) = (me.0.join("bin"), me.0.join("opened"));
    std::fs::create_dir(&bin).unwrap();
    let fake = bin.join("xdg-open");
    let run = format!(
        "#!/bin/sh\necho \"$1\" > '{0}.new' && mv '{0}.new' '{0}'\n",
        path(&note)
    );
    std::fs::write(&fake, run).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let paths = format!("{}:{}", path(&bin), std::env::var("PATH").unwrap());
    (note, paths)
}

/// "See its screen". That needs no real screen: here it is about the page.
#[cfg(target_os = "linux")]
#[test]
fn a_screen_opened_from_the_window_ends_with_its_page() {
    use serde_json::json;
    let (pc, me, _host) = paired("see");
    let (note, paths) = fake_browser(&me);
    let mut here = Clicks::with(&me, |c| {
        c.env("PATH", &paths);
    });
    let see = |name: &str| json!({"do": "view", "computer": name});
    assert_eq!(here.click(see("nobody")), Err("UNKNOWN_HOST".into()));
    let name = pc.ok(&["devices"]);
    pc.ok(&[
        "allow",
        name.split_whitespace().next().unwrap(),
        "--only",
        "files",
    ]);
    assert_eq!(here.click(see("office")), Err("NOT_ALLOWED".into()));

    pc.ok(&["allow", name.split_whitespace().next().unwrap()]);
    // The page opens it: what a browser is started with, others can see.
    let url = here.click(see("office")).unwrap()["url"].clone();
    let (at, pass) = url
        .as_str()
        .unwrap()
        .strip_prefix("http://")
        .unwrap()
        .split_once("/#")
        .unwrap();
    let mut page = enter(at, pass);
    let got = page.read().unwrap().into_text().unwrap();
    assert!(got.starts_with("token "), "{got}");
    drop(page);
    wait_for("the view to end", || TcpStream::connect(at).is_err());
    // And only the view.
    here.click(see("nobody")).unwrap_err();
    assert!(!note.exists(), "a browser was started");
}

/// Other users can see what a browser is started with, so that must not be the
/// address. That is useless the second time, and using it again closes the view.
#[cfg(target_os = "linux")]
fn browser_address_works_once(me: &Pc) {
    let (note, paths) = fake_browser(me);
    let mut c = me.cmd(&["view", "office", "--width", "640"]);
    c.env("PATH", paths).env("HOME", &me.0);
    c.stdout(Stdio::piped());
    let v = c.stderr(Stdio::piped()).spawn().unwrap();
    wait_for("the browser to be started", || note.exists());
    let started_with = std::fs::read_to_string(note).unwrap();
    assert!(!started_with.contains("http"), "{started_with}");
    let file = Path::new(started_with.trim());
    assert_eq!(mode(file), 0o600);
    let page = std::fs::read_to_string(file).unwrap();
    let url = page.split('"').find_map(|s| s.strip_prefix("http://"));
    let (at, pass) = url.unwrap().split_once("/#").unwrap();
    let join = || enter(at, pass);
    let mut first = join();
    let got = first.read().unwrap().into_text().unwrap();
    let token = got.strip_prefix("token ").unwrap().to_string();
    assert_ne!(token, pass);
    assert!(!file.exists(), "the page is still there");
    let mut again = join();
    assert!(!matches!(again.read(), Ok(Message::Text(_))));
    let o = v.wait_with_output().unwrap();
    assert!(text(&o.stderr).contains("OPENED_TWICE"));
    assert!(text(&o.stdout).contains(&token) && !text(&o.stdout).contains(pass));
}

/// Something that adds to this file for ever, without keeping anybody waiting.
fn in_the_background(beat: &Path) -> String {
    let beat = path(beat);
    if cfg!(windows) {
        format!(
            "Start-Process powershell -WindowStyle Hidden -ArgumentList '-NoProfile','-Command',\"while (1) {{ Add-Content '{beat}' x; Start-Sleep -Milliseconds 200 }}\"; 'up'"
        )
    } else {
        format!("(while :; do echo x >> '{beat}'; sleep 0.2; done) >/dev/null 2>&1 & echo up")
    }
}

/// Break off a connection that holds unread data. For Linux and Windows that
/// is enough to report a reset. macOS has to be told.
fn hang_up(c: TcpStream) {
    #[cfg(unix)]
    unsafe {
        use std::os::fd::AsRawFd;
        let now = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        let (at, size) = ((&raw const now).cast(), size_of_val(&now) as u32);
        let fd = c.as_raw_fd();
        let done = libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_LINGER, at, size);
        assert_eq!(done, 0);
    }
    drop(c);
}

fn size(p: &Path) -> u64 {
    std::fs::metadata(p).map_or(0, |m| m.len())
}

fn grows(p: &Path) {
    let before = size(p);
    wait_for("it to be running", || size(p) > before);
}

#[track_caller]
fn has_ended(p: &Path) {
    // A busy computer can leave it waiting for its turn for over a second.
    let (mut last, mut quiet) = (size(p), 0);
    for _ in 0..15 {
        std::thread::sleep(Duration::from_secs(1));
        let now = size(p);
        quiet = if now == last { quiet + 1 } else { 0 };
        if quiet == 3 {
            return;
        }
        last = now;
    }
    panic!("it is still running");
}

fn started(said: &str) -> String {
    let first = said.lines().next().unwrap();
    first.strip_prefix("started: ").unwrap().into()
}

#[test]
fn what_a_command_leaves_running_can_be_stopped() {
    let (pc, me, _host) = paired("left");
    let beat = pc.0.join("beat");
    let line = in_the_background(&beat);
    let start = || {
        let o = me.run(&["exec", "office", &line]);
        assert_eq!((o.status.code(), text(&o.stdout)), (Some(0), "up\n".into()));
        assert!(text(&o.stderr).contains("still running"));
        grows(&beat);
    };
    start();
    let all = me.ok(&["op", "office"]);
    let id = all.split_whitespace().next().unwrap();
    let said = me.ok(&["op", "office", id, "--kill"]);
    assert!(said.contains(&format!("Stopped {id}")), "{said}");
    has_ended(&beat);
    // Saying that it was stopped again would not be true.
    let said = me.ok(&["op", "office", id, "--kill"]);
    assert!(said.contains("already ended"), "{said}");

    start();
    pc.ok(&["stop"]);
    has_ended(&beat);
    pc.ok(&["resume"]);

    start();
    let name = pc.ok(&["devices"]);
    pc.ok(&["revoke", name.split_whitespace().next().unwrap()]);
    has_ended(&beat);
}

/// `timeout` takes what it runs into a group of its own.
#[cfg(target_os = "linux")]
#[test]
fn a_command_cannot_hide_in_another_group() {
    let (pc, me, mut host) = paired("timeout");
    let beat = pc.0.join("beat");
    let line = format!(
        "timeout 600 sh -c 'while :; do echo x >> \"{}\"; sleep 0.2; done'; echo done",
        path(&beat)
    );
    let id = started(&me.ok(&["exec", "office", "--detach", &line]));
    grows(&beat);
    let said = me.ok(&["op", "office", &id, "--kill"]);
    assert!(said.contains(&format!("Stopped {id}")), "{said}");
    has_ended(&beat);

    me.ok(&["exec", "office", "--detach", &line]);
    grows(&beat);
    pc.ok(&["stop"]);
    has_ended(&beat);
    pc.ok(&["resume"]);

    me.ok(&["exec", "office", "--detach", &line]);
    grows(&beat);
    assert_eq!(unsafe { libc::kill(host.0.id() as i32, libc::SIGTERM) }, 0);
    assert!(host.0.wait().unwrap().success());
    has_ended(&beat);
}

/// Not even a crash leaves commands behind. Only Windows can promise that.
#[cfg(windows)]
#[test]
fn a_killed_host_leaves_nothing_running() {
    let (pc, me, host) = paired("crash");
    let (front, back) = (pc.0.join("front"), pc.0.join("back"));
    me.ok(&["exec", "office", &in_the_background(&back)]);
    let line = format!(
        "while (1) {{ Add-Content '{}' x; Start-Sleep -Milliseconds 200 }}",
        path(&front)
    );
    me.ok(&["exec", "office", "--detach", &line]);
    grows(&front);
    grows(&back);
    drop(host);
    has_ended(&front);
    has_ended(&back);
}

#[cfg(unix)]
#[test]
fn a_stubborn_terminal_can_be_stopped() {
    let (pc, me, mut host) = paired("stubborn-term");
    let beat = pc.0.join("beat");
    let line = format!(
        "trap '' HUP TERM; while :; do echo x >> '{}'; sleep 0.2; done",
        path(&beat)
    );
    let mut t = Screenful::open(&me);
    t.enter(&line);
    grows(&beat);
    pc.ok(&["stop"]);
    has_ended(&beat);
    // It may have left already, and then there is nobody to take this.
    let _ = t.keys.write_all(b"\x1d");
    t.ends();
    pc.ok(&["resume"]);

    // And it does not outlive the host.
    let mut t = Screenful::open(&me);
    t.enter(&line);
    grows(&beat);
    assert_eq!(unsafe { libc::kill(host.0.id() as i32, libc::SIGTERM) }, 0);
    assert!(host.0.wait().unwrap().success());
    has_ended(&beat);
}

#[test]
fn only_who_started_a_command_stops_it_by_leaving() {
    let (_pc, me, _host) = paired("watch");
    let line = sh(
        "while :; do echo y; sleep 0.1; done",
        "while (1) { 'y'; Start-Sleep -Milliseconds 100 }",
    );
    let id = started(&me.ok(&["exec", "office", "--detach", line]));
    let running = || {
        std::thread::sleep(Duration::from_secs(3));
        let all = me.ok(&["op", "office"]);
        all.contains(&format!("{id}  running"))
    };
    // Like `| head -1`.
    let look = |args: &[&str]| {
        let mut c = me.cmd(args);
        let c = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let mut c = c.unwrap();
        let mut line = String::new();
        let mut out = BufReader::new(c.stdout.take().unwrap());
        out.read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "y");
        (c, out)
    };
    let (mut c, out) = look(&["op", "office", &id]);
    drop(out);
    assert_eq!(c.wait().unwrap().code(), Some(141));
    assert!(running());
    #[cfg(unix)]
    {
        let interrupt = |c: Child| {
            assert_eq!(unsafe { libc::kill(c.id() as i32, libc::SIGINT) }, 0);
            c.wait_with_output().unwrap()
        };
        let (c, _out) = look(&["op", "office", &id]);
        let o = interrupt(c);
        assert_eq!(o.status.code(), Some(130));
        assert!(text(&o.stderr).contains("carries on"));
        assert!(running());
        // The one who started it does stop it.
        let (c, _out) = look(&["exec", "office", line]);
        assert_eq!(interrupt(c).status.code(), Some(130));
        let all = me.ok(&["op", "office"]);
        assert_eq!(all.matches("  exit 137  ").count(), 1, "{all}");

        // And does not have to wait for that.
        let (c, _out) = look(&["exec", "office", line]);
        let host = _host.0.id() as i32;
        assert_eq!(unsafe { libc::kill(host, libc::SIGSTOP) }, 0);
        let me = c.id() as i32;
        assert_eq!(unsafe { libc::kill(me, libc::SIGINT) }, 0);
        std::thread::sleep(Duration::from_secs(1));
        let asked = Instant::now();
        let o = interrupt(c);
        assert_eq!(unsafe { libc::kill(host, libc::SIGCONT) }, 0);
        assert_eq!(o.status.code(), Some(130));
        assert!(text(&o.stderr).contains("may still be running"));
        assert!(asked.elapsed() < Duration::from_secs(3));
    }
    me.ok(&["op", "office", &id, "--kill"]);
}

/// UNREACHABLE would say that it is safe to run it again.
#[cfg(unix)]
#[test]
fn a_started_command_is_never_said_not_to_have_started() {
    let (pc, me, host) = paired("cut-off");
    let count = pc.0.join("runs");
    let line = format!("echo x >> '{}'; yes | head -c 50000000", path(&count));
    let begin = || {
        let mut c = me.cmd(&["exec", "office", &line]);
        let c = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        let mut c = c.unwrap();
        let mut out = BufReader::new(c.stdout.take().unwrap());
        out.read_line(&mut String::new()).unwrap();
        (c, out)
    };
    let (interrupted, out) = begin();
    let (closed, closed_out) = begin();
    // Until both wait for us to read, so that there is more to write later.
    std::thread::sleep(Duration::from_secs(2));
    drop(host); // killed, as when its computer loses power
    assert_eq!(
        unsafe { libc::kill(interrupted.id() as i32, libc::SIGINT) },
        0
    );
    drop(closed_out);
    // Takes what is still to come, so that it is not stuck in writing that.
    std::thread::spawn(move || std::io::copy(&mut { out }, &mut std::io::sink()));
    for (c, code) in [(interrupted, 130), (closed, 141)] {
        let o = c.wait_with_output().unwrap();
        let said = text(&o.stderr);
        assert_eq!(o.status.code(), Some(code), "{said}");
        assert!(said.contains("was started, and may still be"), "{said}");
        assert!(said.contains("--kill"), "{said}");
        assert!(!said.contains("UNREACHABLE"), "{said}");
    }
}

#[test]
fn a_command_for_a_computer_that_is_off_did_not_start() {
    let (_pc, me, host) = paired("off");
    #[cfg(unix)]
    let guest = {
        let guest = Pc::new("off-guest");
        guest.ok(&["add", &_pc.code(&[]), "--name", "office", "--not-mine"]);
        guest
    };
    drop(host);
    #[cfg(unix)]
    {
        // In its place something that never answers, but shows when it is called.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let limit = Some(Duration::from_secs(20));
        silent.set_read_timeout(limit).unwrap();
        let mut hosts = guest.json("hosts.json");
        hosts["office"]["addrs"] = [silent.local_addr().unwrap().to_string()].into();
        std::fs::write(guest.state().join("hosts.json"), hosts.to_string()).unwrap();
        let c = guest.cmd(&["exec", "office", "echo hi"]).spawn().unwrap();
        silent.recv(&mut [0; 2048]).expect("it should call");
        let asked = Instant::now();
        assert_eq!(unsafe { libc::kill(c.id() as i32, libc::SIGINT) }, 0);
        let o = c.wait_with_output().unwrap();
        assert_eq!(o.status.code(), Some(130));
        assert!(asked.elapsed() < Duration::from_secs(3));
    }
    let o = me.run(&["exec", "office", "--patience", "1", "echo hi"]);
    let said = text(&o.stderr);
    assert!(!o.status.success());
    assert!(said.contains("UNREACHABLE"), "{said}");
    assert!(said.contains("did not start"), "{said}");
    assert!(!said.contains("LINK_LOST"), "{said}");
}

#[cfg(unix)]
#[test]
fn a_broken_copy_leaves_nothing_behind() {
    let (pc, me, host) = paired("halves");
    let part = |dir: &Path| {
        let mut all = std::fs::read_dir(dir).unwrap();
        all.any(|f| path(&f.unwrap().path()).ends_with(".part"))
    };
    let there = format!("office:{}/", path(&pc.0));

    // Linux says this file is longer than it is, like one cut short halfway.
    if cfg!(target_os = "linux") {
        let mut c = me.cmd(&["cp", "/sys/class/net/lo/mtu", &there]);
        let mut c = c.stderr(Stdio::piped()).spawn().unwrap();
        wait_for("the upload to fail", || c.try_wait().unwrap().is_some());
        let said = text(&c.wait_with_output().unwrap().stderr);
        assert!(said.contains("FILE_CHANGED"), "{said}");
        wait_for("the other side to clean up", || !part(&pc.0));
        assert!(!pc.0.join("mtu").exists());
    }

    let huge = |pc: &Pc| {
        let p = pc.0.join("huge");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(20 << 30).unwrap(); // takes no room
        p
    };
    huge(&pc);
    let got = me.0.join("got");
    let mut c = me.cmd(&["cp", &format!("{there}huge"), path(&got)]);
    let c = c.stderr(Stdio::piped()).spawn().unwrap();
    wait_for("the download to start", || part(&me.0));
    // Nobody else here can read along.
    let half = std::fs::read_dir(&me.0).unwrap().map(|f| f.unwrap().path());
    let half: Vec<_> = half.filter(|f| path(f).ends_with(".part")).collect();
    assert_eq!(half.iter().map(|f| mode(f)).collect::<Vec<_>>(), [0o600]);
    assert_eq!(unsafe { libc::kill(c.id() as i32, libc::SIGINT) }, 0);
    assert!(!c.wait_with_output().unwrap().status.success());
    assert!(!part(&me.0) && !got.exists());

    let from = huge(&me);
    let mut c = me.cmd(&["cp", path(&from), &format!("{there}other")]);
    let c = c.stderr(Stdio::piped()).spawn().unwrap();
    wait_for("the upload to start", || part(&pc.0));
    drop(host);
    let said = text(&c.wait_with_output().unwrap().stderr);
    assert!(said.contains("CUT_SHORT"), "{said}");
}

/// Answers every login and every request with this file, under this name.
fn lying_host(me: &Pc, name: &'static str) -> tokio::runtime::Runtime {
    use iroh::{
        Endpoint, RelayMode, SecretKey,
        endpoint::{PortmapperConfig, presets},
    };
    use serde_json::json;
    fn frame(v: serde_json::Value) -> Vec<u8> {
        let v = v.to_string().into_bytes();
        [&(v.len() as u32).to_be_bytes()[..], &v].concat()
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let key = SecretKey::generate();
    let id = key.public().to_string();
    let ep = rt.block_on(async {
        Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![b"llmrc/2".to_vec()])
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled)
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .bind()
            .await
            .unwrap()
    });
    let host = json!({"office": {"id": id, "relay": "none", "addrs": ep.bound_sockets()}});
    std::fs::write(me.state().join("hosts.json"), host.to_string()).unwrap();
    rt.spawn(async move {
        while let Some(c) = ep.accept().await {
            tokio::spawn(async move {
                let c = c.await.unwrap();
                let hello = json!({"Ok": {"name": "office", "os": "linux", "run": "1",
                    "scopes": ["files"], "addrs": [], "group": null}});
                let file = json!({"Ok": {"name": name, "size": 4, "mode": 0o777}});
                let answers = [frame(hello), [frame(file), b"evil".to_vec()].concat()];
                // Dropping what they ask with would tell them to stop asking.
                let mut asked = vec![];
                for a in answers {
                    let (mut s, r) = c.accept_bi().await.unwrap();
                    asked.push(r);
                    s.write_all(&a).await.unwrap();
                    s.finish().unwrap();
                }
                c.closed().await;
            });
        }
    });
    rt
}

/// The name and the permissions are for the person who copies to decide.
#[test]
fn the_other_computer_cannot_choose_the_name_of_a_copy() {
    let me = Pc::new("liar-me");
    let _office = lying_host(&me, ".bashrc");
    let here = me.0.join("here");
    std::fs::create_dir(&here).unwrap();
    let cp = |from: &str| {
        let mut c = me.cmd(&["cp", from, "."]);
        c.current_dir(&here).output().unwrap()
    };
    let o = cp("office:stuff/notes.txt");
    assert!(o.status.success(), "{}", text(&o.stderr));
    let all = || -> Vec<_> {
        let all = std::fs::read_dir(&here).unwrap();
        all.map(|f| f.unwrap().file_name()).collect()
    };
    assert_eq!(all(), ["notes.txt"]);
    assert_eq!(std::fs::read(here.join("notes.txt")).unwrap(), b"evil");
    #[cfg(unix)]
    assert_eq!(mode(&here.join("notes.txt")) & 0o022, 0);

    let o = cp("office:stuff/");
    assert!(text(&o.stderr).contains("give the file a name"));
    assert_eq!(all(), ["notes.txt"]);
}

#[cfg(unix)]
fn mode(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// The other way round from `files_and_ports`.
#[test]
fn a_forwarded_hang_up_here_is_seen_there() {
    let (_pc, me, _host) = paired("rude");
    let far = TcpListener::bind("127.0.0.1:0").unwrap();
    let far_port = far.local_addr().unwrap().port();
    let (tell, told) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for c in far.incoming() {
            let mut c = c.unwrap();
            c.write_all(b"never read").unwrap();
            let mut got = vec![];
            let end = c.read_to_end(&mut got);
            let _ = tell.send((text(&got), end.map_err(|e| e.kind())));
        }
    });
    let near = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut fwd = me.cmd(&["forward", "office", &format!("{near}:{far_port}")]);
    let _fwd = Sharing(fwd.stdout(Stdio::null()).spawn().unwrap());
    let mut c = None;
    wait_for("the forwarded port", || {
        c = TcpStream::connect(("127.0.0.1", near)).ok();
        c.is_some()
    });
    let mut c = c.unwrap();
    c.write_all(b"half").unwrap();
    c.peek(&mut [0]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    hang_up(c);
    let (got, end) = told.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(got, "half");
    assert_eq!(end, Err(std::io::ErrorKind::ConnectionReset));
}

#[cfg(unix)]
#[test]
fn leaving_a_full_screen_program_restores_the_screen() {
    let (_pc, me, _host) = paired("full");
    let mut t = Screenful::open(&me);
    t.enter("printf '\\033[?1049h'; echo in-$((40+2))");
    t.sees("in-42");
    t.keys.write_all(b"\x1d").unwrap();
    assert_eq!(t.ends(), 0);
    // First noting the cursor, which this may otherwise move.
    t.sees("\x1b7\x1b[?1049l");
}

/// The last command decides, as on the other systems.
#[cfg(windows)]
#[test]
fn powershell_exit_codes() {
    let (_pc, me, _host) = paired("codes");
    for (line, code) in [
        ("cmd /c exit 0; Copy-Item C:\\no\\such x", 1),
        ("cmd /c exit 3; echo fine", 0),
        ("cmd /c exit 3", 3),
        ("cmd /c exit 3 | Out-String", 3),
        ("cmd /c exit 0", 0),
        ("echo fine", 0),
        ("exit 7", 7),
        // Redirected complaints of a program that did well are no failure.
        ("cmd /c 'echo careful>&2' 2>&1", 0),
        ("cmd /c 'echo careful>&2 & exit 4' 2>&1", 4),
    ] {
        let o = me.run(&["exec", "office", line]);
        let said = text(&[o.stdout, o.stderr].concat());
        assert_eq!(o.status.code(), Some(code), "{line}: {said}");
    }
}

/// All computers in these tests have the same name, as two of the same make may.
#[test]
fn a_listed_name_means_one_computer() {
    let [pc, a, b] = ["same-pc", "same-a", "same-b"].map(Pc::new);
    let _on = pc.host();
    for other in [&a, &b] {
        other.ok(&["add", &pc.code(&[]), "--name", "pc", "--mine"]);
    }
    let hi = ["exec", "pc", "echo hi"];
    let (at_a, at_b) = (pc.name_of(&a), pc.name_of(&b));
    assert_ne!(at_a, at_b);
    let listed = pc.ok(&["devices"]);
    for name in [&at_a, &at_b] {
        let is = |l: &str| l.split_whitespace().next() == Some(name);
        assert!(listed.lines().any(is), "{name} is not in: {listed}");
    }
    pc.ok(&["revoke", &at_b]);
    b.no(&hi, "NOT_ALLOWED");
    assert_eq!(a.ok(&hi), "hi\n");
    pc.no(&["revoke", &at_b], "no device called");
    pc.ok(&["allow", &at_b]);
    pc.ok(&["revoke", &at_a]);
    a.no(&hi, "NOT_ALLOWED");
    assert_eq!(b.ok(&hi), "hi\n");

    // A guest called the same as one of our own: say which.
    let guest = Pc::new("same-guest");
    let code = pc.code(&["--allow", "view"]);
    guest.ok(&["add", &code, "--name", "pc"]);
    let name = a.name_of(&pc); // what it calls itself is no help here
    assert_eq!(name, "pc");
    pc.ok(&["allow", &at_a]);
    let listed = pc.ok(&["devices"]);
    let guests = listed.lines().find(|l| l.ends_with("view")).unwrap();
    let mut words = guests.split_whitespace();
    let (name, id) = (words.next().unwrap(), words.next().unwrap());
    assert!([&at_a, &at_b].contains(&&name.to_string()), "{listed}");
    pc.no(&["revoke", name], "more than one");
    pc.ok(&["revoke", id]);
    guest.no(&["ping", "pc"], "NOT_PAIRED");
    assert_eq!(a.ok(&hi), "hi\n");
}

#[test]
fn adding_again_renames() {
    let (pc, me, _host) = paired("rename");
    me.ok(&["add", &pc.code(&[]), "--name", "zz", "--mine"]);
    assert_eq!(me.others(), ["zz"]);
    me.ok(&["add", &pc.code(&[]), "--mine"]);
    assert_eq!(me.others(), ["zz"]);
    // As older versions left it: the second one never heard of a new address.
    let mut hosts = me.json("hosts.json");
    let mut old = hosts["zz"].clone();
    old["addrs"] = serde_json::json!(["127.0.0.1:9"]);
    hosts["zzz"] = old;
    std::fs::write(me.state().join("hosts.json"), hosts.to_string()).unwrap();
    assert_eq!(me.others(), ["zz"]);
    assert_eq!(me.ok(&["exec", "zz", "echo hi"]), "hi\n");
}

#[test]
fn a_computer_cannot_add_itself() {
    let (pc, me) = (Pc::new("self-pc"), Pc::new("self-me"));
    let _host = pc.host();
    let code = pc.code(&[]);
    pc.no(&["add", &code, "--mine"], "this computer itself");
    assert!(pc.others().is_empty());
    me.ok(&["add", &code, "--mine"]); // not used up
}

#[test]
fn after_stop_the_others_are_unknown_not_off() {
    let [a, b] = ["unknown-a", "unknown-b"].map(Pc::new);
    let _on = [&a, &b].map(Pc::host);
    b.ok(&["add", &a.code(&[]), "--name", "a", "--mine"]);
    wait_for("the two to link", || b.ok(&[]).contains("direct"));
    b.ok(&["stop"]);
    let all = b.ok(&[]);
    assert!(all.contains("  unknown  "), "{all}");
}

/// Keeps a file from being read, as a virus scanner does for a moment.
fn locked<R>(file: &Path, work: impl FnOnce() -> R) -> R {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let set = |mode| {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(0o000);
        let out = work();
        set(0o600);
        out
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let mut held = None;
        wait_for("the file to be free", || {
            let mut o = std::fs::OpenOptions::new();
            held = o.read(true).share_mode(0).open(file).ok();
            held.is_some()
        });
        work()
    }
}

#[test]
fn a_list_that_is_busy_for_a_moment_ends_nothing() {
    let (pc, me, _host) = paired("busy");
    let list = pc.state().join("peers.json");
    let nap = sh("sleep 60", "Start-Sleep 60");
    me.ok(&["exec", "office", "--detach", nap]);
    for _ in 0..12 {
        locked(&list, || std::thread::sleep(Duration::from_millis(150)));
        // Not in step with how often the host looks.
        std::thread::sleep(Duration::from_millis(80));
    }
    let all = me.ok(&["op", "office"]);
    assert!(all.contains("running"), "{all}");
    // But for longer, nobody can be shown to be allowed.
    locked(&list, || std::thread::sleep(Duration::from_secs(4)));
    wait_for("the command to be ended", || {
        !me.ok(&["op", "office"]).contains("running")
    });
}

/// A system that starts llmrc by itself, without touching the real one.
#[cfg(target_os = "linux")]
struct Systemd<'a>(&'a Pc, PathBuf);

#[cfg(target_os = "linux")]
impl<'a> Systemd<'a> {
    fn new(pc: &'a Pc) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let bin = pc.0.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let fake = r#"#!/bin/sh
if [ -e "$HOME/broken" ]; then echo "Failed to connect to bus" >&2; exit 1; fi
pid=$(cat "$HOME/pid" 2>/dev/null || echo 0)
runs() { [ "$pid" != 0 ] && kill -0 "$pid" 2>/dev/null; }
case "$*" in
  *restart*|*--now*) if runs; then kill "$pid"; while runs; do sleep 0.1; done; fi ;;
esac
case "$*" in
  *start*)
    if [ -e "$HOME/lazy" ] || runs; then exit 0; fi
    exe=$(sed -n 's/^ExecStart="\(.*\)" host --service$/\1/p' "$HOME/.config/systemd/user/llmrc.service")
    "$exe" host --service >/dev/null 2>&1 </dev/null &
    echo $! > "$HOME/pid" ;;
esac
"#;
        for name in ["systemctl", "loginctl"] {
            let file = bin.join(name);
            let does = if name == "systemctl" {
                fake
            } else {
                "#!/bin/sh\n"
            };
            std::fs::write(&file, does).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // A program of its own, to be able to update it.
        let exe = pc.0.join("llmrc");
        std::fs::copy(BIN, &exe).unwrap();
        Systemd(pc, exe)
    }
    fn run(&self, args: &[&str]) -> Output {
        let bin = path(&self.0.0.join("bin")).to_string();
        let paths = format!("{bin}:{}", std::env::var("PATH").unwrap());
        let mut c = Command::new(&self.1);
        c.args(args).env("LLMRC_HOME", self.0.state());
        c.env("HOME", &self.0.0).env("PATH", paths);
        c.stdin(Stdio::null()).output().unwrap()
    }
    fn unit(&self) -> PathBuf {
        self.0.0.join(".config/systemd/user/llmrc.service")
    }
    fn pid(&self) -> String {
        std::fs::read_to_string(self.0.0.join("pid")).unwrap()
    }
}

#[cfg(target_os = "linux")]
impl Drop for Systemd<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.0.join("broken"));
        self.run(&["down"]);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sharing_again_disturbs_nobody() {
    let (pc, me) = (Pc::new("up-pc"), Pc::new("up-me"));
    let system = Systemd::new(&pc);
    // The usual port is taken, so the code must name another.
    let _taken = std::net::UdpSocket::bind("0.0.0.0:47850");
    let o = system.run(&["up"]);
    let said = text(&o.stdout);
    assert!(o.status.success(), "{said}{}", text(&o.stderr));
    assert!(said.contains("now shared"), "{said}");
    me.ok(&[
        "add",
        &find_code(&said).unwrap(),
        "--name",
        "office",
        "--mine",
    ]);

    me.ok(&["exec", "office", "--detach", "sleep 60"]);
    let first = system.pid();
    let o = system.run(&["up"]); // for a third computer
    assert!(find_code(&text(&o.stdout)).is_some());
    assert_eq!(system.pid(), first);
    let all = me.ok(&["op", "office"]);
    assert!(all.contains("running"), "{all}");

    // An update must take effect.
    std::fs::remove_file(&system.1).unwrap();
    std::fs::copy(BIN, &system.1).unwrap();
    assert!(system.run(&["up"]).status.success());
    assert_ne!(system.pid(), first);
    // And so must starting again what was ended.
    assert!(system.run(&["down"]).status.success());
    assert!(!system.unit().exists());
    assert!(system.run(&["up"]).status.success());
    assert!(pc.ok(&[]).contains(", shared"));
}

#[cfg(target_os = "linux")]
#[test]
fn sharing_that_fails_says_so_and_leaves_nothing() {
    let pc = Pc::new("upfail-pc");
    let system = Systemd::new(&pc);
    std::fs::write(pc.0.join("broken"), "").unwrap();
    let o = system.run(&["up"]);
    assert!(!o.status.success());
    assert!(
        text(&o.stderr).contains("llmrc host"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(text(&o.stdout), "");
    assert!(!system.unit().exists());

    // `down` ends one started by hand, also with what older versions left.
    let mut by_hand = pc.host();
    std::fs::create_dir_all(system.unit().parent().unwrap()).unwrap();
    std::fs::write(system.unit(), "[Service]\n").unwrap();
    let o = system.run(&["down"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert!(text(&o.stdout).contains("no longer shared"));
    assert!(by_hand.0.wait().unwrap().success());
    assert!(!system.unit().exists());

    // It was asked to start, but does not.
    std::fs::remove_file(pc.0.join("broken")).unwrap();
    std::fs::write(pc.0.join("lazy"), "").unwrap();
    let o = system.run(&["up"]);
    assert!(!o.status.success());
    assert!(text(&o.stderr).contains("NOT_STARTED"));
    assert_eq!(text(&o.stdout), "");
}

#[cfg(target_os = "linux")]
#[test]
fn the_window_claims_only_what_it_knows() {
    use serde_json::json;
    let (pc, me) = (Pc::new("honest-pc"), Pc::new("honest-me"));
    let _host = pc.host();
    let mut w = Clicks::with(&pc, |c| {
        c.env("HOME", &pc.0);
    });
    w.sees("it shared by hand", |s| {
        s["sharing"] == true && s["at_login"] == false
    });
    let units = pc.0.join(".config/systemd/user");
    std::fs::create_dir_all(&units).unwrap();
    std::fs::write(units.join("llmrc.service"), "").unwrap();
    w.sees("it starts by itself", |s| s["at_login"] == true);

    // A code that another one replaced was not used.
    let first = w.click(json!({"do": "code"})).unwrap();
    w.sees("the code", |s| s["code"] == first["key"]);
    let second = w.click(json!({"do": "code"})).unwrap();
    assert_ne!(first["key"], second["key"]);
    w.sees("the next code", |s| {
        s["code"] == second["key"] && s["code_unused"] == true
    });
    me.ok(&["add", second["code"].as_str().unwrap(), "--mine"]);
    w.sees("it used", |s| {
        s["code"] == second["key"] && s["code_unused"] == false
    });
}

/// A screen of its own, so that nothing else can touch it.
#[cfg(target_os = "linux")]
struct OwnScreen(Child);

#[cfg(target_os = "linux")]
impl Drop for OwnScreen {
    fn drop(&mut self) {
        // Politely, or it leaves its files in /tmp.
        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
fn own_screen(more: &[&str]) -> (OwnScreen, String) {
    let mut c = Command::new("Xvfb");
    c.args(["-displayfd", "1", "-screen", "0", "1000x700x24"])
        .args(more)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut x = OwnScreen(c.spawn().expect("Xvfb"));
    let mut n = String::new();
    BufReader::new(x.0.stdout.as_mut().unwrap())
        .read_line(&mut n)
        .unwrap();
    (x, format!(":{}", n.trim()))
}

/// The live view as the browser sees it.
#[cfg(target_os = "linux")]
struct Watching(
    Page,
    #[allow(dead_code, reason = "stops when dropped")] Sharing,
);

#[cfg(target_os = "linux")]
impl Watching {
    fn new(me: &Pc) -> Self {
        let mut c = me.cmd(&["view", "office", "--no-open"]);
        let mut v = Sharing(c.stdout(Stdio::piped()).spawn().unwrap());
        let mut line = String::new();
        BufReader::new(v.0.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        let (_, url) = line.trim().rsplit_once("http://").unwrap();
        let (at, token) = url.split_once("/#").unwrap();
        let mut page = enter(at, token);
        assert_eq!(page.read().unwrap(), Message::text("ready control"));
        Watching(page, v)
    }
    fn say(&mut self, tag: u8, body: &[u8]) {
        let m = Message::binary([&[tag], body].concat());
        self.0.send(m).unwrap();
    }
    /// The next words, past any pictures.
    fn told(&mut self) -> String {
        loop {
            match self.0.read().unwrap() {
                Message::Text(t) => return t.to_string(),
                Message::Binary(m) => self.say(b'a', &m[1..5]),
                m => panic!("{m:?}"),
            }
        }
    }
    /// The size of a fresh full picture.
    fn picture(&mut self) -> (u16, u16) {
        self.say(b'k', &[]);
        loop {
            match self.0.read().unwrap() {
                Message::Binary(m) => {
                    self.say(b'a', &m[1..5]);
                    if m[5] == 1 {
                        let n = |at| u16::from_be_bytes([m[at], m[at + 1]]);
                        return (n(6), n(8));
                    }
                }
                m => panic!("{m:?}"),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Xvfb, xterm and xrandr; run with --include-ignored"]
fn a_desktop_with_surprises() {
    use x11rb::{
        connection::Connection,
        protocol::{
            xproto::{ConnectionExt as _, KeyButMask},
            xtest::ConnectionExt as _,
        },
    };
    let (pc, me, first) = paired("odd");
    drop(first);
    let host = |display: Option<&str>| {
        let port = pc.state().join("port.json");
        let written = || std::fs::metadata(&port).and_then(|m| m.modified()).ok();
        let before = written();
        let mut c = pc.cmd(&["host", "--service"]);
        for v in ["DISPLAY", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE"] {
            c.env_remove(v);
        }
        // Where a Wayland desktop of the person running this would show.
        c.env("XDG_RUNTIME_DIR", &pc.0);
        c.envs(display.map(|d| ("DISPLAY", d)));
        let h = Sharing(c.stdout(Stdio::null()).spawn().unwrap());
        wait_for("the host to start", || written() != before);
        h
    };

    // A desktop that starts after the host, as when nobody has logged in yet.
    let waiting = host(None);
    let none_yet = !me.run(&["shot", "office"]).status.success();
    let (_strict, name) = own_screen(&["-extension", "XTEST"]);
    // Where there is one already, as in CI, a test in `linux.rs` covers this.
    if none_yet {
        assert!(me.ok(&["shot", "office"]).contains("(screen 1000x700)"));
    }
    // Commands are told of it too.
    let told = me.ok(&["exec", "office", "echo \"[$DISPLAY]\""]);
    assert!(told.starts_with("[:"), "{told}");
    drop(waiting);

    // One that allows no control says so, and can still be watched.
    let strict = host(Some(&name));
    let mut v = Watching::new(&me);
    v.say(b'c', &[1]);
    v.say(b'e', br#"[{"Move":{"x":0.5,"y":0.5}}]"#);
    let said = v.told();
    assert!(
        said.contains("NO_DESKTOP") && said.contains("XTEST"),
        "{said}"
    );
    assert_eq!(v.picture(), (1000, 700));
    drop((v, strict));

    let (_screen, name) = own_screen(&[]);
    let _host = host(Some(&name));
    let (x, n) = x11rb::connect(Some(&name)).unwrap();
    let root = x.setup().roots[n].root;
    let pointer = || x.query_pointer(root).unwrap().reply().unwrap();

    // Only the mouse moves here, which is no change.
    me.ok(&["shot", "office"]);
    let said = me.ok(&["click", "office", "300", "300", "--shot"]);
    assert!(said.contains("screen changed: no"), "{said}");

    // Caps Lock does not change what is typed, and stays on.
    let typed = me.0.join("typed");
    let mut c = Command::new("xterm");
    c.args(["-geometry", "80x24+0+0", "-e", "sh", "-c"])
        .arg(format!("echo; exec cat > '{}'", path(&typed)))
        .env("DISPLAY", &name);
    let _xterm = Sharing(c.spawn().expect("xterm"));
    wait_for("xterm", || typed.exists());
    std::thread::sleep(Duration::from_millis(500));
    me.ok(&["move", "office", "100", "100"]);
    for kind in [2, 3] {
        x.xtest_fake_input(kind, 66, 0, root, 0, 0, 0).unwrap();
    }
    wait_for("Caps Lock", || pointer().mask.contains(KeyButMask::LOCK));
    me.ok(&["type", "office", "Hello 1! \u{e9} \u{17c}\n"]);
    assert!(pointer().mask.contains(KeyButMask::LOCK));

    // In the live view, what cannot be done is skipped and the rest goes on.
    let mut v = Watching::new(&me);
    v.say(b'c', &[1]);
    v.say(b'e', br#"[{"KeyDown":"NoSuchKey"},{"KeyUp":"NoSuchKey"}]"#);
    let said = v.told();
    assert!(said.starts_with("NOT_DONE: unknown key"), "{said}");
    let long = serde_json::json!([{ "Text": "x".repeat(3 << 20) }]).to_string();
    v.say(b'e', long.as_bytes());
    let said = v.told();
    assert!(said.starts_with("NOT_DONE: that is too much"), "{said}");
    for k in [
        "PrintScreen",
        "Pause",
        "ContextMenu",
        "F24",
        "AudioVolumeMute",
    ] {
        v.say(
            b'e',
            format!(r#"[{{"KeyDown":"{k}"}},{{"KeyUp":"{k}"}}]"#).as_bytes(),
        );
    }
    // With Caps Lock and Shift together a browser says "b".
    v.say(
        b'e',
        br#"[{"KeyDown":"A"},{"KeyUp":"A"},{"KeyDown":"b"},{"KeyUp":"b"}]"#,
    );
    v.say(
        b'e',
        br#"[{"KeyDown":"Shift"},{"KeyDown":"c"},{"KeyUp":"c"}]"#,
    );
    v.say(
        b'e',
        br#"[{"KeyDown":"D"},{"KeyUp":"D"},{"KeyUp":"Shift"}]"#,
    );
    v.say(b'e', br#"[{"KeyDown":"Enter"},{"KeyUp":"Enter"}]"#);
    let want = "Hello 1! \u{e9} \u{17c}\n";
    let got = || std::fs::read_to_string(&typed).unwrap();
    wait_for("the keys", || got().lines().count() == 2);
    assert_eq!(
        got().strip_prefix(want).map(|s| s.contains("AbcD")),
        Some(true),
        "{:?}",
        got()
    );

    // A new screen size counts at once.
    v.say(b'e', br#"[{"Move":{"x":0.5,"y":0.5}}]"#);
    wait_for("the mouse", || {
        (pointer().root_x, pointer().root_y) == (500, 350)
    });
    let size = Command::new("xrandr")
        .args([
            "-d", &name, "--output", "screen", "--off", "--fb", "640x480",
        ])
        .status();
    assert!(size.expect("xrandr").success());
    wait_for("the new size", || v.picture() == (640, 480));
    v.say(b'e', br#"[{"Move":{"x":0.5,"y":0.5}}]"#);
    wait_for("the mouse on the new screen", || {
        (pointer().root_x, pointer().root_y) == (320, 240)
    });
}
