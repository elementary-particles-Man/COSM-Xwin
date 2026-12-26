//! State machine for `wp_content_type_manager_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until display/output hint forwarding is wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_CONTENT_TYPE_SURFACES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ContentType {
    None = 0,
    Photo = 1,
    Video = 2,
    Game = 3,
}

impl ContentType {
    pub fn from_raw(v: u32) -> Result<Self> {
        match v {
            0 => Ok(Self::None),
            1 => Ok(Self::Photo),
            2 => Ok(Self::Video),
            3 => Ok(Self::Game),
            _ => Err(WireError::ProtocolError(format!("invalid wp_content_type_v1 value: {v}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentTypeEntry {
    pub surface_id: WaylandObjectId,
    pub content_type: ContentType,
}

#[derive(Debug, Default)]
pub struct ContentTypeState {
    pub entries: HashMap<WaylandObjectId, ContentTypeEntry>,
}

impl ContentTypeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_surface_content_type(
        &mut self,
        obj_id: WaylandObjectId,
        surface_id: WaylandObjectId,
    ) -> Result<()> {
        if obj_id.0 == 0 || surface_id.0 == 0 {
            return Err(WireError::ProtocolError("content_type: zero object id".into()));
        }
        if self.entries.contains_key(&obj_id) {
            return Err(WireError::ProtocolError("content_type: duplicate object id".into()));
        }
        if self.entries.values().any(|e| e.surface_id == surface_id) {
            return Err(WireError::ProtocolError("already_constructed".into()));
        }
        if self.entries.len() >= MAX_CONTENT_TYPE_SURFACES {
            return Err(WireError::ProtocolError("content_type: surface limit exceeded".into()));
        }
        self.entries.insert(obj_id, ContentTypeEntry { surface_id, content_type: ContentType::None });
        Ok(())
    }

    pub fn set_content_type(&mut self, obj_id: WaylandObjectId, raw_type: u32) -> Result<()> {
        let content_type = ContentType::from_raw(raw_type)?;
        let entry = self
            .entries
            .get_mut(&obj_id)
            .ok_or_else(|| WireError::ProtocolError("content_type: unknown object id".into()))?;
        entry.content_type = content_type;
        Ok(())
    }

    pub fn destroy(&mut self, obj_id: WaylandObjectId) -> bool {
        self.entries.remove(&obj_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.entries.retain(|_, e| e.surface_id != surface_id);
    }

    pub fn for_surface(&self, surface_id: WaylandObjectId) -> Option<ContentType> {
        self.entries.values().find(|e| e.surface_id == surface_id).map(|e| e.content_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_and_enum_values() {
        let mut s = ContentTypeState::new();
        s.get_surface_content_type(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        assert_eq!(s.for_surface(WaylandObjectId(10)), Some(ContentType::None));
        s.set_content_type(WaylandObjectId(1), 1).unwrap();
        assert_eq!(s.for_surface(WaylandObjectId(10)), Some(ContentType::Photo));
        s.set_content_type(WaylandObjectId(1), 2).unwrap();
        assert_eq!(s.for_surface(WaylandObjectId(10)), Some(ContentType::Video));
        s.set_content_type(WaylandObjectId(1), 3).unwrap();
        assert_eq!(s.for_surface(WaylandObjectId(10)), Some(ContentType::Game));
        assert!(s.destroy(WaylandObjectId(1)));
        assert_eq!(s.for_surface(WaylandObjectId(10)), None);
    }

    #[test]
    fn rejects_invalid_enum_duplicate_and_limit() {
        let mut s = ContentTypeState::new();
        assert!(s.get_surface_content_type(WaylandObjectId(0), WaylandObjectId(1)).is_err());
        s.get_surface_content_type(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        assert!(s.get_surface_content_type(WaylandObjectId(2), WaylandObjectId(10)).is_err());
        assert!(s.set_content_type(WaylandObjectId(1), 4).is_err());
        s.remove_surface(WaylandObjectId(10));
        assert!(s.entries.is_empty());

        for i in 0..MAX_CONTENT_TYPE_SURFACES {
            s.get_surface_content_type(
                WaylandObjectId(100 + i as u32),
                WaylandObjectId(2000 + i as u32),
            )
            .unwrap();
        }
        assert!(s
            .get_surface_content_type(WaylandObjectId(99999), WaylandObjectId(99998))
            .is_err());
    }
}
