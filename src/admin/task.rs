//! A program that Windows starts by itself, as the system.

use std::path::PathBuf;

use anyhow::{Context, Result};

use super::{Part, escaped, system, wait};

pub fn powershell() -> Result<PathBuf> {
    Ok(system::system32()?.join(r"WindowsPowerShell\v1.0\powershell.exe"))
}

fn tasks(args: &[&str]) -> Result<()> {
    system::run(system::system32()?.join("schtasks.exe"), args)
}

/// Normal users may not be allowed to see the task, so this only means
/// something to an administrator.
pub fn registered(name: &str) -> bool {
    tasks(&["/query", "/tn", name]).is_ok()
}

pub fn stop(name: &str, part: &Part) -> Result<()> {
    if !registered(name) {
        return Ok(());
    }
    // Or it would soon be started again.
    tasks(&["/change", "/tn", name, "/disable"])?;
    // Fails too when it was not running, which is fine.
    let ended = tasks(&["/end", "/tn", name]);
    if part.runs() {
        ended?;
        wait(|| !part.runs())?;
    }
    Ok(())
}

/// Starts with Windows, and every minute in case it has stopped: Windows
/// does not restart a task whose program ended by itself.
fn about(program: &str, what: &str, arguments: &str) -> String {
    let (program, what, arguments) = (escaped(program), escaped(what), escaped(arguments));
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
<RegistrationInfo><Description>{what}</Description></RegistrationInfo>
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
<Actions Context="Author"><Exec><Command>"{program}"</Command><Arguments>{arguments}</Arguments></Exec></Actions>
</Task>
"#
    )
}

pub fn start(name: &str, part: &Part, what: &str, arguments: &str) -> Result<()> {
    let program = part.program()?;
    let program = program.to_str().context("odd folder name")?;
    let text: Vec<u8> = format!("\u{feff}{}", about(program, what, arguments))
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let file = (part.folder)()?.join("task.xml");
    system::put(&file, &text[..], false)?;
    let xml = file.to_str().context("odd folder name")?;
    tasks(&["/create", "/tn", name, "/xml", xml, "/f"])?;
    system::remove_file(&file)?;
    tasks(&["/run", "/tn", name])
}

pub fn forget(name: &str) -> Result<()> {
    if registered(name) {
        tasks(&["/delete", "/tn", name, "/f"])?;
    }
    Ok(())
}
