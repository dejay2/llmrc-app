//! The seal on an update: who made it, which version it is and for what system.
//!
//! An update is the Windows installer with this at its end, where Windows and the
//! installer itself do not look:
//!
//! | bytes | what |
//! |---|---|
//! | 16 | `llmrc-update-end` |
//! | 4 | 1, for how the rest is written |
//! | 12 | the version, as three numbers |
//! | 16 | the system, filled up with zeros |
//! | 8 | how many bytes the installer has |
//! | 64 | the signature over a prefix, the 56 bytes above and the installer |
//!
//! Numbers have their highest byte first. `installer/seal.py` writes it.

use anyhow::{Context, Result};
use iroh::{PublicKey, Signature};

use crate::proto::fail;

/// The owner's key for updates. Only a build can choose another one, for tests:
/// nothing on a computer can.
const PUBLIC: &str = match option_env!("LLMRC_UPDATE_PUBLIC") {
    Some(key) => key,
    None => "db5fe312d550289ac7c55d4058e3d747bc0ecedcf1f6a6243159d868d2c10286",
};
/// A build for a person must have the owner's key.
const _: () = assert!(
    cfg!(debug_assertions) || option_env!("LLMRC_UPDATE_PUBLIC").is_none(),
    "LLMRC_UPDATE_PUBLIC is only for test builds. Unset it to build a release"
);

const MAGIC: &[u8; 16] = b"llmrc-update-end";
/// So that a signature for anything else can never pass for one of these.
const PREFIX: &[u8; 16] = b"llmrc-update-v1\0";
const FORMAT: u32 = 1;
const HEAD: usize = 56;
pub const TRAILER: usize = HEAD + Signature::LENGTH;
/// The largest update. Several times what one needs.
pub const MAX: u64 = 64 << 20;

/// The only system that installs updates by itself.
pub const WINDOWS: &str = "windows-x64";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct Version([u32; 3]);

impl Version {
    /// Of this program.
    pub fn own() -> Result<Version> {
        env!("CARGO_PKG_VERSION").parse()
    }
}

impl std::str::FromStr for Version {
    type Err = anyhow::Error;
    /// One spelling only.
    fn from_str(s: &str) -> Result<Self> {
        let number = |p: &str| p.parse().ok().filter(|n: &u32| n.to_string() == p);
        let parts: Option<Vec<u32>> = s.split('.').map(number).collect();
        let parts = parts.and_then(|p| p.try_into().ok());
        Ok(Version(parts.context("that is not a version")?))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c] = self.0;
        write!(f, "{a}.{b}.{c}")
    }
}

/// What a trailer says. True only if `check` gave it.
#[derive(Clone, PartialEq, Debug)]
pub struct Seal {
    pub version: Version,
    pub platform: String,
}

fn not_genuine(why: &str) -> anyhow::Error {
    fail(
        "NOT_GENUINE",
        format!("that is not a genuine llmrc update: {why}"),
    )
}

/// Reads the trailer of a file of `size` bytes, without checking who made it.
pub fn read(trailer: &[u8; TRAILER], size: u64) -> Result<Seal> {
    let (magic, rest) = trailer.split_at(16);
    if magic != MAGIC {
        return Err(not_genuine("it has no seal"));
    }
    let number = |at: usize| u32::from_be_bytes(rest[at..at + 4].try_into().expect("4 bytes"));
    if number(0) != FORMAT {
        return Err(not_genuine(
            "its seal is of a kind that this version does not know",
        ));
    }
    let length = u64::from_be_bytes(rest[32..40].try_into().expect("8 bytes"));
    if size > MAX || length.checked_add(TRAILER as u64) != Some(size) {
        return Err(not_genuine("it has another size than its seal says"));
    }
    let name = &rest[16..32];
    let name = match name.iter().position(|b| *b == 0) {
        Some(end) if name[end..].iter().all(|b| *b == 0) => &name[..end],
        _ => name,
    };
    let plain = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-';
    if name.is_empty() || !name.iter().all(plain) {
        return Err(not_genuine("it does not say for what system it is"));
    }
    Ok(Seal {
        version: Version([number(4), number(8), number(12)]),
        platform: String::from_utf8_lossy(name).into_owned(),
    })
}

/// Checks a whole update and says what it is.
pub fn check(update: &[u8]) -> Result<Seal> {
    check_with(update, &PUBLIC.parse()?)
}

fn check_with(update: &[u8], key: &PublicKey) -> Result<Seal> {
    let Some((installer, trailer)) = update.split_last_chunk::<TRAILER>() else {
        return Err(not_genuine("it is too short"));
    };
    let seal = read(trailer, update.len() as u64)?;
    let (head, sig) = trailer.split_last_chunk().expect("longer than that");
    let signed = [PREFIX.as_slice(), head, installer].concat();
    if key.verify(&signed, &Signature::from_bytes(sig)).is_err() {
        return Err(not_genuine("its seal is not the owner's"));
    }
    Ok(seal)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use iroh::SecretKey;

    pub fn sealed(key: &SecretKey, installer: &[u8], version: [u32; 3], platform: &str) -> Vec<u8> {
        let mut name = [0; 16];
        name[..platform.len()].copy_from_slice(platform.as_bytes());
        let mut head = MAGIC.to_vec();
        head.extend(FORMAT.to_be_bytes());
        head.extend(version.iter().flat_map(|n| n.to_be_bytes()));
        head.extend(name);
        head.extend((installer.len() as u64).to_be_bytes());
        assert_eq!(head.len(), HEAD);
        let sig = key.sign(&[PREFIX, &head[..], installer].concat());
        [installer, &head, &sig.to_bytes()].concat()
    }

    #[test]
    fn a_good_seal_says_what_it_is() {
        let key = SecretKey::generate();
        for installer in [&b""[..], b"MZ installer"] {
            let u = sealed(&key, installer, [1, 20, 3], WINDOWS);
            let s = check_with(&u, &key.public()).unwrap();
            assert_eq!(s.version.to_string(), "1.20.3");
            assert_eq!(s.platform, WINDOWS);
        }
    }

    /// Whichever byte it is: of the installer, or of any part of the seal.
    #[test]
    fn nothing_can_be_changed() {
        let key = SecretKey::generate();
        let good = sealed(&key, b"MZ installer", [1, 2, 3], WINDOWS);
        for at in 0..good.len() {
            for bit in [1, 0x20, 0x80] {
                let mut bad = good.clone();
                bad[at] ^= bit;
                let e = check_with(&bad, &key.public()).unwrap_err().to_string();
                assert!(e.starts_with("NOT_GENUINE"), "{at}: {e}");
            }
        }
        for n in 0..good.len() {
            assert!(check_with(&good[..n], &key.public()).is_err(), "cut to {n}");
            assert!(check_with(&good[good.len() - n..], &key.public()).is_err());
        }
        for more in [&b"x"[..], &good] {
            assert!(check_with(&[&good, more].concat(), &key.public()).is_err());
            assert!(check_with(&[more, &good].concat(), &key.public()).is_err());
        }
    }

    #[test]
    fn nobody_else_can_make_one() {
        let (key, other) = (SecretKey::generate(), SecretKey::generate());
        let u = sealed(&other, b"MZ", [1, 2, 3], WINDOWS);
        assert!(check_with(&u, &key.public()).is_err());
        // Nor is a signature by the owner over something else one of these.
        let (head, _) = u.split_last_chunk::<64>().unwrap();
        for said in [head.to_vec(), [&head[2..], &head[..2]].concat()] {
            let u = [head, &key.sign(&said).to_bytes()].concat();
            assert!(check_with(&u, &key.public()).is_err());
        }
    }

    #[test]
    fn sizes_that_cannot_be() {
        let key = SecretKey::generate();
        let good = sealed(&key, b"MZ", [1, 2, 3], WINDOWS);
        let mut t: [u8; TRAILER] = *good.last_chunk().unwrap();
        for length in [u64::MAX, u64::MAX - TRAILER as u64 + 1, 1 << 40, 0, 1, 3] {
            t[48..56].copy_from_slice(&length.to_be_bytes());
            assert!(read(&t, good.len() as u64).is_err(), "{length}");
        }
        // Right, but more than anybody needs.
        for (length, fine) in [
            (MAX - TRAILER as u64, true),
            (MAX - TRAILER as u64 + 1, false),
        ] {
            t[48..56].copy_from_slice(&length.to_be_bytes());
            assert_eq!(read(&t, length + TRAILER as u64).is_ok(), fine);
        }
    }

    #[test]
    fn versions_in_order() {
        let v = |s: &str| s.parse::<Version>().unwrap();
        let order = ["0.0.0", "0.3.9", "0.3.10", "0.4.0", "0.10.0", "1.0.0"];
        assert!(order.windows(2).all(|w| v(w[0]) < v(w[1])));
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "01.2.3",
            "+1.2.3",
            " 1.2.3",
            "1.2.-3",
            "1.2.4294967296",
            "1.2.3-beta",
        ] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
        Version::own().unwrap();
        PUBLIC.parse::<PublicKey>().unwrap();
    }
}
