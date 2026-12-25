//! Velocity, Velora's desktop (see velocity.md): what its programs share.
//!
//! - `server`: the desktop itself, which `velocity` runs
//! - `client`: for programs that have a window
//! - `wire`, `protocol`: Wayland, which the two speak
//! - `devices`, `picture`, `sys`: the screen, drawing, and the system

pub mod client;
pub mod devices;
pub mod picture;
pub mod protocol;
pub mod server;
pub mod sys;
pub mod terminal;
pub mod wire;
