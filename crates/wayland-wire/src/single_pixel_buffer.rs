//! State machine for `wp_single_pixel_buffer_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until attached-buffer composition wiring is verified E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_SINGLE_PIXEL_BUFFERS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinglePixelBuffer {
    pub r: u32,
    pub g: u32,
    pub b: u32,
    pub a: u32,
}

impl SinglePixelBuffer {
    /// Converts premultiplied 32-bit RGBA channels (`0..=u32::MAX`) to ARGB8888.
    pub fn to_argb8888_u32(self) -> u32 {
        let a = (self.a >> 24) & 0xff;
        let r = (self.r >> 24) & 0xff;
        let g = (self.g >> 24) & 0xff;
        let b = (self.b >> 24) & 0xff;
        (a << 24) | (r << 16) | (g << 8) | b
    }
}

#[derive(Debug, Default)]
pub struct SinglePixelBufferState {
    pub buffers: HashMap<WaylandObjectId, SinglePixelBuffer>,
}

impl SinglePixelBufferState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_u32_rgba_buffer(
        &mut self,
        buffer_id: WaylandObjectId,
        r: u32,
        g: u32,
        b: u32,
        a: u32,
    ) -> Result<()> {
        if self.buffers.contains_key(&buffer_id) {
            return Err(WireError::ProtocolError(format!(
                "duplicate single pixel buffer id {}",
                buffer_id.0
            )));
        }
        if self.buffers.len() >= MAX_SINGLE_PIXEL_BUFFERS {
            return Err(WireError::ProtocolError(
                "wp_single_pixel_buffer_manager_v1 buffer limit exceeded".into(),
            ));
        }
        // Per wp_single_pixel_buffer_manager_v1, color channels are premultiplied by alpha.
        if r > a || g > a || b > a {
            return Err(WireError::ProtocolError(
                "single pixel buffer RGB values must not exceed alpha".into(),
            ));
        }
        self.buffers.insert(buffer_id, SinglePixelBuffer { r, g, b, a });
        Ok(())
    }

    pub fn destroy_buffer(&mut self, buffer_id: WaylandObjectId) -> bool {
        self.buffers.remove(&buffer_id).is_some()
    }

    pub fn get(&self, buffer_id: WaylandObjectId) -> Option<SinglePixelBuffer> {
        self.buffers.get(&buffer_id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_converts_and_destroys_single_pixel_buffer() {
        let mut state = SinglePixelBufferState::new();
        let id = WaylandObjectId(1);
        state
            .create_u32_rgba_buffer(id, 0xff00_0000, 0x8000_0000, 0x0000_0000, 0xff00_0000)
            .unwrap();

        let buffer = state.get(id).unwrap();
        assert_eq!(
            buffer,
            SinglePixelBuffer {
                r: 0xff00_0000,
                g: 0x8000_0000,
                b: 0x0000_0000,
                a: 0xff00_0000,
            }
        );
        assert_eq!(buffer.to_argb8888_u32(), 0xffff_8000);

        assert!(state.destroy_buffer(id));
        assert!(state.get(id).is_none());
        assert!(!state.destroy_buffer(id));
    }

    #[test]
    fn rejects_duplicate_id_and_limit_exceeded() {
        let mut state = SinglePixelBufferState::new();
        let id = WaylandObjectId(1);
        state.create_u32_rgba_buffer(id, 0, 0, 0, 0xff00_0000).unwrap();
        assert!(state.create_u32_rgba_buffer(id, 0, 0, 0, 0xff00_0000).is_err());

        let mut state = SinglePixelBufferState::new();
        for i in 0..MAX_SINGLE_PIXEL_BUFFERS {
            state.create_u32_rgba_buffer(WaylandObjectId(i as u32 + 1), 0, 0, 0, 0xff00_0000).unwrap();
        }
        assert!(state
            .create_u32_rgba_buffer(
                WaylandObjectId(MAX_SINGLE_PIXEL_BUFFERS as u32 + 1),
                0,
                0,
                0,
                0xff00_0000,
            )
            .is_err());
    }

    #[test]
    fn rejects_non_premultiplied_rgba() {
        let mut state = SinglePixelBufferState::new();
        let id = WaylandObjectId(1);
        assert!(state.create_u32_rgba_buffer(id, 0xff00_0000, 0, 0, 0x8000_0000).is_err());
        assert!(state.create_u32_rgba_buffer(id, 0, 0xff00_0000, 0, 0x8000_0000).is_err());
        assert!(state.create_u32_rgba_buffer(id, 0, 0, 0xff00_0000, 0x8000_0000).is_err());
        assert!(state.get(id).is_none());
    }
}
