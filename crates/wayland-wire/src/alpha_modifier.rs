//! State machine for `wp_alpha_modifier_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until compositor alpha-multiplier composition is wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_ALPHA_MODIFIERS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlphaModifierSurface {
    pub surface_id: WaylandObjectId,
    pub multiplier: u32,
}

impl AlphaModifierSurface {
    pub fn scale_alpha_u8(self, alpha: u8) -> u8 {
        ((u64::from(alpha) * u64::from(self.multiplier) + (u64::from(u32::MAX) / 2))
            / u64::from(u32::MAX)) as u8
    }
}

#[derive(Debug, Default)]
pub struct AlphaModifierState {
    pub surfaces: HashMap<WaylandObjectId, AlphaModifierSurface>,
}

impl AlphaModifierState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_surface(
        &mut self,
        modifier_id: WaylandObjectId,
        surface_id: WaylandObjectId,
    ) -> Result<()> {
        if surface_id.0 == 0 {
            return Err(WireError::ProtocolError(
                "wp_alpha_modifier_v1.get_surface: surface_id must not be zero".to_string(),
            ));
        }
        if self.surfaces.contains_key(&modifier_id) {
            return Err(WireError::ProtocolError(
                "wp_alpha_modifier_v1.get_surface: modifier_id already constructed".to_string(),
            ));
        }
        if self.surfaces.values().any(|surface| surface.surface_id == surface_id) {
            return Err(WireError::ProtocolError(
                "wp_alpha_modifier_v1.get_surface: surface_id already constructed".to_string(),
            ));
        }
        if self.surfaces.len() >= MAX_ALPHA_MODIFIERS {
            return Err(WireError::ProtocolError(
                "wp_alpha_modifier_v1.get_surface: too many alpha modifiers".to_string(),
            ));
        }
        self.surfaces
            .insert(modifier_id, AlphaModifierSurface { surface_id, multiplier: u32::MAX });
        Ok(())
    }

    pub fn set_multiplier(&mut self, modifier_id: WaylandObjectId, multiplier: u32) -> Result<()> {
        match self.surfaces.get_mut(&modifier_id) {
            Some(surface) => {
                surface.multiplier = multiplier;
                Ok(())
            }
            None => Err(WireError::ProtocolError(
                "wp_alpha_modifier_v1.set_multiplier: unknown modifier_id".to_string(),
            )),
        }
    }

    pub fn destroy(&mut self, modifier_id: WaylandObjectId) -> bool {
        self.surfaces.remove(&modifier_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.surfaces.retain(|_, surface| surface.surface_id != surface_id);
    }

    pub fn multiplier_for_surface(&self, surface_id: WaylandObjectId) -> Option<u32> {
        self.surfaces
            .values()
            .find(|surface| surface.surface_id == surface_id)
            .map(|surface| surface.multiplier)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_set_scale_and_destroy() {
        let mut state = AlphaModifierState::new();
        let modifier_id = WaylandObjectId(1);
        let surface_id = WaylandObjectId(2);

        state.get_surface(modifier_id, surface_id).unwrap();
        assert_eq!(state.multiplier_for_surface(surface_id), Some(u32::MAX));

        state.set_multiplier(modifier_id, u32::MAX / 2).unwrap();
        assert_eq!(state.multiplier_for_surface(surface_id), Some(u32::MAX / 2));

        let surface = state.surfaces[&modifier_id];
        assert_eq!(surface.scale_alpha_u8(200), 100);

        assert!(state.destroy(modifier_id));
        assert_eq!(state.multiplier_for_surface(surface_id), None);
        assert!(!state.destroy(modifier_id));
    }

    #[test]
    fn rejects_duplicate_surface_zero_id_and_limit() {
        let mut state = AlphaModifierState::new();
        let modifier_id = WaylandObjectId(1);
        let surface_id = WaylandObjectId(2);

        assert!(state.get_surface(modifier_id, WaylandObjectId(0)).is_err());
        state.get_surface(modifier_id, surface_id).unwrap();
        assert!(state.get_surface(WaylandObjectId(3), surface_id).is_err());
        assert!(state.get_surface(modifier_id, WaylandObjectId(4)).is_err());

        let mut limited = AlphaModifierState::new();
        for i in 0..MAX_ALPHA_MODIFIERS {
            limited
                .get_surface(WaylandObjectId(i as u32 + 1), WaylandObjectId(1000 + i as u32))
                .unwrap();
        }
        assert!(limited
            .get_surface(
                WaylandObjectId(MAX_ALPHA_MODIFIERS as u32 + 1),
                WaylandObjectId(2000),
            )
            .is_err());
    }

    #[test]
    fn remove_surface_clears_entry() {
        let mut state = AlphaModifierState::new();
        let modifier_id = WaylandObjectId(1);
        let surface_id = WaylandObjectId(2);

        state.get_surface(modifier_id, surface_id).unwrap();
        state.remove_surface(surface_id);
        assert_eq!(state.multiplier_for_surface(surface_id), None);
        assert!(!state.destroy(modifier_id));
    }
}
