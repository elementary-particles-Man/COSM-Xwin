//! State machine for `zwp_pointer_gestures_v1` (version 3: swipe, pinch, hold).
//!
//! Remains unadvertised in `core.rs` until touchpad/pointer gesture event delivery is wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_GESTURE_OBJECTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureKind {
    Swipe,
    Pinch,
    Hold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GestureBinding {
    pub kind: GestureKind,
    pub pointer_id: WaylandObjectId,
}

#[derive(Debug, Default)]
pub struct PointerGesturesState {
    pub bindings: HashMap<WaylandObjectId, GestureBinding>,
}

impl PointerGesturesState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bind(
        &mut self,
        gesture_id: WaylandObjectId,
        kind: GestureKind,
        pointer_id: WaylandObjectId,
    ) -> Result<()> {
        if pointer_id.0 == 0 {
            return Err(WireError::ProtocolError("pointer_id must not be zero".to_string()));
        }
        if self.bindings.contains_key(&gesture_id) {
            return Err(WireError::ProtocolError(format!(
                "gesture object {gesture_id:?} is already bound"
            )));
        }
        if self.bindings.len() >= MAX_GESTURE_OBJECTS {
            return Err(WireError::ProtocolError(format!(
                "gesture object limit of {MAX_GESTURE_OBJECTS} reached"
            )));
        }
        self.bindings.insert(gesture_id, GestureBinding { kind, pointer_id });
        Ok(())
    }

    pub fn destroy(&mut self, gesture_id: WaylandObjectId) -> bool {
        self.bindings.remove(&gesture_id).is_some()
    }

    pub fn remove_pointer(&mut self, pointer_id: WaylandObjectId) {
        self.bindings.retain(|_, binding| binding.pointer_id != pointer_id);
    }

    pub fn get(&self, gesture_id: WaylandObjectId) -> Option<GestureBinding> {
        self.bindings.get(&gesture_id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_queries_and_destroys_all_gesture_kinds() {
        let mut state = PointerGesturesState::new();
        let pointer = WaylandObjectId(1);

        state.bind(WaylandObjectId(10), GestureKind::Swipe, pointer).unwrap();
        state.bind(WaylandObjectId(11), GestureKind::Pinch, pointer).unwrap();
        state.bind(WaylandObjectId(12), GestureKind::Hold, pointer).unwrap();

        assert_eq!(
            state.get(WaylandObjectId(10)),
            Some(GestureBinding { kind: GestureKind::Swipe, pointer_id: pointer })
        );
        assert_eq!(
            state.get(WaylandObjectId(11)),
            Some(GestureBinding { kind: GestureKind::Pinch, pointer_id: pointer })
        );
        assert_eq!(
            state.get(WaylandObjectId(12)),
            Some(GestureBinding { kind: GestureKind::Hold, pointer_id: pointer })
        );
        assert_eq!(state.get(WaylandObjectId(99)), None);

        assert!(state.destroy(WaylandObjectId(10)));
        assert!(!state.destroy(WaylandObjectId(10)));
        assert_eq!(state.get(WaylandObjectId(10)), None);
        assert!(state.get(WaylandObjectId(11)).is_some());
        assert!(state.get(WaylandObjectId(12)).is_some());
    }

    #[test]
    fn rejects_duplicate_zero_pointer_and_limit() {
        let mut state = PointerGesturesState::new();
        let pointer = WaylandObjectId(1);

        state.bind(WaylandObjectId(1), GestureKind::Swipe, pointer).unwrap();
        assert!(state.bind(WaylandObjectId(1), GestureKind::Pinch, pointer).is_err());
        assert!(state.bind(WaylandObjectId(2), GestureKind::Pinch, WaylandObjectId(0)).is_err());

        for i in 2..=MAX_GESTURE_OBJECTS as u32 {
            state.bind(WaylandObjectId(i), GestureKind::Hold, pointer).unwrap();
        }
        assert_eq!(state.bindings.len(), MAX_GESTURE_OBJECTS);
        assert!(state
            .bind(WaylandObjectId(MAX_GESTURE_OBJECTS as u32 + 1), GestureKind::Swipe, pointer)
            .is_err());
    }

    #[test]
    fn remove_pointer_clears_matching_bindings_only() {
        let mut state = PointerGesturesState::new();
        let pointer_a = WaylandObjectId(1);
        let pointer_b = WaylandObjectId(2);

        state.bind(WaylandObjectId(10), GestureKind::Swipe, pointer_a).unwrap();
        state.bind(WaylandObjectId(11), GestureKind::Pinch, pointer_a).unwrap();
        state.bind(WaylandObjectId(12), GestureKind::Hold, pointer_b).unwrap();

        state.remove_pointer(pointer_a);

        assert_eq!(state.get(WaylandObjectId(10)), None);
        assert_eq!(state.get(WaylandObjectId(11)), None);
        assert_eq!(
            state.get(WaylandObjectId(12)),
            Some(GestureBinding { kind: GestureKind::Hold, pointer_id: pointer_b })
        );
    }
}
