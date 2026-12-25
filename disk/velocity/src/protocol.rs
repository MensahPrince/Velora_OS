//! Wayland's numbers, from the descriptions of its protocols (wayland.xml,
//! xdg-shell.xml, xdg-decoration-unstable-v1.xml): only what's used here.
//! Requests go to the desktop, and events come from it.

/// Every connection begins with this object.
pub const DISPLAY: u32 = 1;

pub mod display {
    pub const SYNC: u16 = 0;
    pub const GET_REGISTRY: u16 = 1;
    pub const ERROR: u16 = 0;
    pub const DELETE_ID: u16 = 1;
    // What can be wrong.
    pub const INVALID_OBJECT: u32 = 0;
    pub const INVALID_METHOD: u32 = 1;
    pub const NO_MEMORY: u32 = 2;
}
pub mod registry {
    pub const BIND: u16 = 0;
    pub const GLOBAL: u16 = 0;
}
pub mod callback {
    pub const DONE: u16 = 0;
}
pub mod compositor {
    pub const NAME: &str = "wl_compositor";
    pub const VERSION: u32 = 4;
    pub const CREATE_SURFACE: u16 = 0;
    pub const CREATE_REGION: u16 = 1;
}
pub mod shm {
    pub const NAME: &str = "wl_shm";
    pub const CREATE_POOL: u16 = 0;
    pub const FORMAT: u16 = 0;
    /// With transparency, and without.
    pub const ARGB: u32 = 0;
    pub const XRGB: u32 = 1;
    pub const INVALID_FORMAT: u32 = 0;
    pub const INVALID_STRIDE: u32 = 1;
    pub const INVALID_FD: u32 = 2;
}
pub mod pool {
    pub const CREATE_BUFFER: u16 = 0;
    pub const DESTROY: u16 = 1;
    pub const RESIZE: u16 = 2;
}
pub mod buffer {
    pub const DESTROY: u16 = 0;
    pub const RELEASE: u16 = 0;
}
pub mod surface {
    pub const DESTROY: u16 = 0;
    pub const ATTACH: u16 = 1;
    pub const DAMAGE: u16 = 2;
    pub const FRAME: u16 = 3;
    pub const SET_OPAQUE_REGION: u16 = 4;
    pub const SET_INPUT_REGION: u16 = 5;
    pub const COMMIT: u16 = 6;
    pub const SET_BUFFER_TRANSFORM: u16 = 7;
    pub const SET_BUFFER_SCALE: u16 = 8;
    pub const DAMAGE_BUFFER: u16 = 9;
    pub const ENTER: u16 = 0;
    pub const INVALID_SCALE: u32 = 0;
}
pub mod subcompositor {
    pub const NAME: &str = "wl_subcompositor";
    pub const DESTROY: u16 = 0;
    pub const GET_SUBSURFACE: u16 = 1;
    pub const BAD_SURFACE: u32 = 0;
    pub const BAD_PARENT: u32 = 1;
}
pub mod subsurface {
    pub const DESTROY: u16 = 0;
    pub const SET_POSITION: u16 = 1;
    pub const PLACE_ABOVE: u16 = 2;
    pub const PLACE_BELOW: u16 = 3;
    pub const SET_SYNC: u16 = 4;
    pub const SET_DESYNC: u16 = 5;
    pub const BAD_SURFACE: u32 = 0;
}
pub mod region {
    pub const DESTROY: u16 = 0;
    pub const ADD: u16 = 1;
    pub const SUBTRACT: u16 = 2;
}
pub mod seat {
    pub const NAME: &str = "wl_seat";
    pub const VERSION: u32 = 5;
    pub const GET_POINTER: u16 = 0;
    pub const GET_KEYBOARD: u16 = 1;
    pub const GET_TOUCH: u16 = 2;
    pub const RELEASE: u16 = 3;
    pub const CAPABILITIES: u16 = 0;
    pub const CALLED: u16 = 1;
    /// A pointer and a keyboard.
    pub const HAS: u32 = 1 | 2;
}
pub mod pointer {
    pub const SET_CURSOR: u16 = 0;
    pub const RELEASE: u16 = 1;
    pub const ENTER: u16 = 0;
    pub const LEAVE: u16 = 1;
    pub const MOTION: u16 = 2;
    pub const BUTTON: u16 = 3;
    pub const AXIS: u16 = 4;
    pub const FRAME: u16 = 5;
    pub const AXIS_SOURCE: u16 = 6;
    pub const AXIS_DISCRETE: u16 = 8;
}
pub mod keyboard {
    pub const RELEASE: u16 = 0;
    pub const KEYMAP: u16 = 0;
    pub const ENTER: u16 = 1;
    pub const LEAVE: u16 = 2;
    pub const KEY: u16 = 3;
    pub const MODIFIERS: u16 = 4;
    pub const REPEAT_INFO: u16 = 5;
}
/// Copying and pasting.
pub mod data_device_manager {
    pub const NAME: &str = "wl_data_device_manager";
    pub const VERSION: u32 = 3;
    pub const CREATE_DATA_SOURCE: u16 = 0;
    pub const GET_DATA_DEVICE: u16 = 1;
}
pub mod data_source {
    pub const OFFER: u16 = 0;
    pub const DESTROY: u16 = 1;
    pub const SET_ACTIONS: u16 = 2;
    pub const SEND: u16 = 1;
    pub const CANCELLED: u16 = 2;
}
pub mod data_device {
    pub const START_DRAG: u16 = 0;
    pub const SET_SELECTION: u16 = 1;
    pub const RELEASE: u16 = 2;
    pub const DATA_OFFER: u16 = 0;
    pub const SELECTION: u16 = 5;
}
pub mod data_offer {
    pub const ACCEPT: u16 = 0;
    pub const RECEIVE: u16 = 1;
    pub const DESTROY: u16 = 2;
    pub const FINISH: u16 = 3;
    pub const SET_ACTIONS: u16 = 4;
    pub const OFFER: u16 = 0;
    /// What plain text is called, from the best name on. All of it is UTF-8.
    pub const TEXTS: [&str; 5] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "TEXT", "STRING"];
}
pub mod output {
    pub const NAME: &str = "wl_output";
    pub const VERSION: u32 = 3;
    pub const RELEASE: u16 = 0;
    pub const GEOMETRY: u16 = 0;
    pub const MODE: u16 = 1;
    pub const DONE: u16 = 2;
    pub const SCALE: u16 = 3;
}
pub mod wm_base {
    pub const NAME: &str = "xdg_wm_base";
    pub const VERSION: u32 = 3;
    pub const DESTROY: u16 = 0;
    pub const CREATE_POSITIONER: u16 = 1;
    pub const GET_XDG_SURFACE: u16 = 2;
    pub const PONG: u16 = 3;
    pub const PING: u16 = 0;
    pub const ROLE: u32 = 0;
    pub const DEFUNCT_SURFACES: u32 = 1;
    pub const INVALID_POPUP_PARENT: u32 = 3;
    pub const INVALID_SURFACE_STATE: u32 = 4;
    pub const INVALID_POSITIONER: u32 = 5;
}
pub mod positioner {
    pub const DESTROY: u16 = 0;
    pub const SET_SIZE: u16 = 1;
    pub const SET_ANCHOR_RECT: u16 = 2;
    pub const SET_ANCHOR: u16 = 3;
    pub const SET_GRAVITY: u16 = 4;
    pub const SET_ADJUSTMENT: u16 = 5;
    pub const SET_OFFSET: u16 = 6;
    pub const SET_REACTIVE: u16 = 7;
    pub const SET_PARENT_SIZE: u16 = 8;
    pub const SET_PARENT_CONFIGURE: u16 = 9;
    pub const LAST_SIDE: u32 = 8;
    pub const INVALID_INPUT: u32 = 0;
}
pub mod xdg_surface {
    pub const DESTROY: u16 = 0;
    pub const GET_TOPLEVEL: u16 = 1;
    pub const GET_POPUP: u16 = 2;
    pub const SET_WINDOW_GEOMETRY: u16 = 3;
    pub const ACK_CONFIGURE: u16 = 4;
    pub const CONFIGURE: u16 = 0;
    pub const NOT_CONSTRUCTED: u32 = 1;
    pub const ALREADY_CONSTRUCTED: u32 = 2;
    pub const UNCONFIGURED_BUFFER: u32 = 3;
    pub const INVALID_SERIAL: u32 = 4;
    pub const INVALID_SIZE: u32 = 5;
}
pub mod toplevel {
    pub const DESTROY: u16 = 0;
    pub const SET_PARENT: u16 = 1;
    pub const SET_TITLE: u16 = 2;
    pub const SET_APP_ID: u16 = 3;
    pub const SHOW_WINDOW_MENU: u16 = 4;
    pub const MOVE: u16 = 5;
    pub const RESIZE: u16 = 6;
    pub const SET_MAX_SIZE: u16 = 7;
    pub const SET_MIN_SIZE: u16 = 8;
    pub const SET_MAXIMIZED: u16 = 9;
    pub const UNSET_MAXIMIZED: u16 = 10;
    pub const SET_FULLSCREEN: u16 = 11;
    pub const UNSET_FULLSCREEN: u16 = 12;
    pub const SET_MINIMIZED: u16 = 13;
    pub const CONFIGURE: u16 = 0;
    pub const CLOSE: u16 = 1;
    // States.
    pub const MAXIMIZED: u32 = 1;
    pub const FULLSCREEN: u32 = 2;
    pub const RESIZING: u32 = 3;
    pub const ACTIVATED: u32 = 4;
    /// An edge that isn't one to resize by; and one of the bad sizes.
    pub const INVALID_RESIZE_EDGE: u32 = 0;
    pub const BAD_SIZE: u32 = 2;
}
pub mod popup {
    pub const DESTROY: u16 = 0;
    pub const GRAB: u16 = 1;
    pub const REPOSITION: u16 = 2;
    pub const CONFIGURE: u16 = 0;
    pub const DONE: u16 = 1;
    pub const REPOSITIONED: u16 = 2;
    pub const INVALID_GRAB: u32 = 0;
}
pub mod decoration_manager {
    pub const NAME: &str = "zxdg_decoration_manager_v1";
    pub const DESTROY: u16 = 0;
    pub const GET_TOPLEVEL_DECORATION: u16 = 1;
}
pub mod decoration {
    pub const DESTROY: u16 = 0;
    pub const SET_MODE: u16 = 1;
    pub const UNSET_MODE: u16 = 2;
    pub const CONFIGURE: u16 = 0;
    /// The desktop draws the frame.
    pub const SERVER_SIDE: u32 = 2;
    pub const ALREADY_CONSTRUCTED: u32 = 1;
}
