//! Seeing and using a Windows computer while it is locked, or while nobody is
//! signed in.
//!
//! Windows shows its lock screen only to programs that run as the system, so a
//! small helper does, if the owner switched that on. Any program of the owner can
//! talk to it. So it must never let one do more than a person who stands at the
//! locked computer could: see `rule`.
//!
//! - `serve` runs from the start of Windows. It waits at a pipe that only the
//!   owner can open, and starts one `show` for each connection.
//! - `show` runs in the session that is on the computer's own screen, as only
//!   that one can see it. It takes the pictures and presses the keys.
//! - `client` is the other end, in the normal llmrc.

#[cfg(windows)]
pub mod client;
#[cfg(windows)]
pub mod facts;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod rule;
#[cfg(windows)]
mod serve;
#[cfg(windows)]
mod setup;
#[cfg(windows)]
mod show;
#[cfg_attr(not(windows), allow(dead_code))]
pub mod wire;

#[cfg(windows)]
pub use setup::{Lockscreen, PART, State, command, state};
