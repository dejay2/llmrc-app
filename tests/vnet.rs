//! The private network card for real: the helper runs as administrator, and
//! ordinary programs send and receive through the card it makes.
//!
//! Linux keeps this in a network of its own that is thrown away. macOS and
//! Windows cannot do that, and the last test installs the helper on any system,
//! so those run only where LLMRC_TEST_INSTALL=1 says that the computer may be
//! changed.

use std::{
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    process::Command,
    time::{Duration, Instant},
};

// The program is not a library, so this takes the module itself.
#[allow(dead_code)]
#[path = "../src/admin/mod.rs"]
mod admin;
#[allow(dead_code, unused_imports)]
#[path = "../src/vnet/mod.rs"]
mod vnet;

const BIN: &str = env!("CARGO_BIN_EXE_llmrc");
const ME: Ipv4Addr = Ipv4Addr::new(198, 18, 3, 4);
const YOU: Ipv4Addr = Ipv4Addr::new(198, 19, 5, 6);

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Killed when the test ends, however it ends.
#[cfg(target_os = "linux")]
struct Helper(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn eventually(what: &str, ok: impl Fn() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Only works while the card is there with this address.
fn bind(ip: Ipv4Addr) -> std::io::Result<UdpSocket> {
    let s = UdpSocket::bind((ip, 0))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    Ok(s)
}

fn gone(ip: Ipv4Addr) {
    eventually("the card goes away", || {
        bind(ip).is_err_and(|e| e.kind() == ErrorKind::AddrNotAvailable)
    });
}

fn sum(parts: &[&[u8]]) -> [u8; 2] {
    let all = parts.concat();
    let mut n: u32 = all
        .chunks(2)
        .map(|c| u32::from(c[0]) << 8 | u32::from(*c.get(1).unwrap_or(&0)))
        .sum();
    while n > 0xffff {
        n = (n & 0xffff) + (n >> 16);
    }
    (!(n as u16)).to_be_bytes()
}

/// A complete and correct packet, as another computer would send it.
fn udp(from: SocketAddr, to: SocketAddr, text: &[u8]) -> Vec<u8> {
    let (IpAddr::V4(src), IpAddr::V4(dst)) = (from.ip(), to.ip()) else {
        panic!("only IPv4 here");
    };
    let len = (8 + text.len() as u16).to_be_bytes();
    let mut u = [
        &from.port().to_be_bytes()[..],
        &to.port().to_be_bytes(),
        &len,
        &[0, 0],
        text,
    ]
    .concat();
    let check = sum(&[&src.octets(), &dst.octets(), &[0, 17], &len, &u]);
    u[6..8].copy_from_slice(&check);
    let mut ip = vec![0x45, 0];
    ip.extend((20 + u.len() as u16).to_be_bytes());
    ip.extend([0, 1, 0, 0, 64, 17, 0, 0]);
    ip.extend(src.octets());
    ip.extend(dst.octets());
    let check = sum(&[&ip]);
    ip[10..12].copy_from_slice(&check);
    ip.extend(u);
    ip
}

/// The next packet of this kind. Systems also send things of their own accord.
async fn next(r: &mut vnet::Reader, proto: u8, port: u16) -> Vec<u8> {
    let find = async {
        loop {
            let p = r.recv().await.expect("the helper is there");
            assert_eq!(p[0], 0x45);
            assert_eq!(p[12..16], ME.octets());
            if p[9] == proto && p[22..24] == port.to_be_bytes() {
                return p;
            }
        }
    };
    let found = tokio::time::timeout(Duration::from_secs(10), find).await;
    found.expect("the packet never came out of the card")
}

/// Tries this until the helper has noticed that the last one left.
async fn open(ip: Ipv4Addr) -> (vnet::Reader, vnet::Writer) {
    let start = Instant::now();
    loop {
        match vnet::open(ip).await {
            Ok(Some(card)) => return card,
            Ok(None) => panic!("it says that it is not switched on"),
            Err(e) => {
                assert!(start.elapsed() < Duration::from_secs(20), "{e:#}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Everything an llmrc does with a helper that is running.
async fn use_it() {
    let (mut r, mut w) = open(ME).await;

    // Out: what an ordinary program sends to another computer.
    let s = bind(ME).expect("the card has the address");
    let here = s.local_addr().unwrap();
    let there = SocketAddr::from((YOU, 7000));
    s.send_to(b"hello", there).unwrap();
    let p = next(&mut r, 17, 7000).await;
    assert_eq!(p[16..20], YOU.octets());
    assert_eq!(p[28..], *b"hello");

    // In: the answer. Lies about who sent it, and what is not a packet, are
    // dropped on the way, so the answer is the first thing to arrive.
    let mut buf = [0; 2000];
    for liar in ["10.1.2.3:7000", "127.0.0.1:7000", "8.8.8.8:7000"] {
        let lie = udp(liar.parse().unwrap(), here, b"lie");
        w.send(&lie).await.unwrap();
    }
    w.send(&udp(here, here, b"lie")).await.unwrap();
    w.send(&udp(there, SocketAddr::from((YOU, here.port())), b"lie"))
        .await
        .unwrap();
    w.send(b"rubbish").await.unwrap();
    w.send(&[]).await.unwrap();
    w.send(&[0x45; 5000]).await.unwrap();
    w.send(&udp(there, here, b"answer")).await.unwrap();
    let (n, from) = s.recv_from(&mut buf).expect("the answer arrives");
    assert_eq!((&buf[..n], from), (&b"answer"[..], there));

    // In: something nobody here asked for. Whether it may pass is decided
    // before this, so the system must not stop it.
    let service = bind(ME).unwrap();
    let to = service.local_addr().unwrap();
    // Windows' firewall needs half a second to notice a new card, and drops what
    // arrives before. Programs repeat what gets lost, and so does this there.
    let patience = Duration::from_secs(if cfg!(windows) { 10 } else { 0 });
    let each = Duration::from_millis(if cfg!(windows) { 500 } else { 5000 });
    service.set_read_timeout(Some(each)).unwrap();
    let start = Instant::now();
    let n = loop {
        w.send(&udp("198.18.9.9:1".parse().unwrap(), to, b"new"))
            .await
            .unwrap();
        match service.recv_from(&mut buf) {
            Ok((n, _)) => break n,
            Err(e) => assert!(start.elapsed() < patience, "never: {e}"),
        }
    };
    assert_eq!(buf[..n], *b"new");

    // The largest packet fits.
    let big = vec![7; vnet::MTU - 28];
    w.send(&udp(there, here, &big)).await.unwrap();
    assert_eq!(s.recv_from(&mut buf).unwrap().0, big.len());
    s.send_to(&big, there).unwrap();
    assert_eq!(next(&mut r, 17, 7000).await.len(), vnet::MTU);

    // TCP finds the way too.
    std::thread::spawn(|| {
        let _ = TcpStream::connect_timeout(&(YOU, 8000).into(), Duration::from_secs(1));
    });
    assert_eq!(next(&mut r, 6, 8000).await[33] & 0x12, 2, "asks to connect");

    // The computer can still reach itself on this address.
    s.send_to(b"self", here).unwrap();
    assert_eq!(s.recv_from(&mut buf).expect("reaches itself").0, 4);

    // Reading can be given up at any moment.
    for _ in 0..100 {
        tokio::select! {
            biased;
            _ = r.recv() => {}
            _ = tokio::task::yield_now() => {}
        }
    }
    s.send_to(b"still", there).unwrap();
    assert_eq!(next(&mut r, 17, 7000).await[28..], *b"still");

    // One at a time, and the first one keeps working.
    let e = refused(vnet::open(Ipv4Addr::new(198, 18, 3, 5)).await);
    assert!(e.contains("another llmrc"), "{e}");
    s.send_to(b"first", there).unwrap();
    assert_eq!(next(&mut r, 17, 7000).await[28..], *b"first");

    // The card goes when llmrc goes, and comes back with a new address.
    drop((s, service));
    drop((r, w));
    gone(ME);
    let again = Ipv4Addr::new(198, 19, 255, 254);
    let card = open(again).await;
    bind(again).expect("the new address works");
    assert!(bind(ME).is_err(), "the old one is gone");
    drop(card);
    gone(again);

    for bad in ["192.168.1.5", "198.18.0.0", "198.19.255.255", "0.0.0.0"] {
        let e = refused(vnet::open(bad.parse().unwrap()).await);
        assert!(e.contains("not a private llmrc address"), "{e}");
    }
}

fn refused(r: anyhow::Result<Option<(vnet::Reader, vnet::Writer)>>) -> String {
    match r {
        Ok(Some(_)) => panic!("it was let in"),
        Ok(None) => panic!("it says that it is not switched on"),
        Err(e) => format!("{e:#}"),
    }
}

/// The helper goes away and comes back.
async fn lose_it(kill: impl FnOnce()) {
    let (mut r, _w) = open(ME).await;
    kill();
    let end = async { while r.recv().await.is_ok() {} };
    let end = tokio::time::timeout(Duration::from_secs(20), end).await;
    end.expect("it says that the helper went away");
    gone(ME);
}

/// Runs this same test again through another program. True inside it.
#[cfg(target_os = "linux")]
fn inside(test: &str, through: &[&str]) -> bool {
    if std::env::var_os("LLMRC_TEST_INSIDE").is_some() {
        return true;
    }
    let s = Command::new(through[0])
        .args(&through[1..])
        .arg("env")
        .arg("LLMRC_TEST_INSIDE=1")
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .status()
        .unwrap();
    assert!(s.success(), "failed inside {}", through[0]);
    false
}

#[cfg(target_os = "linux")]
fn sh(command: &str) -> String {
    let o = Command::new("sh").args(["-c", command]).output().unwrap();
    let text = |b| String::from_utf8_lossy(b).into_owned();
    assert!(o.status.success(), "{command}: {}", text(&o.stderr));
    text(&o.stdout)
}

/// With no more rights than the installed one has.
#[cfg(target_os = "linux")]
fn helper(user: &str) -> Helper {
    let before = vnet_socket_age();
    let h = Helper(
        Command::new("setpriv")
            .args(["--bounding-set", "-all,+net_admin,+chown"])
            .args(["--inh-caps", "-all", "--no-new-privs"])
            .args([BIN, "netd", "--user", user])
            .spawn()
            .unwrap(),
    );
    eventually("the helper starts", || {
        vnet_socket_age().is_some() && vnet_socket_age() != before
    });
    h
}

#[cfg(target_os = "linux")]
fn vnet_socket_age() -> Option<(u64, u32)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata("/run/llmrc/network.sock").ok()?;
    (m.mode() & 0o777 == 0o600).then(|| (m.ino(), m.uid()))
}

/// A network, a /run and a "root" of its own, all gone when it ends.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a system that lets normal users make their own network (unshare -Urnm)"]
fn in_a_network_of_its_own() {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
    };

    if !inside("in_a_network_of_its_own", &["unshare", "-Urnm"]) {
        return;
    }
    // Hides what this computer has installed, too.
    sh("mount -t tmpfs none /run && mount -t tmpfs none /usr/local && ip link set lo up");
    // A way out for everything else, as on any computer. Without it the system
    // itself would drop packets that pretend to come from elsewhere.
    sh(
        "ip link add way-out type dummy && ip link set way-out up && ip route add default dev way-out",
    );
    let rt = runtime();
    assert!(rt.block_on(vnet::open(ME)).unwrap().is_none(), "not on");
    let no = Command::new(BIN).args(["netd", "--user", "me"]).output();
    assert!(!no.unwrap().status.success(), "that is not a user");

    let h = helper("0");
    rt.block_on(use_it());

    // Exactly one route, for the private range and nothing else.
    let card = rt.block_on(open(ME));
    let routes = sh("ip -4 route show table main");
    let ours: Vec<_> = routes.lines().filter(|l| l.contains("llmrc")).collect();
    assert_eq!(ours.len(), 1, "{routes}");
    assert!(ours[0].starts_with("198.18.0.0/15 dev llmrc "), "{routes}");
    assert!(sh("ip link show llmrc").contains("mtu 1280"));
    // A neighbour on another network card can neither reach that address nor
    // pretend to be one of the other computers, though Linux by itself would
    // let both through.
    sh("mkdir -p /run/netns; ip netns add near; \
        ip link add cable type veth peer name eth netns near; \
        ip addr add 10.9.9.1/24 dev cable; ip link set cable up; \
        ip -n near addr add 10.9.9.2/24 dev eth; ip -n near link set eth up; \
        ip -n near route add 198.18.0.0/15 via 10.9.9.1");
    let (own, wide) = (bind(ME).unwrap(), UdpSocket::bind("0.0.0.0:0").unwrap());
    wide.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let from_near = |from: &str, to: SocketAddr| {
        sh(&format!(
            "ip netns exec near python3 -I -c 'import socket; s=socket.socket(2,2); \
             s.bind((\"{from}\",0)); s.sendto(b\"hi\",(\"{}\",{}))'",
            to.ip(),
            to.port()
        ));
    };
    let near: SocketAddr = ([10, 9, 9, 1], wide.local_addr().unwrap().port()).into();
    from_near("10.9.9.2", near);
    let mut buf = [0; 9];
    wide.recv_from(&mut buf).expect("the cable works");
    from_near("10.9.9.2", own.local_addr().unwrap());
    sh(&format!("ip -n near addr add {YOU}/32 dev eth"));
    from_near(&YOU.to_string(), near);
    for s in [own, wide] {
        s.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        assert!(s.recv_from(&mut buf).is_err(), "a neighbour got through");
    }

    // The helper itself has nothing open that reaches a network.
    let pid = h.0.id();
    let has = sh(&format!("readlink /proc/{pid}/fd/*"));
    let sockets: Vec<_> = has
        .lines()
        .filter_map(|l| l.strip_prefix("socket:[")?.strip_suffix(']'))
        .collect();
    let on_networks = sh(&format!(
        "cd /proc/{pid}/net && cat tcp tcp6 udp udp6 raw raw6 packet netlink"
    ));
    assert!(!sockets.is_empty(), "{has}");
    for s in sockets {
        assert!(!on_networks.split_whitespace().any(|w| w == s), "{s}");
    }
    drop(card);
    gone(ME);

    // Programs of this user that do not follow the rules.
    let speak = |bytes: &[u8]| {
        let mut s = UnixStream::connect("/run/llmrc/network.sock").unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        s.write_all(bytes).unwrap();
        // The helper may hang up on us at any point from here.
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut said = vec![];
        let _ = s.read_to_end(&mut said);
        String::from_utf8_lossy(&said).into_owned()
    };
    for (bytes, answer) in [
        (&[0, 5, 1, 192, 168, 1, 1][..], "not a private"),
        (&[0, 5, 1, 198, 19, 255, 255], "not a private"),
        (&[0, 5, 9, 198, 18, 0, 1], "another version"),
        (&[0, 0], "another version"),
        (&[0xff, 0xff, 1], "not a packet"),
        (&[0, 5, 1], "cut"),
        (&[], ""),
    ] {
        eventually(answer, || {
            let said = speak(bytes);
            assert!(!sh("ip link").contains("llmrc"), "no card");
            said.contains(answer) && (!answer.is_empty() || said.is_empty())
        });
    }
    // Asks for a card, gets it, and then sends nonsense: cut off.
    eventually("nonsense ends it", || {
        let mut s = UnixStream::connect("/run/llmrc/network.sock").unwrap();
        s.write_all(&[0, 5, 1, 198, 18, 0, 9]).unwrap();
        let mut ready = [9; 2];
        s.read_exact(&mut ready).unwrap();
        if ready != [0, 0] {
            return false; // Still busy with the one before.
        }
        s.write_all(&[0xff; 100]).unwrap();
        let _ = s.read_to_end(&mut vec![]);
        true
    });
    gone(Ipv4Addr::new(198, 18, 0, 9));

    // The helper dies, and a new one takes over where the old one was.
    rt.block_on(lose_it(|| drop(h)));
    assert!(rt.block_on(vnet::open(ME)).unwrap().is_none(), "not on");
    sh("mkdir -p /usr/local/libexec/llmrc && touch /usr/local/libexec/llmrc/llmrc");
    let e = refused(rt.block_on(vnet::open(ME)));
    assert!(e.contains("not running"), "{e}");
    let h = helper("0");
    rt.block_on(use_it());

    // Somebody has taken the card's name.
    sh("ip link add llmrc type dummy");
    let e = refused(rt.block_on(vnet::open(ME)));
    assert!(e.contains("cannot make the network card"), "{e}");
    sh("ip link del llmrc");
    drop(rt.block_on(open(ME)));

    // The card is pulled out while in use.
    rt.block_on(lose_it(|| {
        sh("ip link del llmrc");
    }));
    drop(rt.block_on(open(ME)));
    drop(h);
}

/// With real users, which the test above cannot have.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs sudo without a password"]
fn other_users_are_kept_out() {
    use std::os::unix::{fs::MetadataExt, process::CommandExt};

    let test = "other_users_are_kept_out";
    if std::env::var_os("LLMRC_TEST_POSE").is_some() {
        // Another inner program: a normal user's, posing as the helper.
        let _fake = std::os::unix::net::UnixListener::bind("/run/pose/s").unwrap();
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    if let Ok(uid) = std::env::var("LLMRC_TEST_OPEN_AS") {
        // The inner program further down: tries to open the card as that user.
        return report(&uid);
    }
    if !inside(test, &["sudo", "-n", "unshare", "-nm"]) {
        return;
    }
    sh("mount -t tmpfs none /run && ip link set lo up");
    let h = helper("12345");
    // Where every user can run it: they may not enter this one's home folder.
    std::fs::copy(std::env::current_exe().unwrap(), "/run/test").unwrap();
    let open_as = |uid: u32| {
        let o = Command::new("/run/test")
            .args(["--exact", test, "--include-ignored", "--nocapture"])
            .env("LLMRC_TEST_OPEN_AS", uid.to_string())
            .uid(uid)
            .gid(uid)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let folder = std::fs::metadata("/run/llmrc").unwrap();
    assert_eq!((folder.uid(), folder.mode() & 0o777), (0, 0o755));
    assert!(open_as(12345).contains("as 12345: let in"));
    gone(ME);
    for other in [0, 12346] {
        let said = open_as(other);
        assert!(said.contains("for another user"), "{said}");
    }

    // A normal user's program in the helper's place is not believed, in a
    // folder of its own or even in the right one.
    drop(h);
    sh("mkdir /run/pose && chown 12345 /run/pose");
    let _fake = Helper(
        Command::new("/run/test")
            .args(["--exact", test, "--include-ignored"])
            .env("LLMRC_TEST_POSE", "1")
            .uid(12345)
            .spawn()
            .unwrap(),
    );
    eventually("the fake one starts", || {
        std::path::Path::new("/run/pose/s").exists()
    });
    sh("mv /run/pose/s /run/llmrc/network.sock");
    assert!(open_as(12345).contains("pretending"));
    sh("chown 12345 /run/llmrc");
    assert!(open_as(12345).contains("pretending"));
}

/// Reports what happens when the user running this opens the card.
fn report(who: &str) {
    let r = runtime().block_on(vnet::open(ME));
    println!(
        "as {who}: {}",
        match r {
            Ok(Some(_)) => "let in".into(),
            Ok(None) => "off".into(),
            Err(e) => format!("{e:#}"),
        }
    );
}

/// Runs the `installed` test as somebody else, who only reports.
#[cfg(unix)]
fn as_somebody_else() -> String {
    // Where every user can run it.
    let copy = format!("/tmp/llmrc-test-{}", std::process::id());
    std::fs::copy(std::env::current_exe().unwrap(), &copy).unwrap();
    let o = Command::new("sudo")
        .args(["-n", "-u", "nobody", "env", "LLMRC_TEST_OPEN_AS=nobody"])
        .args([&copy, "--exact", "installed"])
        .args(["--include-ignored", "--nocapture"])
        .output()
        .unwrap();
    std::fs::remove_file(&copy).unwrap();
    String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned()
}

#[cfg(windows)]
fn as_somebody_else() -> String {
    let script = r#"
        $ErrorActionPreference = 'Stop'
        $exe = "$env:PUBLIC\llmrc-test.exe"; $out = "$env:PUBLIC\llmrc-test.txt"
        Copy-Item $env:LLMRC_TEST_EXE $exe
        $word = -join (1..24 | ForEach-Object { [char](Get-Random -Minimum 97 -Maximum 123) })
        $word = ConvertTo-SecureString "$word-A1" -AsPlainText -Force
        New-LocalUser llmrctest -Password $word | Out-Null
        try {
            Add-LocalGroupMember -SID S-1-5-32-545 -Member llmrctest
            $who = New-Object Management.Automation.PSCredential('llmrctest', $word)
            # Start-Process fails when the program ends before it can wait for it,
            # hence the ping: five seconds.
            $run = "/c set LLMRC_TEST_OPEN_AS=guest&& $exe --exact installed --include-ignored --nocapture > $out 2>&1 & ping -n 6 127.0.0.1 > nul"
            Start-Process cmd.exe -ArgumentList $run -Credential $who -WorkingDirectory $env:PUBLIC -Wait
            Get-Content $out
        } finally {
            Remove-LocalUser llmrctest
            Remove-Item $exe, $out -ErrorAction SilentlyContinue
        }"#;
    let o = powershell()
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("LLMRC_TEST_EXE", std::env::current_exe().unwrap())
        .output()
        .unwrap();
    String::from_utf8_lossy(&[o.stdout, o.stderr].concat()).into_owned()
}

/// Without what a newer PowerShell leaves behind for this older one.
fn powershell() -> Command {
    let mut c = Command::new("powershell");
    c.env_remove("PSModulePath");
    c
}

/// A program of a normal user that took the helper's name first.
#[cfg(windows)]
fn fake_is_not_believed(rt: &tokio::runtime::Runtime) {
    use std::io::Read;
    let script = r#"
        $ErrorActionPreference = 'Stop'
        $me = [Security.Principal.WindowsIdentity]::GetCurrent().User
        $all = New-Object Security.Principal.SecurityIdentifier('S-1-1-0')
        $s = New-Object IO.Pipes.PipeSecurity
        $s.SetOwner($me)
        $s.AddAccessRule((New-Object IO.Pipes.PipeAccessRule($all, 'FullControl', 'Allow')))
        $p = New-Object IO.Pipes.NamedPipeServerStream('llmrc-network', 'InOut', 1, 'Byte', 'Asynchronous', 0, 0, $s)
        'ready'
        Start-Sleep 60"#;
    let mut fake = powershell()
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 5];
    let said = fake.stdout.take().unwrap().read_exact(&mut ready);
    let r = rt.block_on(vnet::open(ME));
    // Nor does `on` take it for the helper.
    let on = Command::new(BIN).args(["network", "on"]).output().unwrap();
    let off = Command::new(BIN).args(["network", "off"]).output().unwrap();
    fake.kill().unwrap();
    fake.wait().unwrap();
    said.expect("the fake one starts");
    assert_eq!(&ready, b"ready");
    let e = refused(r);
    assert!(e.contains("pretending"), "{e}");
    let said = String::from_utf8_lossy(&on.stderr);
    assert!(said.contains("another program"), "{on:?}");
    assert!(off.status.success(), "{off:?}");
    assert!(!vnet::PART.is_on());
}

/// The whole way: installs the helper as the owner would, uses it, and removes
/// it. Leaves nothing behind, but needs a computer where that may be tried.
#[test]
#[ignore = "changes this computer: needs LLMRC_TEST_INSTALL=1 and administrator rights without a password"]
fn installed() {
    if let Ok(who) = std::env::var("LLMRC_TEST_OPEN_AS") {
        return report(&who);
    }
    assert_eq!(
        std::env::var("LLMRC_TEST_INSTALL").as_deref(),
        Ok("1"),
        "this installs a system service; set LLMRC_TEST_INSTALL=1 if that is all right here"
    );
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            let _ = Command::new(BIN).args(["network", "off"]).status();
        }
    }
    let network = |what: &str| {
        let o = Command::new(BIN).args(["network", what]).output().unwrap();
        let said = [o.stdout, o.stderr].concat();
        let said = String::from_utf8_lossy(&said).into_owned();
        assert!(o.status.success(), "{what}: {said}");
        said
    };
    let rt = runtime();
    assert!(!vnet::PART.is_on(), "it is already on here");
    assert!(rt.block_on(vnet::open(ME)).unwrap().is_none());
    assert!(network("off").contains("was not on"));

    #[cfg(windows)]
    fake_is_not_believed(&rt);

    let _off = Off;
    network("on");
    assert!(vnet::PART.is_on());
    let said = as_somebody_else();
    assert!(said.contains("for another user"), "{said}");
    rt.block_on(use_it());
    // A second time updates it.
    network("on");
    rt.block_on(use_it());
    // It comes back by itself when it dies.
    rt.block_on(lose_it(kill_installed));
    let start = Instant::now();
    while !matches!(rt.block_on(vnet::open(ME)), Ok(Some(_))) {
        assert!(start.elapsed() < Duration::from_secs(90), "never came back");
        std::thread::sleep(Duration::from_millis(500));
    }
    gone(ME);
    // Switching off ends what is running.
    rt.block_on(lose_it(|| {
        network("off");
    }));
    assert!(!vnet::PART.is_on());
    assert!(rt.block_on(vnet::open(ME)).unwrap().is_none());
    assert!(network("off").contains("was not on"));
}

fn kill_installed() {
    let mut c = if cfg!(windows) {
        let mut c = powershell();
        c.args([
            "-NoProfile",
            "-Command",
            "Get-CimInstance Win32_Process -Filter \"Name='llmrc.exe'\" | Where-Object CommandLine -like '*netd*' | ForEach-Object { Stop-Process -Force -Id $_.ProcessId }",
        ]);
        c
    } else {
        let mut c = Command::new("sudo");
        // Written so that it does not match, and kill, itself.
        c.args(["-n", "pkill", "-9", "-f", "[l]lmrc/llmrc netd --user"]);
        c
    };
    assert!(c.status().unwrap().success());
}
