use crate::{Result, WaylandObjectId, WireError};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    os::unix::io::{AsRawFd, OwnedFd},
};

/// Official `zwp_linux_buffer_params_v1` plane index upper bound.
pub const MAX_DMABUF_PLANES: usize = 4;

/// Conservative upper bound on DMA-BUF surface dimensions to prevent exhaustion.
pub const MAX_DMABUF_DIMENSION: u32 = 16_384;

/// Upper bound on concurrent pending `zwp_linux_buffer_params_v1` objects.
pub const MAX_PENDING_DMABUF_PARAMS: usize = 256;

/// Upper bound on imported live DMA-BUF-backed `wl_buffer` objects.
pub const MAX_DMABUF_BUFFERS: usize = 256;

// FourCC codes matching Linux `drm_fourcc.h`.
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241; // 'AR24'
pub const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258; // 'XB24'
pub const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241; // 'AB24'
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmabufPlane {
    pub plane_idx: u32,
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

/// Owned-FD plane representation used on real import paths so descriptors always close on drop.
#[derive(Debug)]
pub struct DmabufOwnedPlane {
    pub plane_idx: u32,
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

impl DmabufOwnedPlane {
    pub fn metadata(&self) -> DmabufPlane {
        DmabufPlane {
            plane_idx: self.plane_idx,
            fd: self.fd.as_raw_fd(),
            offset: self.offset,
            stride: self.stride,
            modifier: self.modifier,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PendingDmabufParams {
    pub planes: BTreeMap<u32, DmabufPlane>,
    pub used: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmabufBuffer {
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub flags: u32,
    pub modifier: u64,
    pub planes: Vec<DmabufPlane>,
}

#[derive(Debug, Default)]
pub struct LinuxDmabufState {
    /// Only formats/modifiers explicitly verified as supported by the active backend.
    pub supported_modifiers: BTreeSet<(u32, u64)>,
    pub pending_params: HashMap<WaylandObjectId, PendingDmabufParams>,
    pub buffers: HashMap<WaylandObjectId, DmabufBuffer>,
}

impl LinuxDmabufState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_supported_format(&mut self, format: u32, modifier: u64) {
        self.supported_modifiers.insert((format, modifier));
    }

    pub fn supported_formats(&self) -> Vec<(u32, u64)> {
        self.supported_modifiers.iter().copied().collect()
    }

    pub fn create_params(&mut self, params_id: WaylandObjectId) -> Result<()> {
        if self.pending_params.len() >= MAX_PENDING_DMABUF_PARAMS {
            return Err(WireError::ProtocolError(
                "zwp_linux_buffer_params_v1 limit exceeded".into(),
            ));
        }
        self.pending_params.insert(params_id, PendingDmabufParams::default());
        Ok(())
    }

    pub fn add_plane(&mut self, params_id: WaylandObjectId, plane: DmabufPlane) -> Result<()> {
        if plane.fd < 0 {
            return Err(WireError::ProtocolError("dmabuf plane fd must be non-negative".into()));
        }
        if (plane.plane_idx as usize) >= MAX_DMABUF_PLANES {
            return Err(WireError::ProtocolError(format!(
                "dmabuf plane index {} out of range",
                plane.plane_idx
            )));
        }
        if plane.stride == 0 {
            return Err(WireError::ProtocolError("dmabuf plane stride must be non-zero".into()));
        }
        plane
            .offset
            .checked_add(plane.stride)
            .ok_or_else(|| WireError::ProtocolError("dmabuf plane offset+stride overflow".into()))?;

        let params = self
            .pending_params
            .get_mut(&params_id)
            .ok_or(WireError::InvalidObjectId(params_id.0))?;
        if params.used {
            return Err(WireError::ProtocolError(
                "zwp_linux_buffer_params_v1 already used".into(),
            ));
        }
        if params.planes.contains_key(&plane.plane_idx) {
            return Err(WireError::ProtocolError(format!(
                "duplicate dmabuf plane index {}",
                plane.plane_idx
            )));
        }
        if let Some(first) = params.planes.values().next() {
            if first.modifier != plane.modifier {
                return Err(WireError::ProtocolError(
                    "dmabuf plane modifiers must match within one buffer".into(),
                ));
            }
        }
        params.planes.insert(plane.plane_idx, plane);
        Ok(())
    }

    pub fn create_buffer(
        &mut self,
        params_id: WaylandObjectId,
        buffer_id: WaylandObjectId,
        width: i32,
        height: i32,
        format: u32,
        flags: u32,
    ) -> Result<()> {
        if width <= 0 || height <= 0 {
            return Err(WireError::ProtocolError(
                "dmabuf width and height must be positive".into(),
            ));
        }
        let width = width as u32;
        let height = height as u32;
        if width > MAX_DMABUF_DIMENSION || height > MAX_DMABUF_DIMENSION {
            return Err(WireError::ProtocolError("dmabuf dimensions exceed limit".into()));
        }
        if self.buffers.len() >= MAX_DMABUF_BUFFERS {
            return Err(WireError::ProtocolError("dmabuf buffer limit exceeded".into()));
        }

        let params = self
            .pending_params
            .get_mut(&params_id)
            .ok_or(WireError::InvalidObjectId(params_id.0))?;
        if params.used {
            return Err(WireError::ProtocolError(
                "zwp_linux_buffer_params_v1 already used".into(),
            ));
        }
        if params.planes.is_empty() {
            return Err(WireError::ProtocolError("dmabuf buffer requires at least one plane".into()));
        }
        let modifier = params.planes.values().next().expect("checked non-empty").modifier;
        if !self.supported_modifiers.contains(&(format, modifier)) {
            return Err(WireError::ProtocolError(format!(
                "unsupported dmabuf format/modifier: 0x{format:08x}/0x{modifier:016x}"
            )));
        }

        let min_stride = width
            .checked_mul(4)
            .ok_or_else(|| WireError::ProtocolError("dmabuf row stride overflow".into()))?;
        for plane in params.planes.values() {
            if plane.plane_idx == 0 && plane.stride < min_stride {
                return Err(WireError::ProtocolError(
                    "dmabuf primary plane stride smaller than width*4".into(),
                ));
            }
            let row_end = u64::from(plane.offset).checked_add(
                u64::from(plane.stride).checked_mul(u64::from(height)).ok_or_else(|| {
                    WireError::ProtocolError("dmabuf plane byte size overflow".into())
                })?,
            );
            if row_end.is_none() {
                return Err(WireError::ProtocolError("dmabuf plane extent overflow".into()));
            }
        }

        params.used = true;
        let planes = params.planes.values().cloned().collect();
        self.buffers.insert(buffer_id, DmabufBuffer { width, height, format, flags, modifier, planes });
        Ok(())
    }

    pub fn destroy_params(&mut self, params_id: WaylandObjectId) -> Result<()> {
        self.pending_params
            .remove(&params_id)
            .ok_or(WireError::InvalidObjectId(params_id.0))?;
        Ok(())
    }

    pub fn destroy_buffer(&mut self, buffer_id: WaylandObjectId) -> bool {
        self.buffers.remove(&buffer_id).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear_state() -> LinuxDmabufState {
        let mut state = LinuxDmabufState::new();
        state.register_supported_format(DRM_FORMAT_XRGB8888, DRM_FORMAT_MOD_LINEAR);
        state.register_supported_format(DRM_FORMAT_ARGB8888, DRM_FORMAT_MOD_LINEAR);
        state
    }

    #[test]
    fn valid_dmabuf_params_creates_buffer_and_prevents_reuse() {
        let mut state = linear_state();
        let params = WaylandObjectId(40);
        let buf = WaylandObjectId(41);
        state.create_params(params).unwrap();
        state
            .add_plane(
                params,
                DmabufPlane {
                    plane_idx: 0,
                    fd: 7,
                    offset: 0,
                    stride: 1280 * 4,
                    modifier: DRM_FORMAT_MOD_LINEAR,
                },
            )
            .unwrap();
        state.create_buffer(params, buf, 1280, 720, DRM_FORMAT_XRGB8888, 0).unwrap();
        assert_eq!(state.buffers[&buf].width, 1280);
        assert!(state.create_buffer(params, WaylandObjectId(42), 1280, 720, DRM_FORMAT_XRGB8888, 0).is_err());
        assert!(state.destroy_buffer(buf));
        state.destroy_params(params).unwrap();
    }

    #[test]
    fn dmabuf_rejects_invalid_planes_dimensions_modifiers_and_unsupported_formats() {
        let mut state = linear_state();
        let params = WaylandObjectId(50);
        state.create_params(params).unwrap();

        // Empty planes rejected.
        assert!(state.create_buffer(params, WaylandObjectId(51), 64, 64, DRM_FORMAT_XRGB8888, 0).is_err());
        // Negative fd / out-of-range plane / zero stride / overflow rejected.
        assert!(state.add_plane(params, DmabufPlane { plane_idx: 0, fd: -1, offset: 0, stride: 256, modifier: 0 }).is_err());
        assert!(state.add_plane(params, DmabufPlane { plane_idx: MAX_DMABUF_PLANES as u32, fd: 3, offset: 0, stride: 256, modifier: 0 }).is_err());
        assert!(state.add_plane(params, DmabufPlane { plane_idx: 0, fd: 3, offset: 0, stride: 0, modifier: 0 }).is_err());
        assert!(state.add_plane(params, DmabufPlane { plane_idx: 0, fd: 3, offset: u32::MAX, stride: 4, modifier: 0 }).is_err());

        // Add valid plane 0, then reject duplicate plane 0 and mismatched modifier on plane 1.
        state.add_plane(params, DmabufPlane { plane_idx: 0, fd: 3, offset: 0, stride: 64, modifier: 0 }).unwrap();
        assert!(state.add_plane(params, DmabufPlane { plane_idx: 0, fd: 4, offset: 0, stride: 64, modifier: 0 }).is_err());
        assert!(state.add_plane(params, DmabufPlane { plane_idx: 1, fd: 4, offset: 0, stride: 64, modifier: 1 }).is_err());

        // Reject invalid dimensions, undersized stride, and unsupported format.
        assert!(state.create_buffer(params, WaylandObjectId(52), 0, 16, DRM_FORMAT_XRGB8888, 0).is_err());
        assert!(state.create_buffer(params, WaylandObjectId(53), 16, (MAX_DMABUF_DIMENSION + 1) as i32, DRM_FORMAT_XRGB8888, 0).is_err());
        assert!(state.create_buffer(params, WaylandObjectId(54), 32, 16, DRM_FORMAT_XRGB8888, 0).is_err()); // stride 64 < 32*4
        assert!(state.create_buffer(params, WaylandObjectId(55), 16, 16, DRM_FORMAT_ABGR8888, 0).is_err());
    }

    #[test]
    fn dmabuf_params_limit_is_enforced() {
        let mut state = linear_state();
        for i in 0..MAX_PENDING_DMABUF_PARAMS {
            state.create_params(WaylandObjectId(1000 + i as u32)).unwrap();
        }
        assert!(state.create_params(WaylandObjectId(9999)).is_err());
    }

    #[test]
    fn empty_supported_formats_never_advertises_or_accepts_unverified_format() {
        let mut state = LinuxDmabufState::new();
        assert!(state.supported_formats().is_empty());
        let params = WaylandObjectId(70);
        state.create_params(params).unwrap();
        state.add_plane(params, DmabufPlane { plane_idx: 0, fd: 5, offset: 0, stride: 64, modifier: 0 }).unwrap();
        assert!(state.create_buffer(params, WaylandObjectId(71), 16, 16, DRM_FORMAT_XRGB8888, 0).is_err());
    }
}
