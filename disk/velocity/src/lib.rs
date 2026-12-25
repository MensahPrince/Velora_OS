//! Velocity, Velora's desktop (see velocity.md): what its programs share.
//!
//! - `server`: the desktop itself, which `velocity` runs
//! - `client`: for programs that have a window
//! - `wire`, `protocol`: Wayland, which the two speak
//! - `parts`, `field`, `style`, `font`, `icon`: what windows are made of, and
//!   how it looks (see design.md)
//! - `text`, `chooser`: a text of many lines, and the window in which one says
//!   which file it's from
//! - `apps`: programs from elsewhere (see apps.md)
//! - `programs`, `settings`, `clock`: what can be started, what can be chosen,
//!   and the time
//! - `files`, `search`, `pins`: what the file manager does to files, how it
//!   finds them, and the folders at its side
//! - `monitor`: how busy this PC is, and how full its battery
//! - `devices`, `picture`, `sys`: the screen, drawing, and the system

pub mod apps;
pub mod chooser;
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
pub mod pins;
pub mod programs;
pub mod protocol;
pub mod search;
pub mod server;
pub mod settings;
pub mod style;
pub mod sys;
pub mod terminal;
pub mod text;
pub mod wire;
