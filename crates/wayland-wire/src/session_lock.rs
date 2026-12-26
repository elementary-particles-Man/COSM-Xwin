//! State machine for `ext_session_lock_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until lock-surface presentation and input Authority are wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockStatus {
    Unlocked,
    Locked,
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLock {
    pub lock_id: WaylandObjectId,
    pub status: LockStatus,
    pub lock_surfaces: HashMap<WaylandObjectId, WaylandObjectId>,
}

#[derive(Debug, Default)]
pub struct SessionLockState {
    pub active_lock: Option<SessionLock>,
}

impl SessionLockState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock(&mut self, lock_id: WaylandObjectId) -> Result<()> {
        if lock_id.0 == 0 {
            return Err(WireError::ProtocolError("invalid lock_id: zero".to_string()));
        }
        if let Some(active) = &self.active_lock {
            if active.status != LockStatus::Finished {
                return Err(WireError::ProtocolError("already locked".to_string()));
            }
        }
        self.active_lock = Some(SessionLock {
            lock_id,
            status: LockStatus::Unlocked,
            lock_surfaces: HashMap::new(),
        });
        Ok(())
    }

    pub fn mark_locked(&mut self, lock_id: WaylandObjectId) -> Result<()> {
        let active = self
            .active_lock
            .as_mut()
            .ok_or_else(|| WireError::ProtocolError("no active lock".to_string()))?;
        if active.lock_id != lock_id {
            return Err(WireError::ProtocolError("mark_locked: lock_id mismatch".to_string()));
        }
        if active.status != LockStatus::Unlocked {
            return Err(WireError::ProtocolError(
                "mark_locked: lock is not in Unlocked state".to_string(),
            ));
        }
        active.status = LockStatus::Locked;
        Ok(())
    }

    pub fn get_lock_surface(
        &mut self,
        lock_id: WaylandObjectId,
        lock_surface_id: WaylandObjectId,
        output_id: WaylandObjectId,
    ) -> Result<()> {
        if lock_id.0 == 0 || lock_surface_id.0 == 0 || output_id.0 == 0 {
            return Err(WireError::ProtocolError("get_lock_surface: zero id".to_string()));
        }
        let active = self
            .active_lock
            .as_mut()
            .ok_or_else(|| WireError::ProtocolError("no active lock".to_string()))?;
        if active.lock_id != lock_id {
            return Err(WireError::ProtocolError(
                "get_lock_surface: lock_id mismatch".to_string(),
            ));
        }
        if active.status == LockStatus::Finished {
            return Err(WireError::ProtocolError(
                "get_lock_surface: lock is finished".to_string(),
            ));
        }
        if active.lock_surfaces.contains_key(&lock_surface_id) {
            return Err(WireError::ProtocolError(
                "get_lock_surface: duplicate lock_surface_id".to_string(),
            ));
        }
        if active.lock_surfaces.values().any(|&v| v == output_id) {
            return Err(WireError::ProtocolError("output_already_locked".to_string()));
        }
        active.lock_surfaces.insert(lock_surface_id, output_id);
        Ok(())
    }

    pub fn unlock_and_destroy(&mut self, lock_id: WaylandObjectId) -> Result<()> {
        let active = self
            .active_lock
            .as_mut()
            .ok_or_else(|| WireError::ProtocolError("no active lock".to_string()))?;
        if active.lock_id != lock_id {
            return Err(WireError::ProtocolError(
                "unlock_and_destroy: lock_id mismatch".to_string(),
            ));
        }
        if active.status != LockStatus::Locked {
            return Err(WireError::ProtocolError("invalid_unlock".to_string()));
        }
        active.status = LockStatus::Finished;
        active.lock_surfaces.clear();
        Ok(())
    }

    pub fn is_locked(&self) -> bool {
        matches!(self.active_lock, Some(ref active) if active.status == LockStatus::Locked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_surface_unlock_lifecycle() {
        let mut state = SessionLockState::new();
        assert!(!state.is_locked());

        state.lock(WaylandObjectId(1)).unwrap();
        assert!(!state.is_locked());

        state.mark_locked(WaylandObjectId(1)).unwrap();
        assert!(state.is_locked());

        state
            .get_lock_surface(WaylandObjectId(1), WaylandObjectId(2), WaylandObjectId(3))
            .unwrap();
        assert_eq!(state.active_lock.as_ref().unwrap().lock_surfaces.len(), 1);

        state.unlock_and_destroy(WaylandObjectId(1)).unwrap();
        assert!(!state.is_locked());
        assert_eq!(state.active_lock.as_ref().unwrap().status, LockStatus::Finished);

        state.lock(WaylandObjectId(4)).unwrap();
        assert!(!state.is_locked());
    }

    #[test]
    fn rejects_second_lock_duplicate_output_and_invalid_unlock() {
        let mut state = SessionLockState::new();
        state.lock(WaylandObjectId(1)).unwrap();

        assert!(state.lock(WaylandObjectId(2)).is_err());
        assert!(state.unlock_and_destroy(WaylandObjectId(1)).is_err());

        state.mark_locked(WaylandObjectId(1)).unwrap();
        state
            .get_lock_surface(WaylandObjectId(1), WaylandObjectId(2), WaylandObjectId(3))
            .unwrap();

        assert!(state
            .get_lock_surface(WaylandObjectId(1), WaylandObjectId(2), WaylandObjectId(4))
            .is_err());
        assert!(state
            .get_lock_surface(WaylandObjectId(1), WaylandObjectId(5), WaylandObjectId(3))
            .is_err());
        assert!(state
            .get_lock_surface(WaylandObjectId(99), WaylandObjectId(6), WaylandObjectId(7))
            .is_err());
        assert!(state
            .get_lock_surface(WaylandObjectId(1), WaylandObjectId(0), WaylandObjectId(7))
            .is_err());
    }
}
