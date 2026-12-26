//! State machine for `zwlr_foreign_toplevel_manager_v1` (version 3).
//!
//! Remains unadvertised in `core.rs` until `xdg_toplevel` lifecycle & Authority are wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_FOREIGN_TOPLEVELS: usize = 512;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForeignToplevelInfo {
    pub title: String,
    pub app_id: String,
    pub maximized: bool,
    pub minimized: bool,
    pub activated: bool,
    pub fullscreen: bool,
}

#[derive(Debug, Default)]
pub struct ForeignToplevelState {
    pub handles: HashMap<WaylandObjectId, ForeignToplevelInfo>,
}

impl ForeignToplevelState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_toplevel(&mut self, handle_id: WaylandObjectId) -> Result<()> {
        if handle_id.0 == 0 {
            return Err(WireError::ProtocolError("foreign_toplevel: zero handle id".into()));
        }
        if self.handles.contains_key(&handle_id) {
            return Err(WireError::ProtocolError("foreign_toplevel: duplicate handle id".into()));
        }
        if self.handles.len() >= MAX_FOREIGN_TOPLEVELS {
            return Err(WireError::ProtocolError("foreign_toplevel: limit exceeded".into()));
        }
        self.handles.insert(handle_id, ForeignToplevelInfo::default());
        Ok(())
    }

    pub fn update_metadata(
        &mut self,
        handle_id: WaylandObjectId,
        title: String,
        app_id: String,
    ) -> Result<()> {
        let info = self
            .handles
            .get_mut(&handle_id)
            .ok_or_else(|| WireError::ProtocolError("foreign_toplevel: unknown handle".into()))?;
        info.title = title;
        info.app_id = app_id;
        Ok(())
    }

    pub fn set_state(
        &mut self,
        handle_id: WaylandObjectId,
        maximized: bool,
        minimized: bool,
        activated: bool,
        fullscreen: bool,
    ) -> Result<()> {
        let info = self
            .handles
            .get_mut(&handle_id)
            .ok_or_else(|| WireError::ProtocolError("foreign_toplevel: unknown handle".into()))?;
        info.maximized = maximized;
        info.minimized = minimized;
        info.activated = activated;
        info.fullscreen = fullscreen;
        Ok(())
    }

    pub fn remove_toplevel(&mut self, handle_id: WaylandObjectId) -> bool {
        self.handles.remove(&handle_id).is_some()
    }

    pub fn get(&self, handle_id: WaylandObjectId) -> Option<&ForeignToplevelInfo> {
        self.handles.get(&handle_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_toplevel_lifecycle_and_state() {
        let mut s = ForeignToplevelState::new();
        assert!(s.add_toplevel(WaylandObjectId(0)).is_err());
        s.add_toplevel(WaylandObjectId(1)).unwrap();
        assert!(s.add_toplevel(WaylandObjectId(1)).is_err());
        s.update_metadata(WaylandObjectId(1), "Editor".into(), "org.cosm.editor".into()).unwrap();
        s.set_state(WaylandObjectId(1), true, false, true, false).unwrap();
        let info = s.get(WaylandObjectId(1)).unwrap();
        assert_eq!(info.title, "Editor");
        assert!(info.maximized && info.activated && !info.minimized && !info.fullscreen);
        assert!(s.remove_toplevel(WaylandObjectId(1)));
        assert!(!s.remove_toplevel(WaylandObjectId(1)));
    }
}
