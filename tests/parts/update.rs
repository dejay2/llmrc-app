//! Updates between computers. Those that need a genuine one sign it with a key
//! that was made for this run: `tests/throwaway-key.sh` builds it into llmrc.

use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

use super::*;

const WINDOWS: &str = "windows-x64";

/// As `installer/seal.py` makes it, which has a test of its own below.
fn sealed(installer: &[u8], version: [u32; 3], platform: &str) -> Vec<u8> {
    let mut name = platform.as_bytes().to_vec();
    name.resize(16, 0);
    let numbers = [&[1], &version[..]].concat();
    let numbers: Vec<u8> = numbers.iter().flat_map(|n| n.to_be_bytes()).collect();
    let length = (installer.len() as u64).to_be_bytes();
    let head = [&b"llmrc-update-end"[..], &numbers, &name, &length].concat();
    let sig = key().sign(&[b"llmrc-update-v1\0", &head[..], installer].concat());
    [installer, &head, &sig.to_bytes()].concat()
}

fn key() -> SecretKey {
    let key = std::env::var("LLMRC_TEST_UPDATE_KEY")
        .expect("needs a key for this run: eval \"$(tests/throwaway-key.sh)\"");
    let key = data_encoding::HEXLOWER.decode(key.as_bytes()).unwrap();
    SecretKey::from_bytes(&key.try_into().unwrap())
}

fn kept(pc: &Pc) -> PathBuf {
    pc.state().join("updates").join("llmrc-setup.exe")
}

fn save(pc: &Pc, name: &str, what: &[u8]) -> String {
    let file = pc.0.join(name);
    std::fs::write(&file, what).unwrap();
    path(&file).into()
}

enum End {
    Tidy,
    /// Says no more, and does not hang up.
    Stall,
    /// Goes on for ever, 10 kB a second.
    Trickle,
}

type Answer = dyn Fn(&Value) -> (Vec<u8>, End) + Send + Sync;

fn frame(v: Value) -> Vec<u8> {
    let v = v.to_string().into_bytes();
    [&(v.len() as u32).to_be_bytes()[..], &v].concat()
}

/// Computers that `me` knows and that answer as they like.
fn sources(me: &Pc, all: Vec<(&str, Box<Answer>)>, test: impl FnOnce()) {
    run_async(async {
        let mut known = json!({});
        for (name, answer) in all {
            let key = SecretKey::generate();
            let ep = endpoint("127.0.0.1", key.clone()).await;
            let at = ep.bound_sockets()[0];
            known[name] =
                json!({ "id": key.public().to_string(), "relay": "none", "addrs": [at], "os": "" });
            let answer: Arc<Answer> = answer.into();
            tokio::spawn(async move {
                while let Some(c) = ep.accept().await {
                    let answer = answer.clone();
                    tokio::spawn(async move {
                        let c = c.await.unwrap();
                        let (mut s, mut r) = c.accept_bi().await.unwrap();
                        get(&mut r).await;
                        put(&mut s, &json!({ "Ok": { "name": "x", "os": "x", "run": "1", "scopes": [], "addrs": [at], "group": null } })).await;
                        s.finish().unwrap();
                        let (mut s, mut r) = c.accept_bi().await.unwrap();
                        let (said, end) = answer(&get(&mut r).await);
                        let _ = s.write_all(&said).await;
                        match end {
                            End::Tidy => drop(s.finish()),
                            End::Stall => {}
                            End::Trickle => {
                                while s.write_all(&[7; 1000]).await.is_ok() {
                                    tokio::time::sleep(Duration::from_millis(100)).await;
                                }
                            }
                        }
                        c.closed().await;
                    });
                }
            });
        }
        std::fs::write(me.state().join("hosts.json"), known.to_string()).unwrap();
        tokio::task::block_in_place(test);
    });
}

/// Says it holds this version, and then sends what `sent` gives: the size it
/// announces, and the bytes.
fn holds(version: &'static str, size: u64, sent: Vec<u8>, end: fn() -> End) -> Box<Answer> {
    Box::new(move |asked| {
        if *asked == json!("Update") {
            let held = json!({ "Ok": { "version": version, "platform": WINDOWS } });
            return (frame(held), End::Tidy);
        }
        assert_eq!(asked["SendUpdate"]["version"], version);
        let said = [frame(json!({ "Ok": size })), sent.clone()].concat();
        (said, end())
    })
}

/// What version 0.3.1 says to a request it has never heard of.
fn old_version() -> Box<Answer> {
    Box::new(|_| {
        let no = json!({ "Err": { "code": "BAD_REQUEST", "msg": "that computer did not understand the request; are both on the same llmrc version?" } });
        (frame(no), End::Tidy)
    })
}

#[test]
#[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
fn an_update_goes_from_one_computer_to_the_others() {
    let (pc, me, _host) = paired("up");
    let guest = Pc::new("up-guest");
    guest.ok(&["add", &pc.code(&["--allow", "view"]), "--name", "office"]);
    let said = me.ok(&["update", "--check"]);
    assert!(
        said.contains("Up to date as far as office knows."),
        "{said}"
    );

    let newest = sealed(&[b"MZ", &[7; 3 << 20][..]].concat(), [99, 0, 0], WINDOWS);
    let said = pc.ok(&["update", "offer", &save(&pc, "new.exe", &newest)]);
    assert!(said.contains("now offers llmrc 99.0.0"), "{said}");
    // An older one does not take its place, and what is not for Windows is no use.
    let older = save(&pc, "older.exe", &sealed(b"MZ", [98, 0, 0], WINDOWS));
    let said = pc.ok(&["update", "offer", &older]);
    assert!(said.contains("already offers 99.0.0"), "{said}");
    let odd = save(&pc, "odd.exe", &sealed(b"MZ", [100, 0, 0], "plan9"));
    pc.no(&["update", "offer", &odd], "plan9");
    let mut changed = sealed(b"MZ and more", [100, 0, 0], WINDOWS);
    changed[5] ^= 1;
    let changed = save(&pc, "changed.exe", &changed);
    pc.no(&["update", "offer", &changed], "NOT_GENUINE");
    assert_eq!(std::fs::read(kept(&pc)).unwrap(), newest);

    // Looking takes nothing in.
    let said = me.ok(&["update", "--check"]);
    assert!(said.contains("99.0.0 (from office)"), "{said}");
    assert!(!kept(&me).exists());
    me.ok(&["update", "--fetch"]);
    assert_eq!(std::fs::read(kept(&me)).unwrap(), newest);
    assert!(pc.log().contains("send update \"99.0.0\""));
    // Nothing private, so whoever may log in may have it.
    guest.ok(&["update", "--fetch"]);
    assert_eq!(std::fs::read(kept(&guest)).unwrap(), newest);

    // One damaged on the disk since is not used, but replaced.
    let mut bad = newest.clone();
    bad[1000] ^= 1;
    std::fs::write(kept(&me), &bad).unwrap();
    me.ok(&["update", "--fetch"]);
    assert_eq!(std::fs::read(kept(&me)).unwrap(), newest);

    // The window says the same.
    let mut here = Clicks::new(&me);
    let news = loop {
        let v = here.next();
        if !v["update"]["newer"].is_null() {
            break v["update"].clone();
        }
    };
    assert_eq!(news["newer"], "99.0.0");
    assert_eq!(news["from"], json!(["office"]));
    assert_eq!(news["version"], env!("CARGO_PKG_VERSION"));
    // These copies were not put here by the installer, on no system.
    let update = json!({"do": "update", "version": "99.0.0"});
    assert_eq!(here.click(update), Err("BY_HAND".into()));
}

#[test]
#[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
fn only_a_newer_one_is_an_update() {
    let (pc, me, _host) = paired("replay");
    for version in [env!("CARGO_PKG_VERSION"), "0.0.1"] {
        let v: Vec<u32> = version.split('.').map(|n| n.parse().unwrap()).collect();
        let u = sealed(b"MZ", v.try_into().unwrap(), WINDOWS);
        // Put there by hand, as no older one takes the place of a newer one.
        pc.ok(&["update", "offer", &save(&pc, "u.exe", &u)]);
        std::fs::write(kept(&pc), &u).unwrap();
        let said = me.ok(&["update", "--fetch"]);
        assert!(said.contains("Up to date as far as office knows"), "{said}");
        assert!(!kept(&me).exists());
    }
}

/// Whoever sends it, and whatever they say about it.
#[test]
#[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
fn a_bad_source_gives_nothing_and_hides_nothing() {
    let me = Pc::new("bad-source-me");
    let good = sealed(&[b"MZ", &[7; 100_000][..]].concat(), [99, 0, 0], WINDOWS);
    let size = good.len() as u64;
    let mut tampered = good.clone();
    tampered[50_000] ^= 1;
    let other = sealed(b"MZ", [98, 0, 0], WINDOWS);
    let more = [&good[..], b"x"].concat();
    let less = good[..good.len() - 1].to_vec();
    const TIDY: fn() -> End = || End::Tidy;
    const STALL: fn() -> End = || End::Stall;
    const TRICKLE: fn() -> End = || End::Trickle;
    let false_one = "NOT_GENUINE";
    for (what, size, sent, end, code, why) in [
        (
            "too much",
            size,
            more,
            TIDY,
            false_one,
            "longer than was said",
        ),
        (
            "too little",
            size,
            less.clone(),
            TIDY,
            false_one,
            "shorter than was said",
        ),
        (
            "other bytes",
            size,
            tampered,
            TIDY,
            false_one,
            "its seal is not the owner's",
        ),
        (
            "another version",
            other.len() as u64,
            other,
            TIDY,
            false_one,
            "it is 98.0.0",
        ),
        (
            "too large",
            (64 << 20) + 1,
            vec![],
            STALL,
            false_one,
            "impossible size",
        ),
        (
            "no end",
            u64::MAX,
            vec![],
            STALL,
            false_one,
            "impossible size",
        ),
        (
            "nothing more",
            size,
            less,
            STALL,
            "CUT_SHORT",
            "stopped sending",
        ),
        (
            "too slow",
            2 << 20,
            vec![],
            TRICKLE,
            "CUT_SHORT",
            "is too slow",
        ),
    ] {
        sources(&me, vec![("bad", holds("99.0.0", size, sent, end))], || {
            let o = finishes(me.cmd(&["update", "--fetch"]), Duration::from_secs(45));
            let said = text(&o.stderr);
            assert!(said.contains(why), "{what}: {said}");
            // Never as if all were well.
            assert_eq!(o.status.code(), Some(1), "{what}");
            assert!(said.contains(&format!("error: {code}")), "{what}: {said}");
            let said = text(&o.stdout);
            assert!(!said.contains("is here now"), "{what}: {said}");
            assert!(!said.contains("p to date"), "{what}: {said}");
        });
        let left = std::fs::read_dir(me.state().join("updates"));
        let left: Vec<_> = left.unwrap().map(|f| f.unwrap().file_name()).collect();
        assert!(left.iter().all(|f| f == "lock"), "{what}: {left:?}");
    }

    // One that offers a still newer one and does not give it is passed over, in
    // whatever way it fails. Each time it is asked, it says a higher version.
    let offers = || {
        let asked = AtomicU64::new(100);
        move || json!({ "Ok": { "version": format!("{}.0.0", asked.fetch_add(1, SeqCst)), "platform": WINDOWS } })
    };
    type Way = (&'static str, Option<Value>, fn() -> End, &'static str);
    let ways: [Way; 4] = [
        (
            "false",
            Some(json!({ "Ok": 1000 })),
            TRICKLE,
            "bad sent something",
        ),
        ("stalls", None, STALL, "bad stopped sending"),
        ("drops", None, TIDY, "the link to bad broke"),
        (
            "refuses",
            Some(json!({ "Err": { "code": "NO_UPDATE", "msg": "not now" } })),
            TIDY,
            "not now",
        ),
    ];
    for (what, says, end, why) in ways {
        let offer = offers();
        let bad: Box<Answer> = Box::new(move |asked| {
            if *asked == json!("Update") {
                return (frame(offer()), End::Tidy);
            }
            (says.clone().map(frame).unwrap_or_default(), end())
        });
        let all = vec![
            ("bad", bad),
            ("good", holds("99.0.0", size, good.clone(), TIDY)),
            ("old", old_version()),
        ];
        sources(&me, all, || {
            let out = finishes(me.cmd(&["update", "--fetch"]), Duration::from_secs(60));
            assert!(out.status.success(), "{what}: {}", text(&out.stderr));
            assert!(
                text(&out.stderr).contains(why),
                "{what}: {}",
                text(&out.stderr)
            );
            assert!(text(&out.stdout).contains("99.0.0 is here now"), "{what}");
        });
        assert_eq!(std::fs::read(kept(&me)).unwrap(), good, "{what}");
        std::fs::remove_file(kept(&me)).unwrap();
    }
}

/// Runs it to its end, or fails if that takes longer.
fn finishes(mut c: Command, limit: Duration) -> Output {
    let c = c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut c = Sharing(c.spawn().unwrap());
    let start = Instant::now();
    while c.0.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < limit, "it does not end");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut o = Output {
        status: c.0.wait().unwrap(),
        stdout: vec![],
        stderr: vec![],
    };
    c.0.stdout
        .take()
        .unwrap()
        .read_to_end(&mut o.stdout)
        .unwrap();
    c.0.stderr
        .take()
        .unwrap()
        .read_to_end(&mut o.stderr)
        .unwrap();
    o
}

/// Needs no key: nothing here was ever genuine.
#[test]
fn what_is_not_sealed_is_no_update() {
    let (pc, me, _host) = paired("unsealed");
    let plain = save(&pc, "plain.exe", &[b"MZ", &[0; 5000][..]].concat());
    pc.no(&["update", "offer", &plain], "NOT_GENUINE");
    pc.no(&["update", "offer", "no-such-file"], "cannot read");
    let big = std::fs::File::create(pc.0.join("big.exe")).unwrap();
    big.set_len((64 << 20) + 1).unwrap();
    let big = pc.0.join("big.exe");
    pc.no(&["update", "offer", path(&big)], "TOO_LARGE");
    pc.no(&["installer", "keep", &plain], "NOT_GENUINE");
    assert!(!kept(&pc).exists());
    me.ok(&["update", "--check"]);
}

#[test]
fn computers_that_know_nothing_or_do_not_answer() {
    let me = Pc::new("quiet-sources");
    let check = || me.ok(&["update", "--check"]);
    assert!(check().contains("no other computers to ask"));
    sources(&me, vec![("old", old_version())], || {
        let said = check();
        assert!(said.contains("No newer version found. Too old"), "{said}");
    });
    // That one is off now.
    let said = check();
    assert!(said.contains("Could not reach any"), "{said}");
    assert!(!said.contains("p to date"), "{said}");
    let odd: Box<Answer> = Box::new(|_| (frame(json!({ "Ok": [1, "x"] })), End::Tidy));
    let version: Box<Answer> = Box::new(|_| {
        let held = json!({ "Ok": { "version": "99", "platform": WINDOWS } });
        (frame(held), End::Tidy)
    });
    sources(&me, vec![("odd", odd), ("version", version)], || {
        let said = check();
        assert!(said.contains("as far as version knows"), "{said}");
    });
}

#[test]
fn a_computer_that_may_not_connect_gets_no_update() {
    let (pc, other) = (Pc::new("no-update-host"), Pc::new("no-update-other"));
    let _host = pc.host();
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        other.ok(&["add", &pc.code(&["--allow", "view"]), "--name", "x"]);
        let to = local(&pc);
        let (conn, hi) = login(&ep, &other, &to).await;
        assert!(hi["Ok"].is_object(), "{hi}");
        assert_eq!(ask(&conn, &json!("Update")).await, json!({ "Ok": null }));
        let send = json!({ "SendUpdate": { "version": "99.0.0" } });
        assert_eq!(ask(&conn, &send).await["Err"]["code"], "NO_UPDATE");

        // At once, also over a connection that is still open. The host closes that
        // one within half a second, which may be before it hears the question. So
        // again, until it did hear one.
        let mut conn = conn;
        let mut rounds = 0;
        loop {
            for line in pc.ok(&["devices"]).lines() {
                pc.ok(&["revoke", line.split_whitespace().nth(1).unwrap()]);
            }
            let heard = async {
                let (mut s, mut r) = conn.open_bi().await.ok()?;
                put(&mut s, &json!("Update")).await;
                let mut head = [0; 4];
                r.read_exact(&mut head).await.ok()?;
                let mut b = vec![0; u32::from_be_bytes(head) as usize];
                r.read_exact(&mut b).await.ok()?;
                Some(text(&b))
            };
            if let Some(said) = heard.await {
                assert!(said.contains("NOT_PAIRED"), "{said}");
                break;
            }
            rounds += 1;
            assert!(rounds < 20, "it never answered");
            other.ok(&["add", &pc.code(&["--allow", "view"]), "--name", "x"]);
            conn = login(&ep, &other, &to).await.0;
        }
        // And then it is closed.
        let closed = tokio::time::timeout(Duration::from_secs(20), conn.closed()).await;
        let closed = closed.expect("it stays open").to_string();
        assert!(closed.contains("access removed"), "{closed}");
        let (_, no) = login(&ep, &other, &to).await;
        assert_eq!(no["Err"]["code"], "NOT_PAIRED", "{no}");
    });
}

#[test]
#[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
fn one_computer_takes_only_two_at_once() {
    let (pc, me, _host) = paired("two-updates");
    let u = sealed(&vec![7; 20 << 20], [99, 0, 0], WINDOWS);
    pc.ok(&["update", "offer", &save(&pc, "u.exe", &u)]);
    let to = local(&pc);
    run_async(async {
        let ep = endpoint("127.0.0.1", SecretKey::generate()).await;
        let send = json!({ "SendUpdate": { "version": "99.0.0" } });
        let mut open = vec![];
        for n in 0..3 {
            let (conn, _) = login(&ep, &me, &to).await;
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            put(&mut s, &send).await;
            let said = get(&mut r).await; // and no more of it
            match n {
                2 => assert_eq!(said["Err"]["code"], "TOO_MANY", "{said}"),
                _ => assert_eq!(said["Ok"], u.len() as u64, "{said}"),
            }
            open.push((conn, s, r));
        }
        // None of them takes more of it, so soon they lose their places.
        let start = Instant::now();
        loop {
            let (conn, _) = login(&ep, &me, &to).await;
            let (mut s, mut r) = conn.open_bi().await.unwrap();
            put(&mut s, &send).await;
            let said = get(&mut r).await;
            if said["Ok"] == u.len() as u64 {
                break;
            }
            assert_eq!(said["Err"]["code"], "TOO_MANY", "{said}");
            assert!(start.elapsed() < Duration::from_secs(40), "still taken");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

/// One that goes on is not one that was broken off.
#[test]
fn an_update_that_goes_on_has_not_failed() {
    let pc = Pc::new("goes-on");
    let updates = pc.state().join("updates");
    pc.ok(&["update", "--check"]); // makes that folder
    let report = json!({ "version": "99.0.0", "error": "it was broken off", "at": 1 });
    std::fs::write(pc.state().join("update.json"), report.to_string()).unwrap();
    for lock in ["install.lock", "updater.lock"] {
        let busy = std::fs::File::create(updates.join(lock)).unwrap();
        busy.lock().unwrap();
        let said = pc.ok(&["update", "--check"]);
        assert!(said.contains("99.0.0 is being installed now"), "{said}");
        assert!(!said.contains("did not work"), "{said}");
        pc.no(&["update"], "BUSY");
        // A window that is open meanwhile hears how it ended.
        let mut window = Clicks::new(&pc);
        let mut last = || loop {
            let v = window.next();
            if !v["update"].is_null() {
                break v["update"]["last"].clone();
            }
        };
        assert_eq!(last()["going"], true);
        drop(busy);
        let end = loop {
            let l = last();
            if l["going"] != true {
                break l;
            }
        };
        assert_eq!(end["error"], "it was broken off");
        let said = pc.ok(&["update", "--check"]);
        assert!(said.contains("did not work: it was broken off"), "{said}");
    }
}

/// The copy that installs is what the next window would delete.
#[cfg(windows)]
#[test]
fn nobody_deletes_the_copy_at_work() {
    let pc = Pc::new("at-work");
    let updates = pc.state().join("updates");
    pc.ok(&["update", "--check"]); // makes that folder
    let old = updates.join("old-window.exe");
    for lock in ["install.lock", "updater.lock"] {
        std::fs::write(&old, "window").unwrap();
        let busy = std::fs::File::create(updates.join(lock)).unwrap();
        busy.lock().unwrap();
        let window = Clicks::new(&pc);
        std::thread::sleep(Duration::from_secs(4));
        assert!(old.exists(), "{lock}");
        drop((busy, window));
        let _next = Clicks::new(&pc);
        wait_for("it to be tidied up", || !old.exists());
    }
}

/// On Windows it asks for permission. Elsewhere a page must not start it.
#[cfg(not(windows))]
#[test]
fn a_page_renews_no_helper_here() {
    let pc = Pc::new("renew");
    let mut window = Clicks::new(&pc);
    // First one that does not exist, as this must fail before anything is done.
    for helper in ["none", "network"] {
        let renew = json!({ "do": "renew", "helper": helper });
        assert_eq!(window.click(renew), Err("BY_HAND".into()));
    }
}

#[test]
#[ignore = "changes this computer: needs LLMRC_TEST_INSTALL=1"]
fn removing_goes_on_after_a_failure() {
    assert_eq!(std::env::var("LLMRC_TEST_INSTALL").as_deref(), Ok("1"));
    let pc = Pc::new("removing");
    let updates = pc.state().join("updates");
    pc.ok(&["update", "--check"]); // makes that folder
    std::fs::write(updates.join("llmrc-setup.exe"), "x").unwrap();
    // A window that does not close.
    let window = std::fs::File::create(pc.state().join("window.lock")).unwrap();
    window.lock_shared().unwrap();
    pc.no(&["installer", "remove"], "a window of llmrc does not close");
    assert!(!updates.exists());
}

/// The last look, just before it is run, does not rely on the earlier ones.
#[cfg(windows)]
#[test]
#[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
fn what_was_changed_after_it_arrived_is_not_run() {
    let pc = Pc::new("last-look");
    let (program, launcher) = (pc.0.join("llmrc.exe"), pc.0.join("llmrc-window.exe"));
    let updates = pc.state().join("updates");
    std::fs::create_dir_all(&updates).unwrap();
    std::fs::copy(BIN, updates.join("updater.exe")).unwrap();
    std::fs::copy(BIN, &program).unwrap();
    for file in [&launcher, &updates.join("old-window.exe")] {
        std::fs::write(file, "window").unwrap();
    }
    // If it is run, it ends with a code of its own.
    let real = std::fs::read(r"C:\Windows\System32\where.exe").unwrap();
    let good = sealed(&real, [99, 0, 0], WINDOWS);
    let mut changed = good.clone();
    changed[real.len() / 2] ^= 1;
    for (what, update, why) in [
        ("changed", changed, "its seal is not the owner's"),
        (
            "older",
            sealed(&real, [0, 0, 1], WINDOWS),
            "that update is 0.0.1",
        ),
        (
            "another",
            sealed(&real, [98, 0, 0], WINDOWS),
            "that update is 98.0.0",
        ),
        (
            "for another system",
            sealed(&real, [99, 0, 0], "plan9"),
            "for plan9",
        ),
        ("good", good, "stopped with code"),
    ] {
        std::fs::write(kept(&pc), update).unwrap();
        pc.ok(&[
            "update",
            "install",
            "--version",
            "99.0.0",
            "--program",
            path(&program),
        ]);
        let report = pc.json("update.json");
        let said = report["error"].as_str().unwrap();
        assert!(said.contains(why), "{what}: {said}");
    }
}

/// What the release does with the owner's key.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
fn the_release_makes_seals_that_work() {
    let pc = Pc::new("seal");
    let installer = save(&pc, "setup.exe", b"MZ and more");
    let (key, out) = (key(), pc.0.join("sealed.exe"));
    let der = data_encoding::HEXLOWER
        .decode(b"302e020100300506032b657004220420")
        .unwrap();
    let der = [&der[..], &key.to_bytes()].concat();
    let pem = data_encoding::BASE64.encode(&der);
    let pem = format!("-----BEGIN PRIVATE KEY-----\n{pem}\n-----END PRIVATE KEY-----\n");
    let seal = |public: &str| {
        Command::new("python3")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/installer/seal.py"))
            .args([&installer, "99.0.0", WINDOWS, public, path(&out)])
            .env("LLMRC_UPDATE_KEY", &pem)
            .output()
            .unwrap()
    };
    // With a secret that does not fit the program, it makes nothing.
    let no = seal(&SecretKey::generate().public().to_string());
    assert!(!no.status.success() && !out.exists());
    let o = seal(&key.public().to_string());
    assert!(o.status.success(), "{}", text(&o.stderr));
    let made = std::fs::read(&out).unwrap();
    assert_eq!(made, sealed(b"MZ and more", [99, 0, 0], WINDOWS));
    pc.ok(&["update", "offer", path(&out)]);
}
