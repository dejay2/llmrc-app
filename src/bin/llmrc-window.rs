//! What the Start menu opens. `llmrc` itself belongs to a terminal, so Windows
//! would show an empty black window next to the real one.

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    let started = std::env::current_exe().and_then(|me| {
        let name = format!("llmrc{}", std::env::consts::EXE_SUFFIX);
        let nothing = std::process::Stdio::null;
        let mut c = std::process::Command::new(me.with_file_name(name));
        c.args(["window", "--alone"])
            .stdin(nothing())
            .stdout(nothing())
            .stderr(nothing());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(
            &mut c,
            windows_sys::Win32::System::Threading::CREATE_NO_WINDOW,
        );
        c.spawn()
    });
    match started {
        Ok(_) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            complain(&format!(
                "llmrc cannot start: {e}. Try installing it again."
            ));
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
#[path = "../popup.rs"]
mod popup;
#[cfg(windows)]
use popup::complain;

#[cfg(not(windows))]
fn complain(what: &str) {
    eprintln!("{what}");
}
