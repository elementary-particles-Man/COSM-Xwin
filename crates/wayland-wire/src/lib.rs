pub mod accel;
pub mod alpha_modifier;
pub mod args;
pub mod client;
pub mod codec;
pub mod color_management;
pub mod commit_timing;
pub mod content_type;
pub mod core;
pub mod cursor_shape;
pub mod data_device;
pub mod fd;
pub mod fifo;
pub mod foreign_toplevel;
pub mod fractional_scale;
pub mod generated;
pub mod idle_inhibit;
pub mod image_copy_capture;
pub mod ime_backend;
pub mod input;
pub mod input_method;
pub mod keyboard_shortcuts_inhibit;
pub mod layer_shell;
pub mod linux_dmabuf;
pub mod output;
pub mod output_management;
pub mod pixel_ops;
pub mod pointer_constraints;
pub mod pointer_gestures;
pub mod presentation;
pub mod primary_selection;
pub mod protocol;
pub mod registry;
pub mod relative_pointer;
pub mod screencopy;
pub mod server;
pub mod session_lock;
pub mod shm;
pub mod signature;
pub mod single_pixel_buffer;
pub mod subsurface;
pub mod surface;
pub mod tablet;
pub mod tearing_control;
pub mod text_input;
pub mod viewport;
pub mod xdg_activation;
pub mod xdg_decoration;
pub mod xdg_output;
pub mod xdg_shell;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use args::{FakeFd, WireArg};
pub use fd::WireOwnedFd;

#[derive(Debug, Error)]
pub enum WireError {
    #[error("Incomplete message (need more bytes)")]
    Incomplete,
    #[error("Invalid message size: {0}")]
    InvalidSize(u32),
    #[error("Invalid object ID: {0}")]
    InvalidObjectId(u32),
    #[error("Protocol error: {0}")]
    ProtocolError(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Connection closed")]
    ConnectionClosed,
}

pub type Result<T> = std::result::Result<T, WireError>;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub struct WaylandObjectId(pub u32);

impl WaylandObjectId {
    pub const DISPLAY: Self = WaylandObjectId(1);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WaylandOpcode(pub u16);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandHeader {
    pub object_id: WaylandObjectId,
    pub size: u16,
    pub opcode: WaylandOpcode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandMessage {
    pub header: WaylandHeader,
    pub payload: Vec<u8>,
}

impl WaylandMessage {
    pub fn new(object_id: WaylandObjectId, opcode: WaylandOpcode, payload: Vec<u8>) -> Self {
        let size = (payload.len() + 8) as u16;
        Self { header: WaylandHeader { object_id, size, opcode }, payload }
    }
}
