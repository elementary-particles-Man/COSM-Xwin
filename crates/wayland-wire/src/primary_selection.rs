use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_PRIMARY_SELECTION_MIMES: usize = 64;

#[derive(Debug, Clone, Default)]
pub struct PrimarySelectionSource {
    pub mime_types: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PrimarySelectionDevice {
    pub seat_id: WaylandObjectId,
}

#[derive(Debug, Default)]
pub struct PrimarySelectionState {
    pub sources: HashMap<WaylandObjectId, PrimarySelectionSource>,
    pub devices: HashMap<WaylandObjectId, PrimarySelectionDevice>,
    pub active_selection: HashMap<WaylandObjectId, (Option<WaylandObjectId>, Option<u32>)>,
}

impl PrimarySelectionState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn create_source(&mut self, source_id: WaylandObjectId) {
        self.sources.insert(source_id, PrimarySelectionSource::default());
    }

    pub fn offer(&mut self, source_id: WaylandObjectId, mime_type: String) -> Result<()> {
        let source =
            self.sources.get_mut(&source_id).ok_or(WireError::InvalidObjectId(source_id.0))?;
        if source.mime_types.len() >= MAX_PRIMARY_SELECTION_MIMES {
            return Err(WireError::ProtocolError(
                "primary selection mime_types limit exceeded".into(),
            ));
        }
        if !source.mime_types.iter().any(|existing| existing == &mime_type) {
            source.mime_types.push(mime_type);
        }
        Ok(())
    }

    pub fn destroy_source(&mut self, source_id: WaylandObjectId) -> Result<()> {
        self.sources.remove(&source_id).ok_or(WireError::InvalidObjectId(source_id.0))?;
        for (active, _) in self.active_selection.values_mut() {
            if *active == Some(source_id) {
                *active = None;
            }
        }
        Ok(())
    }

    pub fn create_device(&mut self, device_id: WaylandObjectId, seat_id: WaylandObjectId) {
        self.devices.insert(device_id, PrimarySelectionDevice { seat_id });
    }

    pub fn set_selection(
        &mut self,
        device_id: WaylandObjectId,
        source_id: Option<WaylandObjectId>,
        serial: u32,
    ) -> Result<()> {
        let seat_id = self
            .devices
            .get(&device_id)
            .ok_or(WireError::InvalidObjectId(device_id.0))?
            .seat_id;
        if let Some(src) = source_id {
            if !self.sources.contains_key(&src) {
                return Err(WireError::InvalidObjectId(src.0));
            }
        }
        self.active_selection.insert(seat_id, (source_id, Some(serial)));
        Ok(())
    }

    pub fn destroy_device(&mut self, device_id: WaylandObjectId) -> Result<()> {
        self.devices.remove(&device_id).ok_or(WireError::InvalidObjectId(device_id.0))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_selection_lifecycle_and_mime_bound() {
        let mut state = PrimarySelectionState::new();
        let seat = WaylandObjectId(3);
        let dev = WaylandObjectId(30);
        let src = WaylandObjectId(31);
        state.create_device(dev, seat);
        state.create_source(src);
        state.offer(src, "text/plain;charset=utf-8".into()).unwrap();
        state.offer(src, "text/plain;charset=utf-8".into()).unwrap();
        assert_eq!(state.sources[&src].mime_types.len(), 1);
        state.set_selection(dev, Some(src), 55).unwrap();
        assert_eq!(state.active_selection[&seat], (Some(src), Some(55)));
        state.destroy_source(src).unwrap();
        assert_eq!(state.active_selection[&seat], (None, Some(55)));
        state.destroy_device(dev).unwrap();
    }
}
