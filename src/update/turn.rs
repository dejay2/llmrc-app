//! Whose turn it is to install: one update at a time, also between programs.
//!
//! Two locks, so that one is held at every moment. The program that starts an
//! update holds `install.lock` until its copy holds `updater.lock`, and the copy
//! keeps that one until it is done. Nobody takes the second without the first,
//! except that copy.

use std::{
    fs::{File, TryLockError},
    io::ErrorKind,
};

use anyhow::Result;

use super::store;

const FIRST: &str = "install.lock";
const COPY: &str = "updater.lock";

/// An update is being installed, or about to be.
pub fn busy() -> Result<bool> {
    Ok(is_held(FIRST)? || is_held(COPY)?)
}

/// Shared, so that two that look do not see each other.
fn is_held(name: &str) -> Result<bool> {
    let f = match File::open(store::folder()?.join(name)) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    match f.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(e) => Err(e.into()),
    }
}

#[cfg(windows)]
pub use imp::*;

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use super::*;
    use crate::{config, proto::fail};

    fn file(name: &str) -> Result<File> {
        config::private_file(&store::folder()?.join(name), true)
    }

    fn got(f: File, locked: Result<(), TryLockError>) -> Result<Option<File>> {
        match locked {
            Ok(()) => Ok(Some(f)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn take(name: &str) -> Result<Option<File>> {
        let f = file(name)?;
        let locked = f.try_lock();
        got(f, locked)
    }

    /// For whoever starts an update.
    pub fn claim() -> Result<Option<File>> {
        let first = take(FIRST)?;
        Ok(if is_held(COPY)? { None } else { first })
    }

    /// Nobody can start an update while this is held, and nobody does now. Shared,
    /// so it is not taken for an update itself.
    pub fn keep_out() -> Result<Option<File>> {
        let f = file(FIRST)?;
        let locked = f.try_lock_shared();
        let first = got(f, locked)?;
        Ok(if is_held(COPY)? { None } else { first })
    }

    /// For the copy.
    pub fn claim_as_copy() -> Result<Option<File>> {
        take(COPY)
    }

    pub fn copy_has_it() -> Result<bool> {
        is_held(COPY)
    }

    /// Tries for a while, as somebody may just be looking.
    pub async fn patiently(claim: fn() -> Result<Option<File>>, seconds: u32) -> Result<File> {
        for _ in 0..seconds * 10 {
            if let Some(f) = claim()? {
                return Ok(f);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(fail("BUSY", "an update is being installed already"))
    }
}
