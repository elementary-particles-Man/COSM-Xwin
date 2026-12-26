//! State machine for `zwp_keyboard_shortcuts_inhibit_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until focus/Authority activation wiring is verified E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_SHORTCUT_INHIBITORS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutInhibitor {
    pub surface_id: WaylandObjectId,
    pub seat_id: WaylandObjectId,
    pub active: bool,
}

#[derive(Debug, Default)]
pub struct KeyboardShortcutsInhibitState {
    pub inhibitors: HashMap<WaylandObjectId, ShortcutInhibitor>,
}

impl KeyboardShortcutsInhibitState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inhibit_shortcuts(
        &mut self,
        inhibitor_id: WaylandObjectId,
        surface_id: WaylandObjectId,
        seat_id: WaylandObjectId,
    ) -> Result<()> {
        if surface_id.0 == 0 {
            return Err(WireError::ProtocolError("surface_id must not be zero".to_string()));
        }
        if seat_id.0 == 0 {
            return Err(WireError::ProtocolError("seat_id must not be zero".to_string()));
        }
        if self.inhibitors.contains_key(&inhibitor_id) {
            return Err(WireError::ProtocolError("inhibitor_id already exists".to_string()));
        }
        if self.inhibitors.len() >= MAX_SHORTCUT_INHIBITORS {
            return Err(WireError::ProtocolError("too many shortcut inhibitors".to_string()));
        }
        if self
            .inhibitors
            .values()
            .any(|inhibitor| inhibitor.surface_id == surface_id && inhibitor.seat_id == seat_id)
        {
            return Err(WireError::ProtocolError("surface/seat pair already inhibited".to_string()));
        }

        self.inhibitors.insert(inhibitor_id, ShortcutInhibitor { surface_id, seat_id, active: false });
        Ok(())
    }

    pub fn set_active(&mut self, inhibitor_id: WaylandObjectId, active: bool) -> bool {
        match self.inhibitors.get_mut(&inhibitor_id) {
            Some(inhibitor) => {
                inhibitor.active = active;
                true
            }
            None => false,
        }
    }

    pub fn destroy(&mut self, inhibitor_id: WaylandObjectId) -> bool {
        self.inhibitors.remove(&inhibitor_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.inhibitors.retain(|_, inhibitor| inhibitor.surface_id != surface_id);
    }

    pub fn remove_seat(&mut self, seat_id: WaylandObjectId) {
        self.inhibitors.retain(|_, inhibitor| inhibitor.seat_id != seat_id);
    }

    pub fn is_inhibited(&self, surface_id: WaylandObjectId, seat_id: WaylandObjectId) -> bool {
        self.inhibitors.values().any(|inhibitor| {
            inhibitor.active && inhibitor.surface_id == surface_id && inhibitor.seat_id == seat_id
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u32) -> WaylandObjectId {
        WaylandObjectId(value)
    }

    #[test]
    fn inhibit_activate_query_and_destroy() {
        let mut state = KeyboardShortcutsInhibitState::new();
        let inhibitor = id(1);
        let surface = id(2);
        let seat = id(3);

        state.inhibit_shortcuts(inhibitor, surface, seat).expect("inhibit should succeed");

        assert!(!state.is_inhibited(surface, seat));
        assert!(state.set_active(inhibitor, true));
        assert!(state.is_inhibited(surface, seat));
        assert!(!state.is_inhibited(surface, id(99)));
        assert!(!state.is_inhibited(id(99), seat));

        assert!(state.set_active(inhibitor, false));
        assert!(!state.is_inhibited(surface, seat));

        assert!(state.set_active(inhibitor, true));
        assert!(state.destroy(inhibitor));
        assert!(!state.is_inhibited(surface, seat));
        assert!(!state.destroy(inhibitor));
        assert!(!state.set_active(inhibitor, true));
    }

    #[test]
    fn rejects_duplicate_pair_zero_ids_and_limit() {
        let mut state = KeyboardShortcutsInhibitState::new();

        assert!(state.inhibit_shortcuts(id(1), id(0), id(3)).is_err());
        assert!(state.inhibit_shortcuts(id(1), id(2), id(0)).is_err());

        state.inhibit_shortcuts(id(1), id(2), id(3)).expect("first inhibit should succeed");
        assert!(state.inhibit_shortcuts(id(1), id(4), id(5)).is_err());
        assert!(state.inhibit_shortcuts(id(2), id(2), id(3)).is_err());

        let mut limited = KeyboardShortcutsInhibitState::new();
        for i in 0..MAX_SHORTCUT_INHIBITORS {
            limited
                .inhibit_shortcuts(id(100 + i as u32), id(1000 + i as u32), id(2000 + i as u32))
                .expect("inhibit within limit should succeed");
        }
        assert!(limited.inhibit_shortcuts(id(9999), id(9998), id(9997)).is_err());
    }

    #[test]
    fn remove_surface_and_seat_clean_up() {
        let mut state = KeyboardShortcutsInhibitState::new();

        state.inhibit_shortcuts(id(1), id(10), id(20)).expect("inhibit 1 should succeed");
        state.inhibit_shortcuts(id(2), id(10), id(21)).expect("inhibit 2 should succeed");
        state.inhibit_shortcuts(id(3), id(11), id(20)).expect("inhibit 3 should succeed");

        state.set_active(id(1), true);
        state.set_active(id(2), true);
        state.set_active(id(3), true);

        state.remove_surface(id(10));
        assert!(!state.is_inhibited(id(10), id(20)));
        assert!(!state.is_inhibited(id(10), id(21)));
        assert!(state.is_inhibited(id(11), id(20)));
        assert_eq!(state.inhibitors.len(), 1);

        state.remove_seat(id(20));
        assert!(!state.is_inhibited(id(11), id(20)));
        assert!(state.inhibitors.is_empty());
    }
}
