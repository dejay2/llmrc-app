//! The network card itself.

use std::net::Ipv4Addr;

use anyhow::{Context, Result};
use tun_rs::{AsyncDevice, DeviceBuilder, SyncDevice};

use super::{MTU, PREFIX};

/// macOS insists on names of its own.
#[cfg(not(target_os = "macos"))]
pub const NAME: &str = "llmrc";

/// Always the same one, so that the firewall rule keeps knowing the card.
#[cfg(windows)]
const GUID: u128 = 0xc69970fc_b108_4887_bfcc_c47ca52053c0;

fn builder() -> Result<DeviceBuilder> {
    let b = DeviceBuilder::new().mtu(MTU as u16);
    #[cfg(not(target_os = "macos"))]
    let b = b.name(NAME);
    #[cfg(target_os = "macos")]
    let b = b.associate_route(false);
    #[cfg(windows)]
    let b = b
        .description("llmrc")
        .device_guid(GUID)
        // By its full path: a folder that only administrators can change.
        .wintun_file(
            super::setup::folder()?
                .join("wintun.dll")
                .into_os_string()
                .into_string()
                .ok()
                .context("the Program Files folder has an odd name")?,
        );
    Ok(b)
}

/// A card without an address, to see whether this computer can make one.
pub fn test() -> Result<SyncDevice> {
    builder()?
        .build_sync()
        .context("this computer cannot make a network card")
}

/// Linux takes packets for the card's address from any other network card too, so
/// that a stranger in the same café could get past the owner's permissions, or
/// pretend to be one of the other computers. This leaves only our card.
#[cfg(target_os = "linux")]
pub fn guard() -> Result<()> {
    let range = format!("{}/{PREFIX}", super::RANGE);
    let others = format!("iifname != {{ \"{NAME}\", \"lo\" }}");
    // Takes the place of an older one in one go.
    let rules = format!(
        "add table inet llmrc
        delete table inet llmrc
        table inet llmrc {{
            chain in {{
                type filter hook input priority -300
                {others} ip daddr {range} drop
                {others} ip saddr {range} drop
            }}
        }}"
    );
    super::system::run("nft", &[&rules]).context("cannot set the firewall rule")
}

#[cfg(target_os = "linux")]
pub fn unguard() {
    // There is none if it could not be set, and it does no harm without a card.
    let _ = super::system::run("nft", &["delete table inet llmrc"]);
}

/// The card is there for as long as what this returns. Everything for private
/// addresses goes to it, and nothing else does.
pub fn up(ip: Ipv4Addr) -> Result<AsyncDevice> {
    // Before the card, so that there is no moment without it. Not a reason to
    // stop: who switched the network on was told if it cannot be done here.
    #[cfg(target_os = "linux")]
    if let Err(e) = guard() {
        eprintln!("{e:#}");
    }
    let b = builder()?;
    #[cfg(not(target_os = "macos"))]
    let b = b.ipv4(ip, PREFIX, None);
    #[cfg(target_os = "macos")]
    let b = b.ipv4(ip, 32, Some(ip));
    let card = b.build_async().context("cannot make the network card")?;
    #[cfg(target_os = "macos")]
    route(&card.name()?)?;
    Ok(card)
}

/// macOS does not send a whole range to a card by itself. The route goes when
/// the card goes.
#[cfg(target_os = "macos")]
fn route(card: &str) -> Result<()> {
    let range = format!("{}/{PREFIX}", super::RANGE);
    let out = std::process::Command::new("/sbin/route")
        .args(["-n", "add", "-inet", "-net", &range, "-interface", card])
        .output()
        .context("cannot run /sbin/route")?;
    // It also reports success when it failed, but then it complains.
    if !out.status.success() || !out.stderr.is_empty() {
        anyhow::bail!(
            "cannot send {range} to the network card: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}
