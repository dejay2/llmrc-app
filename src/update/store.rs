//! The newest update this computer holds, and giving it to others.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use iroh::endpoint::SendStream;
use serde::{Deserialize, Serialize};
use tokio::{
    io::AsyncReadExt,
    sync::Semaphore,
    time::{Instant, error::Elapsed, timeout_at},
};

use super::seal::{self, MAX, Seal, TRAILER, Version, WINDOWS};
use crate::{config, proto::*};

/// What a computer says it holds. Only a claim, until the seal was checked.
#[derive(Serialize, Deserialize)]
pub struct Held {
    pub version: String,
    pub platform: String,
}

const FILE: &str = "llmrc-setup.exe";

pub fn folder() -> Result<PathBuf> {
    let dir = config::dir()?.join("updates");
    config::create_private_dir(&dir)?;
    Ok(dir)
}

pub fn file() -> Result<PathBuf> {
    Ok(folder()?.join(FILE))
}

/// Opens it and reads its trailer, which was checked when it was put there.
/// Nothing that has no trailer counts as an update.
fn open() -> Result<Option<(File, Seal, u64)>> {
    let mut f = match File::open(file()?) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("cannot read the update that is kept here"),
    };
    let size = f.metadata()?.len();
    if size < TRAILER as u64 {
        return Ok(None);
    }
    let mut trailer = [0; TRAILER];
    f.seek(SeekFrom::End(-(TRAILER as i64)))?;
    f.read_exact(&mut trailer)?;
    f.rewind()?;
    Ok(seal::read(&trailer, size).ok().map(|s| (f, s, size)))
}

pub fn held() -> Result<Option<Seal>> {
    Ok(open()?.map(|(_, seal, _)| seal))
}

/// Everything from here to its end, unless that is more than an update can be.
pub fn read(from: impl Read) -> Result<Vec<u8>> {
    let mut b = vec![];
    from.take(MAX + 1).read_to_end(&mut b)?;
    if b.len() as u64 > MAX {
        return Err(fail("TOO_LARGE", "that is too large for an llmrc update"));
    }
    Ok(b)
}

/// Held by whoever changes what is kept.
fn lock(folder: &Path) -> Result<File> {
    let lock = config::private_file(&folder.join("lock"), true)?;
    lock.lock()?;
    Ok(lock)
}

/// Is this version here, and genuine? One that was damaged since is deleted, so
/// that another can take its place.
pub fn has(version: Version) -> Result<bool> {
    has_in(&folder()?, version)
}

fn has_in(folder: &Path, version: Version) -> Result<bool> {
    let _lock = lock(folder)?;
    let file = folder.join(FILE);
    let f = match File::open(&file) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("cannot read the update that is kept here"),
    };
    let mut b = vec![];
    f.take(MAX + 1).read_to_end(&mut b)?;
    match seal::check(&b) {
        // Another genuine one may have taken its place.
        Ok(seal) => Ok(seal.version == version && seal.platform == WINDOWS),
        Err(_) => {
            std::fs::remove_file(file).context("cannot delete a damaged update")?;
            Ok(false)
        }
    }
}

/// Keeps it for this computer and the others, in place of an older one. Says
/// what it is, and whether it was kept.
pub fn keep(update: &[u8]) -> Result<(Seal, bool)> {
    let seal = seal::check(update)?;
    if seal.platform != WINDOWS {
        bail!("that update is for {}, which no llmrc uses", seal.platform);
    }
    let _lock = lock(&folder()?)?;
    let newer = |old: &Seal| old.version >= seal.version;
    if held()?.as_ref().is_some_and(newer)
        // Somebody may have damaged it.
        && seal::check(&read(File::open(file()?)?)?).as_ref().is_ok_and(newer)
    {
        return Ok((seal, false));
    }
    let (tmp, to) = (folder()?.join("new.tmp"), file()?);
    let mut f = config::private_file(&tmp, false)?;
    let written = f.write_all(update).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, to)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).context("cannot keep the update");
    }
    Ok((seal, true))
}

pub fn keep_file(path: &Path) -> Result<(Seal, bool)> {
    let f = File::open(path).with_context(|| format!("cannot read {}", path.display()))?;
    keep(&read(f)?)
}

/// At uninstalling.
pub fn forget() -> Result<()> {
    std::fs::remove_dir_all(folder()?).context("cannot remove the updates kept here")
}

// ---- for other computers ----

/// To all others together. One update takes seconds to minutes.
static SENDING: Semaphore = Semaphore::const_new(8);

/// How long an update may take on its way, on both sides: in any 20 seconds at
/// least a million bytes must come through, or the rest. So whoever stalls or only
/// trickles is found out soon, and even the largest update ends within half an hour.
pub struct Pace {
    until: Instant,
    missing: u64,
}

impl Pace {
    const TIME: Duration = Duration::from_secs(20);
    const BYTES: u64 = 1_000_000;

    pub fn start() -> Pace {
        Pace {
            until: Instant::now() + Pace::TIME,
            missing: Pace::BYTES,
        }
    }

    pub async fn keep<T>(&self, step: impl Future<Output = T>) -> Result<T, Elapsed> {
        timeout_at(self.until, step).await
    }

    pub fn moved(&mut self, bytes: usize) {
        self.missing = self.missing.saturating_sub(bytes as u64);
        if self.missing == 0 {
            *self = Pace::start();
        }
    }
}

pub fn offer() -> Result<Option<Held>> {
    Ok(held()?.map(|s| Held {
        version: s.version.to_string(),
        platform: s.platform,
    }))
}

pub async fn send(version: &str, s: &mut SendStream) -> Result<()> {
    let busy = |_| {
        fail(
            "TOO_MANY",
            "it is giving its update to many others now. Try again later",
        )
    };
    let _place = SENDING.try_acquire().map_err(busy)?;
    let same = open()?.filter(|(_, seal, _)| seal.version.to_string() == version);
    let Some((f, _, size)) = same else {
        return Err(fail("NO_UPDATE", "it no longer holds that update"));
    };
    let all = async {
        let mut f = tokio::fs::File::from_std(f);
        let mut pace = Pace::start();
        pace.keep(write_json(s, &Reply::Ok(size))).await??;
        let mut part = vec![0; 256 * 1024];
        let mut left = size;
        while left > 0 {
            let n = part.len().min(left as usize);
            f.read_exact(&mut part[..n]).await?;
            pace.keep(s.write_all(&part[..n])).await??;
            pace.moved(n);
            left -= n as u64;
        }
        anyhow::Ok(())
    };
    let done = all.await;
    if done.is_err() {
        // Otherwise it would look like a whole one that is too short.
        let _ = s.reset(1u32.into());
    }
    done.map_err(|e| match e.is::<Elapsed>() {
        true => fail("TOO_SLOW", "the update was taken too slowly"),
        false => e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    #[test]
    #[ignore = "needs a key for this run; see tests/throwaway-key.sh"]
    fn only_a_damaged_one_is_deleted() {
        let key = std::env::var("LLMRC_TEST_UPDATE_KEY").expect("needs a key for this run");
        let key = data_encoding::HEXLOWER.decode(key.as_bytes()).unwrap();
        let key = SecretKey::from_bytes(&key.try_into().unwrap());
        let dir = std::env::temp_dir().join(format!("llmrc-has-{}", crate::random_id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join(FILE);
        let [one, other] = ["99.0.0", "98.0.0"].map(|v| v.parse().unwrap());

        assert!(!has_in(&dir, one).unwrap(), "there is none");
        let good = seal::tests::sealed(&key, b"MZ", [99, 0, 0], WINDOWS);
        std::fs::write(&file, &good).unwrap();
        assert!(has_in(&dir, one).unwrap());
        assert!(!has_in(&dir, other).unwrap());
        assert_eq!(std::fs::read(&file).unwrap(), good, "it is genuine");
        // Not while somebody else is changing it.
        let held = lock(&dir).unwrap();
        std::fs::write(&file, b"half of it").unwrap();
        std::thread::scope(|s| {
            let asked = s.spawn(|| has_in(&dir, one));
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(&file, &good).unwrap();
            drop(held);
            assert!(asked.join().unwrap().unwrap());
        });
        std::fs::write(&file, &good[1..]).unwrap();
        assert!(!has_in(&dir, one).unwrap());
        assert!(!file.exists(), "it was damaged");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
