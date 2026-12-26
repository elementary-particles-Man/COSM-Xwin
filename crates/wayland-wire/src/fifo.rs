//! State machine for `wp_fifo_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until presentation-scheduler FIFO barrier wiring is verified E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_FIFO_SURFACES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FifoSurfaceState {
    pub surface_id: WaylandObjectId,
    pub barrier_pending: bool,
}

#[derive(Debug, Default)]
pub struct FifoState {
    pub entries: HashMap<WaylandObjectId, FifoSurfaceState>,
}

impl FifoState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_fifo(&mut self, obj_id: WaylandObjectId, surface_id: WaylandObjectId) -> Result<()> {
        if obj_id.0 == 0 || surface_id.0 == 0 {
            return Err(WireError::ProtocolError("wp_fifo: zero object id".into()));
        }
        if self.entries.contains_key(&obj_id) {
            return Err(WireError::ProtocolError("wp_fifo: duplicate object id".into()));
        }
        if self.entries.values().any(|e| e.surface_id == surface_id) {
            return Err(WireError::ProtocolError("already_exists".into()));
        }
        if self.entries.len() >= MAX_FIFO_SURFACES {
            return Err(WireError::ProtocolError("wp_fifo: limit exceeded".into()));
        }
        self.entries.insert(obj_id, FifoSurfaceState { surface_id, barrier_pending: false });
        Ok(())
    }

    pub fn set_barrier(&mut self, obj_id: WaylandObjectId) -> Result<()> {
        let entry = self
            .entries
            .get_mut(&obj_id)
            .ok_or_else(|| WireError::ProtocolError("wp_fifo: unknown object id".into()))?;
        entry.barrier_pending = true;
        Ok(())
    }

    pub fn clear_barrier(&mut self, surface_id: WaylandObjectId) -> bool {
        if let Some(entry) = self.entries.values_mut().find(|e| e.surface_id == surface_id) {
            let was_pending = entry.barrier_pending;
            entry.barrier_pending = false;
            return was_pending;
        }
        false
    }

    pub fn destroy(&mut self, obj_id: WaylandObjectId) -> bool {
        self.entries.remove(&obj_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.entries.retain(|_, e| e.surface_id != surface_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fifo_barrier_lifecycle_and_errors() {
        let mut s = FifoState::new();
        s.get_fifo(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        assert!(s.get_fifo(WaylandObjectId(2), WaylandObjectId(10)).is_err());
        assert!(!s.clear_barrier(WaylandObjectId(10)));
        s.set_barrier(WaylandObjectId(1)).unwrap();
        assert!(s.clear_barrier(WaylandObjectId(10)));
        assert!(!s.clear_barrier(WaylandObjectId(10)));
        assert!(s.destroy(WaylandObjectId(1)));
    }
}
