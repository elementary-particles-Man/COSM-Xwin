//! Bridge between `wayland-wire`'s validated DMA-BUF representation and `vulkan-backend`.
//!
//! This module stays internal to `displayd`: `zwp_linux_dmabuf_v1` remains unadvertised
//! in `wayland-wire` until real-client GPU rendering E2E is verified.
//! Failures are returned explicitly so callers keep their SHM/CPU fallback path.

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::io::{FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};
use vulkan_backend::{DmabufImageHandle, DmabufImportRequest, VulkanBackend};
use wayland_wire::linux_dmabuf::{
    DRM_FORMAT_ARGB8888, DRM_FORMAT_XRGB8888, DmabufOwnedPlane, MAX_DMABUF_DIMENSION,
};

/// Linux `DRM_FORMAT_MOD_INVALID` (`(1 << 56) - 1`).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// Single-frame DMA-BUF import request received from the Wayland/scene boundary.
#[derive(Debug)]
pub struct DmabufFrameRequest {
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub modifier: u64,
    pub planes: Vec<DmabufOwnedPlane>,
}

/// Validates a DMA-BUF frame request without touching Vulkan.
///
/// Fails closed on empty/multi-plane buffers, invalid dimensions/formats/modifiers,
/// mismatched plane modifiers, zero strides, or byte-size overflows.
pub fn validate_dmabuf_request(req: &DmabufFrameRequest) -> Result<(), &'static str> {
    if req.planes.len() != 1 {
        return Err("dmabuf bridge currently requires exactly one plane");
    }
    let plane = &req.planes[0];
    if plane.plane_idx != 0 {
        return Err("dmabuf single-plane import requires plane_idx == 0");
    }
    if req.width == 0
        || req.height == 0
        || req.width > MAX_DMABUF_DIMENSION
        || req.height > MAX_DMABUF_DIMENSION
    {
        return Err("invalid dmabuf dimensions");
    }
    if req.drm_fourcc != DRM_FORMAT_XRGB8888 && req.drm_fourcc != DRM_FORMAT_ARGB8888 {
        return Err("unsupported dmabuf DRM format");
    }
    if req.modifier == DRM_FORMAT_MOD_INVALID {
        return Err("invalid dmabuf DRM format modifier");
    }
    if plane.modifier != req.modifier {
        return Err("dmabuf plane modifier does not match frame modifier");
    }
    let min_stride = req.width.checked_mul(4).ok_or("dmabuf row stride overflow")?;
    if plane.stride == 0 || plane.stride < min_stride {
        return Err("dmabuf stride smaller than width*4");
    }
    let plane_bytes = u64::from(plane.stride)
        .checked_mul(u64::from(req.height))
        .ok_or("dmabuf plane byte size overflow")?;
    u64::from(plane.offset)
        .checked_add(plane_bytes)
        .ok_or("dmabuf plane offset+size overflow")?;
    let _ = req.width.checked_mul(req.height).ok_or("dmabuf pixel count overflow")?;
    Ok(())
}

/// Forces alpha to `0xFF` only for `DRM_FORMAT_XRGB8888`, where the X channel is undefined.
/// `DRM_FORMAT_ARGB8888` alpha values are preserved untouched.
#[allow(dead_code)]
pub fn normalize_dmabuf_pixel_alpha(drm_fourcc: u32, pixels: &mut [u32]) {
    if drm_fourcc == DRM_FORMAT_XRGB8888 {
        for px in pixels {
            *px |= 0xff00_0000;
        }
    }
}

/// Validates that the backing FD is at least `offset + stride * height` bytes.
///
/// Rejects character devices (e.g. `/dev/null`), `fstat`/`lseek` failures, and
/// truncated FDs. Falls back to `lseek(SEEK_END)` when `fstat.st_size == 0`
/// (as some DMA-BUF exporters report 0) while restoring the original offset.
#[allow(dead_code)]
pub fn validate_plane_fd_extent(plane: &DmabufOwnedPlane, height: u32) -> Result<(), &'static str> {
    let required = u64::from(plane.offset)
        .checked_add(
            u64::from(plane.stride)
                .checked_mul(u64::from(height))
                .ok_or("dmabuf plane byte size overflow")?,
        )
        .ok_or("dmabuf plane offset+size overflow")?;

    let fd = plane.fd.as_raw_fd();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err("failed to determine dmabuf fd extent");
    }
    let file_type = stat.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFCHR || file_type == libc::S_IFIFO || file_type == libc::S_IFSOCK {
        return Err("dmabuf fd must be a regular file or dma-buf with known extent");
    }
    if stat.st_size > 0 {
        if (stat.st_size as u64) < required {
            return Err("dmabuf fd smaller than required plane extent");
        }
        return Ok(());
    }

    let saved = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
    if saved < 0 {
        return Err("failed to determine dmabuf fd extent");
    }
    let end = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
    let _ = unsafe { libc::lseek(fd, saved, libc::SEEK_SET) };
    if end < 0 {
        return Err("failed to determine dmabuf fd extent");
    }
    if (end as u64) < required {
        return Err("dmabuf fd smaller than required plane extent");
    }
    Ok(())
}

/// Linux `DMA_BUF_IOCTL_SYNC` constants matching `<linux/dma-buf.h>`.
#[allow(dead_code)]
pub const DMA_BUF_SYNC_READ: u64 = 1 << 0;
#[allow(dead_code)]
pub const DMA_BUF_SYNC_WRITE: u64 = 1 << 1;
#[allow(dead_code)]
pub const DMA_BUF_SYNC_START: u64 = 0 << 2;
#[allow(dead_code)]
pub const DMA_BUF_SYNC_END: u64 = 1 << 2;
#[allow(dead_code)]
pub const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200;

#[repr(C)]
pub struct DmaBufSync {
    flags: u64,
}

#[allow(dead_code)]
fn dma_buf_ioctl_sync(fd: RawFd, flags: u64) -> Result<(), io::Error> {
    loop {
        let arg = DmaBufSync { flags };
        let rc = unsafe {
            libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &arg as *const DmaBufSync as *mut libc::c_void)
        };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

/// Linux `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` / `IMPORT_SYNC_FILE` ABI matching `<linux/dma-buf.h>`.
#[allow(dead_code)]
pub const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: libc::c_ulong = 0xC008_6202;
#[allow(dead_code)]
pub const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: libc::c_ulong = 0x4008_6203;

#[repr(C)]
pub struct DmaBufExportSyncFile {
    pub flags: u32,
    pub fd: i32,
}

#[repr(C)]
#[allow(dead_code)]
pub struct DmaBufImportSyncFile {
    pub flags: u32,
    pub fd: i32,
}

/// Exports an implicit-sync read `sync_file` FD representing all in-flight
/// producer writes on `dmabuf_fd` (`DMA_BUF_IOCTL_EXPORT_SYNC_FILE`).
#[allow(dead_code)]
pub fn export_dmabuf_read_sync_file(dmabuf_fd: RawFd) -> Result<OwnedFd, &'static str> {
    let mut arg = DmaBufExportSyncFile { flags: DMA_BUF_SYNC_READ as u32, fd: -1 };
    loop {
        let rc = unsafe { libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &mut arg) };
        if rc == 0 {
            break;
        }
        if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err("DMA_BUF_IOCTL_EXPORT_SYNC_FILE failed");
    }
    if arg.fd < 0 {
        return Err("DMA_BUF_IOCTL_EXPORT_SYNC_FILE returned invalid fd");
    }
    Ok(unsafe { OwnedFd::from_raw_fd(arg.fd) })
}

/// Waits up to `timeout_ms` (bounded; negative timeouts are rejected) for a
/// `sync_file` FD to signal readiness (`POLLIN`), preserving the deadline across `EINTR`.
#[allow(dead_code)]
pub fn wait_sync_file_fd(sync_fd: RawFd, timeout_ms: i32) -> Result<(), &'static str> {
    if sync_fd < 0 || timeout_ms < 0 {
        return Err("invalid sync_fd or timeout_ms");
    }
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms as u32));
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = i32::try_from(remaining.as_millis()).unwrap_or(i32::MAX);
        let mut pfd = libc::pollfd { fd: sync_fd, events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout) };
        if rc == 0 {
            return Err("dmabuf sync_file wait timed out");
        }
        if rc < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                if Instant::now() >= deadline {
                    return Err("dmabuf sync_file wait timed out");
                }
                continue;
            }
            return Err("dmabuf sync_file poll failed");
        }
        if pfd.revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
            return Err("dmabuf sync_file reported error");
        }
        return Ok(());
    }
}

/// RAII guard for **CPU-side cache coherency only** via `DMA_BUF_IOCTL_SYNC`.
///
/// This does NOT synchronize GPU execution or replace Vulkan QFOT / `VkFence`
/// (or explicit sync_file fences). Use it solely to bracket direct CPU mappings.
#[allow(dead_code)]
pub struct DmabufReadSyncGuard {
    fd: RawFd,
    active: bool,
}

#[allow(dead_code)]
impl DmabufReadSyncGuard {
    pub fn begin(fd: RawFd) -> Result<Self, &'static str> {
        match dma_buf_ioctl_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ) {
            Ok(()) => Ok(Self { fd, active: true }),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTTY) | Some(libc::EINVAL)) => {
                Err("dmabuf fd does not support DMA_BUF_IOCTL_SYNC")
            }
            Err(_) => Err("DMA_BUF_IOCTL_SYNC begin failed"),
        }
    }

    pub fn end(mut self) -> Result<(), &'static str> {
        if self.active {
            self.active = false;
            dma_buf_ioctl_sync(self.fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ)
                .map_err(|_| "DMA_BUF_IOCTL_SYNC end failed")?;
        }
        Ok(())
    }
}

impl Drop for DmabufReadSyncGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = dma_buf_ioctl_sync(self.fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
        }
    }
}

/// Validates and converts an imported DMA-BUF frame's pixels into a `FramePublication`.
///
/// Keeps callers explicit about fallback: any geometry/stride/pixel-count mismatch returns `Err`.
#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn build_frame_publication_from_dmabuf(
    vulkan: &VulkanBackend,
    req: DmabufFrameRequest,
    frame_id: u64,
    commit_id: u64,
    output_id: String,
    output_generation: u64,
    scene_epoch: u64,
    scene_generation: u64,
    geometry: waybroker_common::OutputGeometry,
    damage: Vec<super::RendererRect>,
) -> Result<super::FramePublication, &'static str> {
    if req.width != geometry.width || req.height != geometry.height {
        return Err("dmabuf dimensions do not match output geometry");
    }
    let format = req.drm_fourcc;
    let stride = req.width.checked_mul(4).ok_or("dmabuf publication stride overflow")?;
    let pixels = import_and_readback_rgba(vulkan, req)?;
    Ok(super::FramePublication {
        frame_id,
        commit_id,
        output_id,
        output_generation,
        scene_epoch,
        scene_generation,
        geometry,
        format,
        stride,
        pixels: std::sync::Arc::<[u32]>::from(pixels),
        damage,
    })
}

/// Returns `true` only when the active Vulkan backend reports DMA-BUF import readiness.
#[allow(dead_code)]
pub fn is_dmabuf_import_supported(vulkan: &VulkanBackend) -> bool {
    vulkan.query_dmabuf_capabilities().is_import_ready()
}

/// Bounded timeout for waiting on implicit-sync producer writes before importing a DMA-BUF.
#[allow(dead_code)]
pub const DMABUF_PRODUCER_SYNC_TIMEOUT_MS: i32 = 2_000;

/// Validates and imports a single-plane DMA-BUF frame into `vulkan`.
///
/// Waits (bounded) on any implicit-sync producer writes via `DMA_BUF_IOCTL_EXPORT_SYNC_FILE`
/// before importing. The backend retains image ownership until `release_dmabuf_image` is called.
#[allow(dead_code)]
pub fn import_dmabuf_plane(
    vulkan: &VulkanBackend,
    mut req: DmabufFrameRequest,
) -> Result<DmabufImageHandle, &'static str> {
    validate_dmabuf_request(&req)?;
    let caps = vulkan.query_dmabuf_capabilities();
    if !caps.is_import_ready() {
        return Err("vulkan backend DMA-BUF import not ready");
    }
    let pair_supported = caps
        .supported_modifiers
        .iter()
        .any(|&(fourcc, modifier)| fourcc == req.drm_fourcc && modifier == req.modifier);
    if !pair_supported {
        return Err("dmabuf format/modifier not supported by active GPU");
    }
    let plane = req.planes.pop().ok_or("dmabuf bridge missing plane")?;
    validate_plane_fd_extent(&plane, req.height)?;
    let sync_fd = export_dmabuf_read_sync_file(plane.fd.as_raw_fd())?;
    wait_sync_file_fd(sync_fd.as_raw_fd(), DMABUF_PRODUCER_SYNC_TIMEOUT_MS)?;
    vulkan.import_dmabuf_image(DmabufImportRequest {
        fd: plane.fd,
        width: req.width,
        height: req.height,
        stride: plane.stride,
        offset: plane.offset,
        drm_fourcc: req.drm_fourcc,
        modifier: req.modifier,
    })
}

struct HandleGuard<'a> {
    vulkan: &'a VulkanBackend,
    handle: Option<DmabufImageHandle>,
}

impl<'a> HandleGuard<'a> {
    fn new(vulkan: &'a VulkanBackend, handle: DmabufImageHandle) -> Self {
        Self { vulkan, handle: Some(handle) }
    }

    fn defuse(mut self) {
        self.handle = None;
    }

    fn release(mut self) -> Result<(), &'static str> {
        if let Some(handle) = self.handle.take() {
            self.vulkan.release_dmabuf_image(handle)
        } else {
            Ok(())
        }
    }
}

impl Drop for HandleGuard<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            if let Err(err) = self.vulkan.release_dmabuf_image(handle) {
                eprintln!("dmabuf_bridge: drop release failed: {err}");
            }
        }
    }
}

/// Imports a DMA-BUF frame, copies out RGBA pixels on the GPU, and always releases
/// the imported handle (including on error or unwind).
///
/// Errors are returned explicitly so callers keep their SHM/CPU fallback path.
#[allow(dead_code)]
pub fn import_and_readback_rgba(
    vulkan: &VulkanBackend,
    req: DmabufFrameRequest,
) -> Result<Vec<u32>, &'static str> {
    let width = req.width;
    let height = req.height;
    let drm_fourcc = req.drm_fourcc;
    let expected_pixels = usize::try_from(
        u64::from(width).checked_mul(u64::from(height)).ok_or("dmabuf pixel count overflow")?,
    )
    .map_err(|_| "dmabuf pixel count exceeds platform usize")?;

    let handle = import_dmabuf_plane(vulkan, req)?;
    let guard = HandleGuard::new(vulkan, handle.clone());
    let mut pixels = match vulkan.readback_dmabuf_image_rgba(&handle) {
        Ok(pixels) => pixels,
        Err(err) => {
            if !vulkan.is_dmabuf_image_active(&handle) {
                // Ownership of the in-flight image moved into vulkan-backend quarantine;
                // do not attempt to release it here.
                guard.defuse();
            } else {
                let _ = guard.release();
            }
            return Err(err);
        }
    };
    if pixels.len() != expected_pixels {
        let _ = vulkan.release_dmabuf_to_external(&handle);
        if !vulkan.is_dmabuf_image_active(&handle) {
            guard.defuse();
        } else {
            let _ = guard.release();
        }
        return Err("dmabuf readback pixel count mismatch");
    }
    if let Err(err) = vulkan.release_dmabuf_to_external(&handle) {
        if !vulkan.is_dmabuf_image_active(&handle) {
            guard.defuse();
        } else {
            let _ = guard.release();
        }
        return Err(err);
    }
    guard.release()?;
    normalize_dmabuf_pixel_alpha(drm_fourcc, &mut pixels);
    Ok(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::os::unix::io::OwnedFd;
    use vulkan_backend::VulkanBackendConfig;

    fn dummy_plane(plane_idx: u32, stride: u32, offset: u32, modifier: u64) -> DmabufOwnedPlane {
        let f = File::open("/dev/null").expect("open /dev/null");
        DmabufOwnedPlane { plane_idx, fd: OwnedFd::from(f), offset, stride, modifier }
    }

    #[test]
    fn validate_accepts_valid_single_plane_request() {
        let req = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, 64 * 4, 0, 0)],
        };
        assert_eq!(validate_dmabuf_request(&req), Ok(()));
    }

    #[test]
    fn validate_fails_closed_on_invalid_inputs() {
        // Empty planes (must not panic).
        let empty = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![],
        };
        assert!(validate_dmabuf_request(&empty).is_err());

        // Multi-plane rejected explicitly instead of dropping plane 1.
        let multi = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, 256, 0, 0), dummy_plane(1, 256, 0, 0)],
        };
        assert!(validate_dmabuf_request(&multi).is_err());

        // Wrong plane_idx.
        let bad_idx = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(1, 256, 0, 0)],
        };
        assert!(validate_dmabuf_request(&bad_idx).is_err());

        // Invalid modifier and mismatched plane modifier.
        let invalid_mod = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: DRM_FORMAT_MOD_INVALID,
            planes: vec![dummy_plane(0, 256, 0, DRM_FORMAT_MOD_INVALID)],
        };
        assert!(validate_dmabuf_request(&invalid_mod).is_err());

        let mismatch_mod = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, 256, 0, 1)],
        };
        assert!(validate_dmabuf_request(&mismatch_mod).is_err());

        // Undersized stride and offset+size overflow.
        let small_stride = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_ARGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, 64 * 4 - 4, 0, 0)],
        };
        assert!(validate_dmabuf_request(&small_stride).is_err());

        let bad_dim = DmabufFrameRequest {
            width: MAX_DMABUF_DIMENSION + 1,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, (MAX_DMABUF_DIMENSION + 1) * 4, 0, 0)],
        };
        assert!(validate_dmabuf_request(&bad_dim).is_err());

        let bad_fmt = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: 0x1234_5678,
            modifier: 0,
            planes: vec![dummy_plane(0, 256, 0, 0)],
        };
        assert!(validate_dmabuf_request(&bad_fmt).is_err());
    }

    #[test]
    fn uninitialized_backend_reports_unsupported_and_fails_closed() {
        let backend = VulkanBackend::new(VulkanBackendConfig::default());
        assert!(!is_dmabuf_import_supported(&backend));
        let req = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, 256, 0, 0)],
        };
        assert!(import_and_readback_rgba(&backend, req).is_err());
        assert_eq!(backend.imported_dmabuf_count(), 0);
    }

    #[test]
    fn normalize_alpha_forces_opaque_only_for_xrgb() {
        let mut xrgb = [0x00ff_00ff_u32, 0x1234_5678];
        normalize_dmabuf_pixel_alpha(DRM_FORMAT_XRGB8888, &mut xrgb);
        assert_eq!(xrgb, [0xffff_00ff, 0xff34_5678]);

        let mut argb = [0x00ff_00ff_u32, 0x1234_5678];
        normalize_dmabuf_pixel_alpha(DRM_FORMAT_ARGB8888, &mut argb);
        assert_eq!(argb, [0x00ff_00ff, 0x1234_5678]);

        let mut other = [0x00ff_00ff_u32];
        normalize_dmabuf_pixel_alpha(0, &mut other);
        assert_eq!(other, [0x00ff_00ff]);
    }

    #[test]
    fn validate_plane_fd_extent_accepts_exact_size_and_rejects_short_fd() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(16).unwrap();
        let plane = DmabufOwnedPlane {
            plane_idx: 0,
            fd: OwnedFd::from(file),
            offset: 0,
            stride: 8,
            modifier: 0,
        };
        assert!(validate_plane_fd_extent(&plane, 2).is_ok());

        let file = tempfile::tempfile().unwrap();
        file.set_len(15).unwrap();
        let plane = DmabufOwnedPlane {
            plane_idx: 0,
            fd: OwnedFd::from(file),
            offset: 0,
            stride: 8,
            modifier: 0,
        };
        assert_eq!(
            validate_plane_fd_extent(&plane, 2),
            Err("dmabuf fd smaller than required plane extent")
        );
    }

    #[test]
    fn validate_plane_fd_extent_accounts_for_offset() {
        let file = tempfile::tempfile().unwrap();
        file.set_len(20).unwrap();
        let plane = DmabufOwnedPlane {
            plane_idx: 0,
            fd: OwnedFd::from(file),
            offset: 4,
            stride: 8,
            modifier: 0,
        };
        assert!(validate_plane_fd_extent(&plane, 2).is_ok());

        let file = tempfile::tempfile().unwrap();
        file.set_len(19).unwrap();
        let plane = DmabufOwnedPlane {
            plane_idx: 0,
            fd: OwnedFd::from(file),
            offset: 4,
            stride: 8,
            modifier: 0,
        };
        assert_eq!(
            validate_plane_fd_extent(&plane, 2),
            Err("dmabuf fd smaller than required plane extent")
        );
    }

    #[test]
    fn dma_buf_sync_guard_rejects_regular_file_fd() {
        let file = tempfile::tempfile().unwrap();
        assert!(DmabufReadSyncGuard::begin(file.as_raw_fd()).is_err());
    }

    #[test]
    fn dma_buf_sync_ioctl_constant_matches_linux_abi() {
        assert_eq!(std::mem::size_of::<DmaBufSync>(), 8);
        assert_eq!(DMA_BUF_IOCTL_SYNC, 0x4008_6200);
    }

    #[test]
    fn dma_buf_sync_file_ioctl_constants_match_linux_abi() {
        assert_eq!(std::mem::size_of::<DmaBufExportSyncFile>(), 8);
        assert_eq!(std::mem::size_of::<DmaBufImportSyncFile>(), 8);
        assert_eq!(DMA_BUF_IOCTL_EXPORT_SYNC_FILE, 0xC008_6202);
        assert_eq!(DMA_BUF_IOCTL_IMPORT_SYNC_FILE, 0x4008_6203);
    }

    #[test]
    fn export_dmabuf_read_sync_file_rejects_regular_file_fd() {
        let file = tempfile::tempfile().unwrap();
        assert!(export_dmabuf_read_sync_file(file.as_raw_fd()).is_err());
    }

    #[test]
    fn wait_sync_file_fd_rejects_negative_fd_and_unbounded_timeout() {
        assert!(wait_sync_file_fd(-1, 0).is_err());
        assert!(wait_sync_file_fd(0, -1).is_err());
    }

    #[test]
    fn build_frame_publication_rejects_geometry_mismatch() {
        let backend = VulkanBackend::new(VulkanBackendConfig::default());
        let req = DmabufFrameRequest {
            width: 64,
            height: 64,
            drm_fourcc: DRM_FORMAT_XRGB8888,
            modifier: 0,
            planes: vec![dummy_plane(0, 256, 0, 0)],
        };
        let geom = waybroker_common::OutputGeometry {
            output_id: "eDP-1".to_string(),
            width: 128,
            height: 64,
            stride: 128 * 4,
            format: DRM_FORMAT_XRGB8888,
            origin_x: 0,
            origin_y: 0,
            output_generation: 1,
        };
        assert_eq!(
            build_frame_publication_from_dmabuf(
                &backend,
                req,
                1,
                1,
                "eDP-1".to_string(),
                1,
                1,
                1,
                geom,
                vec![],
            ),
            Err("dmabuf dimensions do not match output geometry")
        );
    }
}
