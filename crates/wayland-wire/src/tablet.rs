//! State machine for `zwp_tablet_manager_v2` (version 1).
//!
//! Remains unadvertised in `core.rs` until evdev tablet device discovery & event delivery are wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_TABLET_SEATS: usize = 64;
pub const MAX_TABLET_TOOLS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabletToolState {
    pub tablet_seat_id: WaylandObjectId,
    pub pressure: u32,
    pub tilt_x_mdeg: i32,
    pub tilt_y_mdeg: i32,
    pub down: bool,
}

#[derive(Debug, Default)]
pub struct TabletManagerState {
    /// Maps `tablet_seat_id -> wl_seat_id`.
    pub tablet_seats: HashMap<WaylandObjectId, WaylandObjectId>,
    /// Maps `tool_id -> TabletToolState`.
    pub tools: HashMap<WaylandObjectId, TabletToolState>,
}

impl TabletManagerState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_tablet_seat(
        &mut self,
        tablet_seat_id: WaylandObjectId,
        seat_id: WaylandObjectId,
    ) -> Result<()> {
        if tablet_seat_id.0 == 0 || seat_id.0 == 0 {
            return Err(WireError::ProtocolError("tablet_v2: zero object id".into()));
        }
        if self.tablet_seats.contains_key(&tablet_seat_id) {
            return Err(WireError::ProtocolError("tablet_v2: duplicate tablet_seat id".into()));
        }
        if self.tablet_seats.len() >= MAX_TABLET_SEATS {
            return Err(WireError::ProtocolError("tablet_v2: seat limit exceeded".into()));
        }
        self.tablet_seats.insert(tablet_seat_id, seat_id);
        Ok(())
    }

    pub fn register_tool(
        &mut self,
        tool_id: WaylandObjectId,
        tablet_seat_id: WaylandObjectId,
    ) -> Result<()> {
        if tool_id.0 == 0 || !self.tablet_seats.contains_key(&tablet_seat_id) {
            return Err(WireError::ProtocolError("tablet_v2: invalid tool or seat".into()));
        }
        if self.tools.contains_key(&tool_id) {
            return Err(WireError::ProtocolError("tablet_v2: duplicate tool id".into()));
        }
        if self.tools.len() >= MAX_TABLET_TOOLS {
            return Err(WireError::ProtocolError("tablet_v2: tool limit exceeded".into()));
        }
        self.tools.insert(
            tool_id,
            TabletToolState {
                tablet_seat_id,
                pressure: 0,
                tilt_x_mdeg: 0,
                tilt_y_mdeg: 0,
                down: false,
            },
        );
        Ok(())
    }

    pub fn update_tool(
        &mut self,
        tool_id: WaylandObjectId,
        pressure: u32,
        tilt_x_mdeg: i32,
        tilt_y_mdeg: i32,
        down: bool,
    ) -> Result<()> {
        if pressure > 65_535 {
            return Err(WireError::ProtocolError("tablet_v2: pressure exceeds 65535".into()));
        }
        let tool = self
            .tools
            .get_mut(&tool_id)
            .ok_or_else(|| WireError::ProtocolError("tablet_v2: unknown tool".into()))?;
        tool.pressure = pressure;
        tool.tilt_x_mdeg = tilt_x_mdeg;
        tool.tilt_y_mdeg = tilt_y_mdeg;
        tool.down = down;
        Ok(())
    }

    pub fn destroy_tablet_seat(&mut self, tablet_seat_id: WaylandObjectId) -> bool {
        self.tools.retain(|_, t| t.tablet_seat_id != tablet_seat_id);
        self.tablet_seats.remove(&tablet_seat_id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tablet_seat_tool_lifecycle_and_validation() {
        let mut s = TabletManagerState::new();
        s.get_tablet_seat(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        s.register_tool(WaylandObjectId(20), WaylandObjectId(1)).unwrap();
        assert!(s.update_tool(WaylandObjectId(20), 65_536, 0, 0, true).is_err());
        s.update_tool(WaylandObjectId(20), 32_768, 1500, -500, true).unwrap();
        assert_eq!(s.tools[&WaylandObjectId(20)].pressure, 32_768);
        assert!(s.destroy_tablet_seat(WaylandObjectId(1)));
        assert!(s.tools.is_empty());
    }
}
