//! Switching the private network on and off. The part that needs administrator
//! rights runs as a program of its own, for as long as that takes.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::Subcommand;

use super::{card, channel, system};
use crate::admin::{self, Part, elevate, retry};
#[cfg(target_os = "macos")]
use crate::admin::{escaped, wait};

pub const PART: Part = Part {
    command: "network",
    what: "the private network",
    folder,
};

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
    admin::show_error(done, window)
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

fn install(user: &str) -> Result<()> {
    PART.check(user)?;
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
    PART.copy(user)?;
    imp::prepare()?;
    imp::start(user)?;
    // It is only on when the helper really runs.
    channel::started()
}

fn remove() -> Result<()> {
    if !system::is_admin()? {
        bail!("this needs administrator rights. Use: llmrc network off");
    }
    imp::stop()?;
    imp::forget()?;
    retry(|| system::remove_folder(&folder()?))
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
        let program = PART.program()?;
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
        let program = PART.program()?;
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
    use crate::admin::task;

    const TASK: &str = "llmrc-network";

    #[cfg(target_arch = "x86_64")]
    const WINTUN: &[u8] = include_bytes!("../../vendor/wintun/amd64/wintun.dll");
    #[cfg(target_arch = "aarch64")]
    const WINTUN: &[u8] = include_bytes!("../../vendor/wintun/arm64/wintun.dll");

    pub fn folder() -> Result<PathBuf> {
        Ok(system::program_files()?.join("llmrc"))
    }

    pub fn check() -> Result<()> {
        Ok(())
    }

    pub fn registered() -> Result<bool> {
        Ok(task::registered(TASK))
    }

    pub fn stop() -> Result<()> {
        task::stop(TASK, &PART).context("the network helper does not stop")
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
            task::powershell()?,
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

    pub fn start(user: &str) -> Result<()> {
        let what = "llmrc private network card";
        task::start(TASK, &PART, what, &format!("netd --user {user}"))
    }

    pub fn forget() -> Result<()> {
        task::forget(TASK)?;
        firewall("").context("cannot remove the firewall rule")
    }
}

pub use imp::folder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_strange_is_installed_for() {
        for bad in ["", "root", "1000 --x", "S-1-5-21\nx"] {
            let e = install(bad).unwrap_err().to_string();
            assert!(e.contains("is not a user"), "{e}");
        }
    }
}
