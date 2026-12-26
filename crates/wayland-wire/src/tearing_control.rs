//! State machine for `wp_tearing_control_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until DRM/KMS async flip wiring is verified E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_TEARING_CONTROLS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum PresentationHint {
    Vsync = 0,
    Async = 1,
}

impl PresentationHint {
    pub fn from_raw(v: u32) -> Result<Self> {
        match v {
            0 => Ok(Self::Vsync),
            1 => Ok(Self::Async),
            _ => Err(WireError::ProtocolError(format!("invalid presentation_hint: {v}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TearingControlEntry {
    pub surface_id: WaylandObjectId,
    pub hint: PresentationHint,
}

#[derive(Debug, Default)]
pub struct TearingControlState {
    pub entries: HashMap<WaylandObjectId, TearingControlEntry>,
}

impl TearingControlState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_tearing_control(
        &mut self,
        obj_id: WaylandObjectId,
        surface_id: WaylandObjectId,
    ) -> Result<()> {
        if obj_id.0 == 0 || surface_id.0 == 0 {
            return Err(WireError::ProtocolError("tearing_control: zero object id".into()));
        }
        if self.entries.contains_key(&obj_id) {
            return Err(WireError::ProtocolError("tearing_control: duplicate object id".into()));
        }
        if self.entries.values().any(|e| e.surface_id == surface_id) {
            return Err(WireError::ProtocolError("tearing_control_exists".into()));
        }
        if self.entries.len() >= MAX_TEARING_CONTROLS {
            return Err(WireError::ProtocolError("tearing_control: limit exceeded".into()));
        }
        self.entries
            .insert(obj_id, TearingControlEntry { surface_id, hint: PresentationHint::Vsync });
        Ok(())
    }

    pub fn set_presentation_hint(&mut self, obj_id: WaylandObjectId, raw_hint: u32) -> Result<()> {
        let hint = PresentationHint::from_raw(raw_hint)?;
        let entry = self
            .entries
            .get_mut(&obj_id)
            .ok_or_else(|| WireError::ProtocolError("tearing_control: unknown object id".into()))?;
        entry.hint = hint;
        Ok(())
    }

    pub fn destroy(&mut self, obj_id: WaylandObjectId) -> bool {
        self.entries.remove(&obj_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.entries.retain(|_, e| e.surface_id != surface_id);
    }

    pub fn hint_for_surface(&self, surface_id: WaylandObjectId) -> Option<PresentationHint> {
        self.entries.values().find(|e| e.surface_id == surface_id).map(|e| e.hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_and_hint_validation() {
        let mut s = TearingControlState::new();
        s.get_tearing_control(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        assert_eq!(s.hint_for_surface(WaylandObjectId(10)), Some(PresentationHint::Vsync));
        s.set_presentation_hint(WaylandObjectId(1), 1).unwrap();
        assert_eq!(s.hint_for_surface(WaylandObjectId(10)), Some(PresentationHint::Async));
        assert!(s.set_presentation_hint(WaylandObjectId(1), 2).is_err());
        assert!(s.get_tearing_control(WaylandObjectId(2), WaylandObjectId(10)).is_err());
        assert!(s.destroy(WaylandObjectId(1)));
        assert_eq!(s.hint_for_surface(WaylandObjectId(10)), None);
    }
}
