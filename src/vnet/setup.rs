//! Switching the private network on and off. The part that needs administrator
//! rights runs as a program of its own, for as long as that takes.

use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Subcommand;

use super::{card, channel, system};

#[derive(Subcommand)]
pub enum Network {
    /// Give this computer a private address that any program can use
    On,
    /// Remove it again
    Off,
    /// The part of `on` that runs as administrator
    #[command(hide = true)]
    Install {
        #[arg(long)]
        user: String,
        /// It has a window of its own: keep that open after an error
        #[arg(long)]
        window: bool,
    },
    /// The part of `off` that runs as administrator
    #[command(hide = true)]
    Remove {
        #[arg(long)]
        window: bool,
    },
}

pub fn command(what: Network) -> Result<()> {
    let (done, window) = match what {
        Network::On => return turn_on(),
        Network::Off => return turn_off(),
        Network::Install { user, window } => (install(&user), window),
        Network::Remove { window } => (remove(), window),
    };
    if let Err(e) = &done
        && window
    {
        eprintln!("error: {e:#}\nPress Enter to close this window.");
        std::io::stdin().read_line(&mut String::new())?;
    }
    done
}

/// Installed, for this user or another one.
pub fn is_on() -> bool {
    program().is_ok_and(|p| p.exists())
}

/// Installed, for this user. An error if that cannot be told.
pub fn is_on_for_us() -> Result<bool> {
    match std::fs::read_to_string(owner_file()?) {
        Ok(who) => Ok(who == system::user()?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).context("cannot tell who the private network is on for"),
    }
}

fn turn_on() -> Result<()> {
    println!(
        "This gives the computer a private address that any program can use to reach your other computers.\n\
         It needs a network card, so a small helper is installed that starts with the computer. That takes administrator rights, this one time."
    );
    if system::is_admin()? {
        install(&who_asks()?)?;
    } else {
        elevate(&["network", "install", "--user", &system::user()?])?;
    }
    println!("The private network is on. Undo with: llmrc network off");
    Ok(())
}

fn turn_off() -> Result<()> {
    // Also looks for what an interrupted `on` may have left.
    if !folder()?.exists() && !imp::registered()? {
        println!("The private network was not on.");
        return Ok(());
    }
    println!(
        "This removes the private network card and its helper. That takes administrator rights."
    );
    if system::is_admin()? {
        remove()?;
    } else {
        elevate(&["network", "remove"])?;
    }
    println!("The private network is off.");
    Ok(())
}

/// With `sudo llmrc network on` the network is for the person, not for root.
fn who_asks() -> Result<String> {
    if cfg!(unix)
        && let Ok(id) = std::env::var("SUDO_UID")
        && system::is_user(&id)
    {
        return Ok(id);
    }
    system::user()
}

fn program() -> Result<PathBuf> {
    let name = if cfg!(windows) { "llmrc.exe" } else { "llmrc" };
    Ok(folder()?.join(name))
}

/// Holds the id of the user it was installed for.
fn owner_file() -> Result<PathBuf> {
    Ok(folder()?.join("user"))
}

fn install(user: &str) -> Result<()> {
    if !system::is_user(user) {
        bail!("{user:?} is not a user");
    }
    if !system::is_admin()? {
        bail!("this needs administrator rights. Use: llmrc network on");
    }
    match std::fs::read_to_string(owner_file()?) {
        Ok(other) if other != user => bail!(
            "the private network is already on for another user of this computer ({other}). It can serve only one. To free it: llmrc network off"
        ),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("cannot tell who the private network is on for");
        }
        _ => {}
    }
    imp::check()?;
    if let Err(e) = try_install(user) {
        // Half of it is of no use to anyone.
        return Err(match remove() {
            Ok(()) => e,
            Err(left) => e.context(format!("some parts are left behind ({left:#}), because")),
        });
    }
    Ok(())
}

fn try_install(user: &str) -> Result<()> {
    imp::stop()?;
    system::own_folder(&folder()?)?;
    // A copy, because what runs as administrator must not be a file that any
    // program of this user can change. That such a program changes it just
    // before this copy is made cannot be excluded: the user was asked to trust
    // the file as it is now.
    #[cfg(target_os = "linux")]
    // Here it can: this is the very program that is running.
    let from = "/proc/self/exe";
    #[cfg(not(target_os = "linux"))]
    let from = std::env::current_exe()?;
    let from = std::fs::File::open(from).context("cannot read this program")?;
    retry(|| {
        use std::io::Seek;
        (&from).rewind()?;
        system::put(&program()?, &from, true)
    })?;
    system::put(&owner_file()?, user.as_bytes(), false)?;
    imp::prepare()?;
    imp::start(user)?;
    // It is only on when the helper really runs.
    wait(channel::listening).context("the network helper does not start")
}

fn remove() -> Result<()> {
    if !system::is_admin()? {
        bail!("this needs administrator rights. Use: llmrc network off");
    }
    imp::stop()?;
    imp::forget()?;
    retry(|| system::remove_folder(&folder()?))
}

fn wait(ready: impl Fn() -> bool) -> Result<()> {
    let start = Instant::now();
    while !ready() {
        if start.elapsed() > Duration::from_secs(20) {
            bail!("waited 20 seconds");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Windows and macOS need a moment to let go of a program that was stopped.
fn retry(what: impl Fn() -> Result<()>) -> Result<()> {
    let start = Instant::now();
    loop {
        match what() {
            Err(_) if start.elapsed() < Duration::from_secs(10) => {
                std::thread::sleep(Duration::from_millis(200));
            }
            r => return r,
        }
    }
}

#[cfg(unix)]
fn elevate(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    // Uses this terminal, to ask for the password.
    let done = Command::new("sudo").arg("--").arg(&exe).args(args).status();
    match done {
        Ok(s) if s.success() => Ok(()),
        // It has said why.
        Ok(_) => bail!("it did not work, for the reason shown above"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "`sudo` is not installed. As root, run: {} {}",
            exe.display(),
            args.join(" ")
        ),
        Err(e) => Err(e).context("cannot run sudo"),
    }
}

/// Windows shows its own question, and the other program gets its own window.
#[cfg(windows)]
fn elevate(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let exe = exe.to_str().context("the program path is not plain text")?;
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         $p = Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -Wait -PassThru; \
         exit $p.ExitCode",
        quoted(exe),
        quoted(&format!("{} --window", args.join(" ")))
    );
    let s = Command::new(imp::powershell()?)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        // A newer PowerShell that llmrc was started from leaves the folders of
        // its own commands there, which this one cannot use.
        .env_remove("PSModulePath")
        .status()
        .context("cannot run PowerShell")?;
    if !s.success() {
        bail!("administrator rights were refused, or it failed for the reason shown in its window");
    }
    Ok(())
}

/// As one piece of text for PowerShell, which also takes curly quotes as quotes.
#[cfg(any(windows, test))]
fn quoted(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out + "'"
}

/// In a settings file made of tags.
#[cfg(any(not(target_os = "linux"), test))]
fn escaped(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;

    use super::*;

    const UNIT: &str = "/etc/systemd/system/llmrc-network.service";
    const NAME: &str = "llmrc-network.service";

    pub fn folder() -> Result<PathBuf> {
        Ok("/usr/local/libexec/llmrc".into())
    }

    pub fn registered() -> Result<bool> {
        Ok(Path::new(UNIT).exists())
    }

    pub fn check() -> Result<()> {
        if !Path::new("/run/systemd/system").exists() {
            bail!("this Linux does not use systemd, which is needed to start the helper by itself");
        }
        Ok(())
    }

    /// Root's rights, minus everything the helper has no use for: it can change
    /// network cards, hand its socket to the user, and little else. It cannot
    /// send or receive anything over a network.
    pub fn unit(program: &str, user: &str) -> String {
        format!(
            "[Unit]
Description=llmrc private network card
StartLimitIntervalSec=0

[Service]
ExecStart={program} netd --user {user}
Restart=on-failure
RestartSec=2
RuntimeDirectory=llmrc
CapabilityBoundingSet=CAP_NET_ADMIN CAP_CHOWN
NoNewPrivileges=yes
DevicePolicy=closed
DeviceAllow=/dev/net/tun rw
IPAddressDeny=any
RestrictAddressFamilies=AF_UNIX AF_INET AF_NETLINK
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ProtectProc=invisible
ProtectClock=yes
ProtectHostname=yes
ProtectControlGroups=yes
ProtectKernelLogs=yes
ProtectKernelModules=yes
ProtectKernelTunables=yes
LockPersonality=yes
MemoryDenyWriteExecute=yes
RestrictNamespaces=yes
RestrictRealtime=yes
RestrictSUIDSGID=yes
SystemCallArchitectures=native
SystemCallFilter=@system-service

[Install]
WantedBy=multi-user.target
"
        )
    }

    pub fn stop() -> Result<()> {
        if registered()? {
            system::run("systemctl", &["stop", NAME])?;
        }
        Ok(())
    }

    pub fn prepare() -> Result<()> {
        card::test()?;
        if let Err(e) = card::guard() {
            println!(
                "Note: others on the network this computer is on could reach programs that listen on its private address. To keep them out, install `nftables` and run this again. ({e:#})"
            );
        }
        Ok(())
    }

    pub fn start(user: &str) -> Result<()> {
        let program = program()?;
        let program = program.to_str().context("odd folder name")?;
        system::put(Path::new(UNIT), unit(program, user).as_bytes(), false)?;
        system::run("systemctl", &["daemon-reload"])?;
        system::run("systemctl", &["enable", NAME])?;
        system::run("systemctl", &["restart", NAME])
    }

    pub fn forget() -> Result<()> {
        if registered()? {
            system::run("systemctl", &["disable", NAME])?;
            system::remove_file(Path::new(UNIT))?;
            card::unguard();
            system::run("systemctl", &["daemon-reload"])?;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::Path;

    use super::*;

    const PLIST: &str = "/Library/LaunchDaemons/dev.llmrc.network.plist";
    const NAME: &str = "system/dev.llmrc.network";
    const LAUNCHCTL: &str = "/bin/launchctl";

    pub fn folder() -> Result<PathBuf> {
        Ok("/Library/PrivilegedHelperTools/llmrc".into())
    }

    pub fn registered() -> Result<bool> {
        Ok(Path::new(PLIST).exists())
    }

    pub fn check() -> Result<()> {
        Ok(())
    }

    fn loaded() -> bool {
        system::run(LAUNCHCTL, &["print", NAME]).is_ok()
    }

    pub fn stop() -> Result<()> {
        if loaded() {
            system::run(LAUNCHCTL, &["bootout", NAME])?;
            wait(|| !loaded()).context("the network helper does not stop")?;
        }
        system::remove_folder(&channel::folder())
    }

    pub fn prepare() -> Result<()> {
        card::test().map(drop)
    }

    pub fn start(user: &str) -> Result<()> {
        let program = program()?;
        let program = escaped(program.to_str().context("odd folder name")?);
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>dev.llmrc.network</string>
<key>ProgramArguments</key><array><string>{program}</string><string>netd</string><string>--user</string><string>{user}</string></array>
<key>RunAtLoad</key><true/>
<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
<key>ProcessType</key><string>Interactive</string>
</dict></plist>
"#
        );
        system::put(Path::new(PLIST), plist.as_bytes(), false)?;
        // Undoes an earlier "never start this".
        system::run(LAUNCHCTL, &["enable", NAME])?;
        // Refuses for a moment after an older one was stopped.
        retry(|| system::run(LAUNCHCTL, &["bootstrap", "system", PLIST]))
    }

    pub fn forget() -> Result<()> {
        system::remove_file(Path::new(PLIST))
    }
}

#[cfg(windows)]
mod imp {
    use super::*;

    const TASK: &str = "llmrc-network";

    #[cfg(target_arch = "x86_64")]
    const WINTUN: &[u8] = include_bytes!("../../vendor/wintun/amd64/wintun.dll");
    #[cfg(target_arch = "aarch64")]
    const WINTUN: &[u8] = include_bytes!("../../vendor/wintun/arm64/wintun.dll");

    pub fn folder() -> Result<PathBuf> {
        Ok(system::program_files()?.join("llmrc"))
    }

    pub fn powershell() -> Result<PathBuf> {
        Ok(system::system32()?.join(r"WindowsPowerShell\v1.0\powershell.exe"))
    }

    fn tasks(args: &[&str]) -> Result<()> {
        system::run(system::system32()?.join("schtasks.exe"), args)
    }

    /// Normal users may not be allowed to see the task, so this only means
    /// something to an administrator.
    pub fn registered() -> Result<bool> {
        Ok(tasks(&["/query", "/tn", TASK]).is_ok())
    }

    pub fn check() -> Result<()> {
        Ok(())
    }

    pub fn stop() -> Result<()> {
        if !registered()? {
            return Ok(());
        }
        // Or it would soon be started again.
        tasks(&["/change", "/tn", TASK, "/disable"])?;
        // Fails too when it was not running, which is fine.
        let ended = tasks(&["/end", "/tn", TASK]);
        if channel::listening() {
            ended?;
            wait(|| !channel::listening()).context("the network helper does not stop")?;
        }
        Ok(())
    }

    /// Runs with only Windows' own firewall commands, whatever this user has put
    /// in their PowerShell folder.
    fn firewall(script: &str) -> Result<()> {
        let script = format!(
            "$ErrorActionPreference='Stop'; \
             $env:PSModulePath = $PSHOME + '\\Modules'; \
             Import-Module ($PSHOME + '\\Modules\\NetSecurity\\NetSecurity.psd1'); \
             Get-NetFirewallRule -Name {TASK} -ErrorAction SilentlyContinue | Remove-NetFirewallRule; \
             {script}"
        );
        system::run(
            powershell()?,
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        )
    }

    pub fn prepare() -> Result<()> {
        retry(|| system::put(&folder()?.join("wintun.dll"), WINTUN, true))?;
        // The rule is tied to the card, which must exist at that moment.
        let card = card::test()?;
        let range = format!("{}/{}", super::super::RANGE, super::super::PREFIX);
        firewall(&format!(
            "New-NetFirewallRule -Name {TASK} -DisplayName 'llmrc private network' \
             -Description 'llmrc itself decides which of your computers get this far' \
             -Direction Inbound -Action Allow -InterfaceAlias {} \
             -LocalAddress {range} -RemoteAddress {range} | Out-Null",
            card::NAME
        ))
        .context("cannot let your other computers through the Windows firewall")?;
        drop(card);
        Ok(())
    }

    /// Starts with Windows, and every minute in case it has stopped: Windows
    /// does not restart a task whose program ended by itself.
    fn task(program: &str, user: &str) -> String {
        let program = escaped(program);
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>llmrc private network card</Description></RegistrationInfo>
<Triggers>
<BootTrigger><Enabled>true</Enabled></BootTrigger>
<TimeTrigger><Repetition><Interval>PT1M</Interval></Repetition><StartBoundary>2020-01-01T00:00:00</StartBoundary><Enabled>true</Enabled></TimeTrigger>
</Triggers>
<Principals><Principal id="Author"><UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
<Settings>
<MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
<Priority>5</Priority>
</Settings>
<Actions Context="Author"><Exec><Command>"{program}"</Command><Arguments>netd --user {user}</Arguments></Exec></Actions>
</Task>
"#
        )
    }

    pub fn start(user: &str) -> Result<()> {
        let program = program()?;
        let program = program.to_str().context("odd folder name")?;
        let text: Vec<u8> = format!("\u{feff}{}", task(program, user))
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let file = folder()?.join("task.xml");
        system::put(&file, &text[..], false)?;
        let name = file.to_str().context("odd folder name")?;
        tasks(&["/create", "/tn", TASK, "/xml", name, "/f"])?;
        system::remove_file(&file)?;
        tasks(&["/run", "/tn", TASK])
    }

    pub fn forget() -> Result<()> {
        if registered()? {
            tasks(&["/delete", "/tn", TASK, "/f"])?;
        }
        firewall("").context("cannot remove the firewall rule")
    }
}

pub use imp::folder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_stays_text() {
        assert_eq!(quoted("C:\\Jo's\\a.exe"), "'C:\\Jo''s\\a.exe'");
        assert_eq!(quoted("a\u{2019};b"), "'a\u{2019}\u{2019};b'");
        assert_eq!(escaped("a<b>&c"), "a&lt;b&gt;&amp;c");
    }

    #[test]
    fn nobody_strange_is_installed_for() {
        for bad in ["", "root", "1000 --x", "S-1-5-21\nx"] {
            let e = install(bad).unwrap_err().to_string();
            assert!(e.contains("is not a user"), "{e}");
        }
    }
}
