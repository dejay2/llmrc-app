//! The guide for AI agents, where Claude Code on this computer finds it.

use std::{fs, io::ErrorKind, path::PathBuf};

use anyhow::{Context, Result, bail};

use crate::config;

pub const GUIDE: &str = include_str!("../SKILL.md");
/// What we wrote there last, to tell it from what its owner wrote.
const WROTE: &str = "skill.json";

fn file() -> Result<PathBuf> {
    let claude = match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) if !d.is_empty() => PathBuf::from(d),
        _ => config::user_home()?.join(".claude"),
    };
    Ok(claude.join("skills").join("llmrc").join("SKILL.md"))
}

fn now() -> Result<Option<Vec<u8>>> {
    let file = file()?;
    match fs::read(&file) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", file.display())),
    }
}

/// Puts the guide of this version there. One that somebody changed stays.
pub fn add() -> Result<()> {
    let file = file()?;
    config::update(WROTE, |wrote: &mut String| {
        match now()? {
            Some(old) if old == GUIDE.as_bytes() || old == wrote.as_bytes() => {}
            // Put there by hand, as the README said before the installer did it.
            Some(_) if wrote.is_empty() => {
                let aside = file.with_file_name("SKILL.old.md");
                if aside.exists() {
                    bail!("{} is not ours, so it stays", file.display());
                }
                fs::rename(&file, aside)?;
            }
            Some(_) => bail!("{} was changed by somebody, so it stays", file.display()),
            None => {}
        }
        fs::create_dir_all(file.parent().context("no folder")?)?;
        fs::write(&file, GUIDE).with_context(|| format!("cannot write {}", file.display()))?;
        *wrote = GUIDE.into();
        Ok(())
    })
}

/// Takes away what `add` put there, unless somebody changed it.
pub fn remove() -> Result<()> {
    let file = file()?;
    config::update(WROTE, |wrote: &mut String| {
        let there = now()?;
        if there.is_some() && (wrote.is_empty() || there.as_deref() != Some(wrote.as_bytes())) {
            // Not ours, or not any more. That is also true next time.
            return Ok(());
        }
        if there.is_some() {
            fs::remove_file(&file).with_context(|| format!("cannot delete {}", file.display()))?;
            // Stays if there is something else in it.
            let _ = fs::remove_dir(file.parent().context("no folder")?);
        }
        wrote.clear();
        Ok(())
    })
}
