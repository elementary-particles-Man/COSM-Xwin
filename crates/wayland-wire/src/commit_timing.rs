//! State machine for `wp_commit_timing_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until presentation-scheduler timestamp targeting is wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_COMMIT_TIMERS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitTimerEntry {
    pub surface_id: WaylandObjectId,
    pub target_timestamp_ns: Option<u128>,
}

#[derive(Debug, Default)]
pub struct CommitTimingState {
    pub timers: HashMap<WaylandObjectId, CommitTimerEntry>,
}

impl CommitTimingState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_timer(
        &mut self,
        timer_id: WaylandObjectId,
        surface_id: WaylandObjectId,
    ) -> Result<()> {
        if timer_id.0 == 0 || surface_id.0 == 0 {
            return Err(WireError::ProtocolError("commit_timing: zero object id".into()));
        }
        if self.timers.contains_key(&timer_id) {
            return Err(WireError::ProtocolError("commit_timing: duplicate timer id".into()));
        }
        if self.timers.values().any(|t| t.surface_id == surface_id) {
            return Err(WireError::ProtocolError("commit_timer_exists".into()));
        }
        if self.timers.len() >= MAX_COMMIT_TIMERS {
            return Err(WireError::ProtocolError("commit_timing: limit exceeded".into()));
        }
        self.timers
            .insert(timer_id, CommitTimerEntry { surface_id, target_timestamp_ns: None });
        Ok(())
    }

    pub fn set_timestamp(
        &mut self,
        timer_id: WaylandObjectId,
        tv_sec_hi: u32,
        tv_sec_lo: u32,
        tv_nsec: u32,
    ) -> Result<()> {
        if tv_nsec >= 1_000_000_000 {
            return Err(WireError::ProtocolError("invalid_timestamp: nsec >= 1e9".into()));
        }
        let secs = u128::from((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo));
        let ts_ns = secs
            .checked_mul(1_000_000_000)
            .and_then(|s| s.checked_add(u128::from(tv_nsec)))
            .ok_or_else(|| WireError::ProtocolError("invalid_timestamp: overflow".into()))?;
        let entry = self
            .timers
            .get_mut(&timer_id)
            .ok_or_else(|| WireError::ProtocolError("commit_timing: unknown timer id".into()))?;
        if entry.target_timestamp_ns.is_some() {
            return Err(WireError::ProtocolError("timestamp_exists".into()));
        }
        entry.target_timestamp_ns = Some(ts_ns);
        Ok(())
    }

    pub fn take_timestamp(&mut self, surface_id: WaylandObjectId) -> Option<u128> {
        self.timers.values_mut().find(|t| t.surface_id == surface_id)?.target_timestamp_ns.take()
    }

    pub fn destroy(&mut self, timer_id: WaylandObjectId) -> bool {
        self.timers.remove(&timer_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.timers.retain(|_, t| t.surface_id != surface_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_timing_lifecycle_and_validation() {
        let mut s = CommitTimingState::new();
        s.get_timer(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        assert!(s.get_timer(WaylandObjectId(2), WaylandObjectId(10)).is_err());
        assert!(s.set_timestamp(WaylandObjectId(1), 0, 1, 1_000_000_000).is_err());
        s.set_timestamp(WaylandObjectId(1), 0, 12, 345).unwrap();
        assert!(s.set_timestamp(WaylandObjectId(1), 0, 13, 0).is_err());
        assert_eq!(s.take_timestamp(WaylandObjectId(10)), Some(12_000_000_345));
        assert_eq!(s.take_timestamp(WaylandObjectId(10)), None);
        assert!(s.destroy(WaylandObjectId(1)));
    }
}
