use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

/// Valid `wp_cursor_shape_device_v1.shape` enum values for protocol v1 (`default`=1..=`nesw_resize`=35).
pub const MAX_CURSOR_SHAPE_V1: u32 = 35;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShapeDeviceState {
    pub pointer_id: WaylandObjectId,
    pub last_serial: Option<u32>,
    pub current_shape: u32,
}

#[derive(Debug, Default)]
pub struct CursorShapeState {
    pub devices: HashMap<WaylandObjectId, CursorShapeDeviceState>,
}

impl CursorShapeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_pointer_device(
        &mut self,
        device_id: WaylandObjectId,
        pointer_id: WaylandObjectId,
    ) {
        self.devices.insert(
            device_id,
            CursorShapeDeviceState { pointer_id, last_serial: None, current_shape: 1 },
        );
    }

    pub fn set_shape(
        &mut self,
        device_id: WaylandObjectId,
        serial: u32,
        shape: u32,
    ) -> Result<()> {
        if shape == 0 || shape > MAX_CURSOR_SHAPE_V1 {
            return Err(WireError::ProtocolError(format!(
                "invalid wp_cursor_shape_device_v1 shape value: {shape}"
            )));
        }
        let device =
            self.devices.get_mut(&device_id).ok_or(WireError::InvalidObjectId(device_id.0))?;
        device.last_serial = Some(serial);
        device.current_shape = shape;
        Ok(())
    }

    pub fn destroy_device(&mut self, device_id: WaylandObjectId) -> Result<()> {
        self.devices.remove(&device_id).ok_or(WireError::InvalidObjectId(device_id.0))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_shape_validates_enum_and_lifecycle() {
        let mut state = CursorShapeState::new();
        let dev = WaylandObjectId(40);
        let ptr = WaylandObjectId(12);
        state.create_pointer_device(dev, ptr);
        state.set_shape(dev, 99, 9).unwrap();
        assert_eq!(state.devices[&dev].current_shape, 9);
        assert_eq!(state.devices[&dev].last_serial, Some(99));
        assert!(state.set_shape(dev, 100, 0).is_err());
        assert!(state.set_shape(dev, 100, MAX_CURSOR_SHAPE_V1 + 1).is_err());
        state.destroy_device(dev).unwrap();
        assert!(state.destroy_device(dev).is_err());
    }
}
