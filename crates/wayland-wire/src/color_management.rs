//! State machine for `wp_color_management_v1` (version 1).
//!
//! Remains unadvertised in `core.rs` until HDR/wide-gamut pipeline & output metadata are wired E2E.

use crate::{Result, WaylandObjectId, WireError};
use std::collections::HashMap;

pub const MAX_COLOR_SURFACES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum NamedPrimaries {
    Srgb = 1,
    PalM = 2,
    Pal = 3,
    Ntsc = 4,
    GenericFilm = 5,
    Bt2020 = 6,
    Cie1931Xyz = 7,
    DciP3 = 8,
    DisplayP3 = 9,
    AdobeRgb = 10,
}

impl NamedPrimaries {
    pub fn from_raw(v: u32) -> Result<Self> {
        match v {
            1 => Ok(Self::Srgb),
            2 => Ok(Self::PalM),
            3 => Ok(Self::Pal),
            4 => Ok(Self::Ntsc),
            5 => Ok(Self::GenericFilm),
            6 => Ok(Self::Bt2020),
            7 => Ok(Self::Cie1931Xyz),
            8 => Ok(Self::DciP3),
            9 => Ok(Self::DisplayP3),
            10 => Ok(Self::AdobeRgb),
            _ => Err(WireError::ProtocolError(format!("invalid named primaries: {v}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TransferFunction {
    Bt1886 = 1,
    Gamma22 = 2,
    Gamma28 = 3,
    St240 = 4,
    ExtLinear = 5,
    Log100 = 6,
    Log316 = 7,
    Xvycc = 8,
    Srgb = 9,
    ExtSrgb = 10,
    St2084Pq = 11,
    St428 = 12,
    Hlg = 13,
}

impl TransferFunction {
    pub fn from_raw(v: u32) -> Result<Self> {
        match v {
            1 => Ok(Self::Bt1886),
            2 => Ok(Self::Gamma22),
            3 => Ok(Self::Gamma28),
            4 => Ok(Self::St240),
            5 => Ok(Self::ExtLinear),
            6 => Ok(Self::Log100),
            7 => Ok(Self::Log316),
            8 => Ok(Self::Xvycc),
            9 => Ok(Self::Srgb),
            10 => Ok(Self::ExtSrgb),
            11 => Ok(Self::St2084Pq),
            12 => Ok(Self::St428),
            13 => Ok(Self::Hlg),
            _ => Err(WireError::ProtocolError(format!("invalid transfer function: {v}"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDescriptionInfo {
    pub primaries: NamedPrimaries,
    pub transfer: TransferFunction,
}

#[derive(Debug, Default)]
pub struct ColorManagementState {
    /// Maps `color_surface_id -> (wl_surface_id, Option<ImageDescriptionInfo>)`.
    pub surfaces: HashMap<WaylandObjectId, (WaylandObjectId, Option<ImageDescriptionInfo>)>,
}

impl ColorManagementState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_surface(
        &mut self,
        color_surface_id: WaylandObjectId,
        surface_id: WaylandObjectId,
    ) -> Result<()> {
        if color_surface_id.0 == 0 || surface_id.0 == 0 {
            return Err(WireError::ProtocolError("color_management: zero object id".into()));
        }
        if self.surfaces.contains_key(&color_surface_id) {
            return Err(WireError::ProtocolError("color_management: duplicate object id".into()));
        }
        if self.surfaces.values().any(|&(sid, _)| sid == surface_id) {
            return Err(WireError::ProtocolError("color_management_surface_exists".into()));
        }
        if self.surfaces.len() >= MAX_COLOR_SURFACES {
            return Err(WireError::ProtocolError("color_management: limit exceeded".into()));
        }
        self.surfaces.insert(color_surface_id, (surface_id, None));
        Ok(())
    }

    pub fn set_image_description(
        &mut self,
        color_surface_id: WaylandObjectId,
        raw_primaries: u32,
        raw_transfer: u32,
    ) -> Result<()> {
        let info = ImageDescriptionInfo {
            primaries: NamedPrimaries::from_raw(raw_primaries)?,
            transfer: TransferFunction::from_raw(raw_transfer)?,
        };
        let entry = self
            .surfaces
            .get_mut(&color_surface_id)
            .ok_or_else(|| WireError::ProtocolError("color_management: unknown object id".into()))?;
        entry.1 = Some(info);
        Ok(())
    }

    pub fn unset_image_description(&mut self, color_surface_id: WaylandObjectId) -> Result<()> {
        let entry = self
            .surfaces
            .get_mut(&color_surface_id)
            .ok_or_else(|| WireError::ProtocolError("color_management: unknown object id".into()))?;
        entry.1 = None;
        Ok(())
    }

    pub fn destroy(&mut self, color_surface_id: WaylandObjectId) -> bool {
        self.surfaces.remove(&color_surface_id).is_some()
    }

    pub fn remove_surface(&mut self, surface_id: WaylandObjectId) {
        self.surfaces.retain(|_, (sid, _)| *sid != surface_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_management_lifecycle_and_enum_validation() {
        let mut s = ColorManagementState::new();
        s.get_surface(WaylandObjectId(1), WaylandObjectId(10)).unwrap();
        assert!(s.get_surface(WaylandObjectId(2), WaylandObjectId(10)).is_err());
        assert!(s.set_image_description(WaylandObjectId(1), 99, 9).is_err());
        assert!(s.set_image_description(WaylandObjectId(1), 6, 99).is_err());
        s.set_image_description(WaylandObjectId(1), 6, 11).unwrap();
        assert_eq!(
            s.surfaces[&WaylandObjectId(1)].1,
            Some(ImageDescriptionInfo {
                primaries: NamedPrimaries::Bt2020,
                transfer: TransferFunction::St2084Pq,
            })
        );
        s.unset_image_description(WaylandObjectId(1)).unwrap();
        assert_eq!(s.surfaces[&WaylandObjectId(1)].1, None);
        assert!(s.destroy(WaylandObjectId(1)));
    }
}
