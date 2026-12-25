//! Velocity, Velora's desktop (see velocity.md): what its programs share.
//!
//! - `server`: the desktop itself, which `velocity` runs
//! - `client`: for programs that have a window
//! - `wire`, `protocol`: Wayland, which the two speak
//! - `parts`, `field`, `style`, `font`, `icon`: what windows are made of, and
//!   how it looks (see design.md)
//! - `programs`, `settings`, `clock`: what can be started, what can be chosen,
//!   and the time
//! - `files`: what the file manager does to files
//! - `monitor`: how busy this PC is, and how full its battery
//! - `devices`, `picture`, `sys`: the screen, drawing, and the system

pub mod client;
pub mod clock;
pub mod devices;
pub mod field;
pub mod files;
pub mod font;
pub mod icon;
pub mod monitor;
pub mod parts;
pub mod picture;
pub mod programs;
pub mod protocol;
pub mod server;
pub mod settings;
pub mod style;
pub mod sys;
pub mod terminal;
pub mod wire;
