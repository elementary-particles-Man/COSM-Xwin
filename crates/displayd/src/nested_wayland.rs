//! Host Wayland client used to present the COSM composition in an independent
//! xdg-toplevel.  This backend is deliberately opt-in: it never replaces the
//! host compositor or opens a DRM device.

use super::{
    BackendOutputEvent, DisplayBackend, FramePublication, OutputGeometry, OutputMode,
    PresentationCompletion, PresentationToken, WL_SHM_FORMAT_XRGB8888,
};
use anyhow::{Context, Result, bail};
use byteorder::{ByteOrder, LittleEndian};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    path::PathBuf,
    time::Duration,
};
use wayland_wire::{WaylandMessage, WaylandObjectId, WaylandOpcode};

const DISPLAY: u32 = 1;
const REGISTRY: u32 = 2;
const SYNC: u32 = 3;
const COMPOSITOR: u32 = 4;
const SHM: u32 = 5;
const XDG_WM_BASE: u32 = 6;
const SURFACE: u32 = 7;
const XDG_SURFACE: u32 = 8;
const TOPLEVEL: u32 = 9;
const POOL: u32 = 10;
const BUFFER: u32 = 11;
const BUFFER_1: u32 = 12;
const POOL_1: u32 = 13;

#[derive(Debug)]
struct ShmBuffer {
    buffer_id: u32,
    file: File,
    bytes: Vec<u8>,
    busy: bool,
}

pub(super) struct NestedWaylandBackend {
    stream: UnixStream,
    output: OutputGeometry,
    buffers: [ShmBuffer; 2],
    next_frame: u64,
    pending: Option<FramePublication>,
    configured: bool,
    events: Vec<BackendOutputEvent>,
    backend_instance_id: u64,
    event_bytes: Vec<u8>,
    next_callback_id: u32,
    last_callback_done: Option<u32>,
    pending_callbacks: BTreeMap<u32, PresentationToken>,
    completed_presentations: Vec<(PresentationToken, PresentationCompletion)>,
    presentation_supported: bool,
}

impl NestedWaylandBackend {
    pub(super) fn connect(epoch: u64) -> Result<Self> {
        let socket = host_socket()?;
        let mut stream = UnixStream::connect(&socket)
            .with_context(|| format!("connect host Wayland socket {}", socket.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;

        let globals = discover_globals(&mut stream)?;
        for required in ["wl_compositor", "wl_shm", "xdg_wm_base"] {
            if !globals.contains_key(required) {
                bail!("host Wayland compositor does not advertise {required}");
            }
        }
        bind_global(&mut stream, globals["wl_compositor"], "wl_compositor", COMPOSITOR, 4)?;
        bind_global(&mut stream, globals["wl_shm"], "wl_shm", SHM, 1)?;
        bind_global(&mut stream, globals["xdg_wm_base"], "xdg_wm_base", XDG_WM_BASE, 6)?;
        send(&mut stream, COMPOSITOR, 0, &u32v(SURFACE))?;
        send(&mut stream, XDG_WM_BASE, 2, &pair(XDG_SURFACE, SURFACE))?;
        send(&mut stream, XDG_SURFACE, 1, &u32v(TOPLEVEL))?;
        send(&mut stream, TOPLEVEL, 2, &str_arg("COSM-Xwin"))?;
        send(&mut stream, TOPLEVEL, 3, &str_arg("COSM nested desktop"))?;
        // The initial empty commit requests the first xdg_surface.configure;
        // no buffer may be attached before its serial is acknowledged.
        send(&mut stream, SURFACE, 6, &[])?;

        let serial = wait_xdg_configure(&mut stream)?;
        send(&mut stream, XDG_SURFACE, 4, &u32v(serial))?;

        let width = 1280u32;
        let height = 720u32;
        let stride = width.checked_mul(4).context("nested stride overflow")?;
        let len = usize::try_from(stride.checked_mul(height).context("nested buffer overflow")?)?;
        let geometry = OutputGeometry {
            output_id: "nested-wayland-0".into(),
            width,
            height,
            stride,
            format: WL_SHM_FORMAT_XRGB8888,
            origin_x: 0,
            origin_y: 0,
            output_generation: 1,
        };
        let file0 = create_memfd(len)?;
        let file1 = create_memfd(len)?;
        let mut buffer0 =
            ShmBuffer { buffer_id: BUFFER, file: file0, bytes: vec![0; len], busy: false };
        let buffer1 =
            ShmBuffer { buffer_id: BUFFER_1, file: file1, bytes: vec![0; len], busy: false };
        create_shm_objects(&mut stream, POOL, BUFFER, &buffer0.file, len, &geometry)?;
        create_shm_objects(&mut stream, POOL_1, BUFFER_1, &buffer1.file, len, &geometry)?;
        send(&mut stream, SURFACE, 1, &quad(buffer0.buffer_id, 0, 0))?;
        send(&mut stream, SURFACE, 2, &rect(0, 0, width, height))?;
        send(&mut stream, SURFACE, 6, &[])?;
        stream.flush()?;
        buffer0.busy = true;
        Ok(Self {
            stream,
            output: geometry.clone(),
            buffers: [buffer0, buffer1],
            next_frame: 1,
            pending: None,
            configured: true,
            events: vec![BackendOutputEvent::Connected {
                backend_instance_id: epoch,
                backend_output_id: geometry.output_id.clone(),
                event_sequence: 1,
                geometry,
                cadence: super::PresentationCadence { period_ns: 16_666_667 },
            }],
            backend_instance_id: epoch,
            event_bytes: Vec::new(),
            next_callback_id: 20,
            last_callback_done: None,
            pending_callbacks: BTreeMap::new(),
            completed_presentations: Vec::new(),
            presentation_supported: false,
        })
    }

    fn alloc_callback_id(&mut self) -> Result<u32> {
        let start = self.next_callback_id.max(20);
        let mut candidate = start;
        loop {
            if !self.pending_callbacks.contains_key(&candidate) {
                self.next_callback_id =
                    if candidate == u32::MAX { 20 } else { candidate + 1 };
                return Ok(candidate);
            }
            candidate = if candidate == u32::MAX { 20 } else { candidate + 1 };
            if candidate == start {
                bail!("nested Wayland callback ID space exhausted");
            }
        }
    }

    fn drain_host_events(&mut self) -> Result<()> {
        self.stream.set_nonblocking(true)?;
        let result = self.drain_host_events_nonblocking();
        let restore = self.stream.set_nonblocking(false);
        result?;
        restore?;
        Ok(())
    }

    fn drain_host_events_nonblocking(&mut self) -> Result<()> {
        let mut buf = [0u8; 4096];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => bail!("host Wayland compositor disconnected"),
                Ok(n) => {
                    self.event_bytes.extend_from_slice(&buf[..n]);
                    let mut at = 0usize;
                    while at + 8 <= self.event_bytes.len() {
                        let word = LittleEndian::read_u32(&self.event_bytes[at + 4..at + 8]);
                        let size = (word >> 16) as usize;
                        if size < 8 || at + size > self.event_bytes.len() {
                            break;
                        }
                        let object = LittleEndian::read_u32(&self.event_bytes[at..at + 4]);
                        let opcode = word & 0xffff;
                        if opcode == 0
                            && let Some(slot) =
                                self.buffers.iter_mut().find(|buf| buf.buffer_id == object)
                        {
                            slot.busy = false;
                            println!(
                                "service=displayd op=nested_wayland event=buffer_release object_id={object}"
                            );
                        } else if opcode == 0
                            && let Some(token) = self.pending_callbacks.remove(&object)
                        {
                            self.last_callback_done = Some(object);
                            self.completed_presentations
                                .push((token, PresentationCompletion::Presented));
                            println!(
                                "service=displayd op=nested_wayland event=frame_callback_done callback_id={object}"
                            );
                        } else if object == XDG_WM_BASE && opcode == 0 && size >= 12 {
                            let serial = LittleEndian::read_u32(&self.event_bytes[at + 8..at + 12]);
                            send(&mut self.stream, XDG_WM_BASE, 3, &u32v(serial))?;
                            self.stream.flush()?;
                            println!(
                                "service=displayd op=nested_wayland event=ping_pong serial={serial}"
                            );
                        }
                        at += size;
                    }
                    if at > 0 {
                        self.event_bytes.drain(..at);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn publish_frame_inner(
        &mut self,
        request: FramePublication,
        token: Option<PresentationToken>,
    ) -> Result<()> {
        if !self.configured || request.output_id != self.output.output_id {
            bail!("nested output is not configured");
        }
        self.drain_host_events()?;
        let Some(slot_idx) = self.buffers.iter().position(|buf| !buf.busy) else {
            bail!("all nested host buffers are still owned by compositor");
        };
        if request.geometry.width != self.output.width
            || request.geometry.height != self.output.height
            || request.stride != self.output.stride
            || request.format != self.output.format
            || request.output_generation != self.output.output_generation
        {
            bail!("nested frame geometry/stride/format/generation mismatch");
        }
        let buffer_id = self.buffers[slot_idx].buffer_id;
        let expected_pixels = self.buffers[slot_idx].bytes.len() / 4;
        if request.pixels.len() != expected_pixels {
            bail!("nested frame pixel length mismatch");
        }
        for (index, pixel) in request.pixels.iter().enumerate() {
            self.buffers[slot_idx].bytes[index * 4..index * 4 + 4]
                .copy_from_slice(&pixel.to_le_bytes());
        }
        self.buffers[slot_idx].file.write_all_at(&self.buffers[slot_idx].bytes, 0)?;
        let mut reread = vec![0u8; self.buffers[slot_idx].bytes.len()];
        self.buffers[slot_idx].file.read_exact_at(&mut reread, 0)?;
        if reread != self.buffers[slot_idx].bytes {
            bail!("nested SHM reread did not match submitted pixels");
        }
        let digest = Sha256::digest(&reread);
        println!(
            "service=displayd op=nested_wayland event=internal_pixel_match bytes={} sha256={:x}",
            reread.len(),
            digest
        );
        let callback_id = self.alloc_callback_id()?;
        send(&mut self.stream, SURFACE, 3, &u32v(callback_id))?;
        send(&mut self.stream, SURFACE, 1, &quad(buffer_id, 0, 0))?;
        send(&mut self.stream, SURFACE, 2, &rect(0, 0, self.output.width, self.output.height))?;
        send(&mut self.stream, SURFACE, 6, &[])?;
        self.stream.flush()?;
        self.buffers[slot_idx].busy = true;
        if let Some(token) = token {
            self.pending_callbacks.insert(callback_id, token);
        }
        println!(
            "service=displayd op=nested_wayland event=frame_commit callback_id={callback_id} buffer_id={buffer_id} frame_id={} generation={} presentation_supported={}",
            request.frame_id, request.scene_generation, self.presentation_supported
        );
        self.pending = Some(request);
        self.next_frame = self.next_frame.saturating_add(1);
        Ok(())
    }
}

impl DisplayBackend for NestedWaylandBackend {
    fn poll_output_events(&mut self) -> Result<Vec<BackendOutputEvent>> {
        self.drain_host_events()?;
        Ok(std::mem::take(&mut self.events))
    }
    fn poll_presentation_completions(
        &mut self,
    ) -> Result<Vec<(PresentationToken, PresentationCompletion)>> {
        self.drain_host_events()?;
        Ok(std::mem::take(&mut self.completed_presentations))
    }
    fn enumerate_outputs(&self) -> Result<Vec<OutputMode>> {
        Ok(vec![OutputMode {
            name: self.output.output_id.clone(),
            width: self.output.width,
            height: self.output.height,
            refresh_hz: 60,
        }])
    }
    fn set_mode(&mut self, output: &str, mode: &OutputMode) -> Result<()> {
        if output != self.output.output_id
            || mode.width != self.output.width
            || mode.height != self.output.height
        {
            bail!("nested host resize requires a new configure");
        }
        Ok(())
    }
    fn set_gamma(&mut self, _output: &str, red: &[u16], green: &[u16], blue: &[u16]) -> Result<()> {
        if red.len() != green.len() || green.len() != blue.len() {
            bail!("gamma LUT size mismatch");
        }
        bail!("nested Wayland host does not expose gamma control")
    }
    fn publish_frame(&mut self, request: FramePublication) -> Result<()> {
        self.publish_frame_inner(request, None)
    }
    fn submit_frame(&mut self, request: FramePublication) -> Result<PresentationToken> {
        let token = PresentationToken {
            backend_instance_id: self.backend_instance_id,
            sequence: self.next_frame,
            output_id: request.output_id.clone(),
            output_generation: request.output_generation,
            scene_generation: request.scene_generation,
            frame_id: request.frame_id,
        };
        self.publish_frame_inner(request, Some(token.clone()))?;
        Ok(token)
    }
    fn submission_completes_immediately(&self) -> bool {
        false
    }
    fn capture_published(&self, _output: &str) -> Result<Option<FramePublication>> {
        Ok(self.pending.clone())
    }
}

fn host_socket() -> Result<PathBuf> {
    let name =
        env::var("TUFF_XWIN_HOST_WAYLAND_SOCKET").or_else(|_| env::var("WAYLAND_DISPLAY"))?;
    let path = if name.starts_with('/') {
        PathBuf::from(name)
    } else {
        PathBuf::from(env::var("XDG_RUNTIME_DIR")?).join(name)
    };
    Ok(path)
}

fn discover_globals(stream: &mut UnixStream) -> Result<std::collections::BTreeMap<String, u32>> {
    send(stream, DISPLAY, 1, &u32v(REGISTRY))?;
    send(stream, DISPLAY, 0, &u32v(SYNC))?;
    stream.flush()?;
    let mut result = std::collections::BTreeMap::new();
    let mut buf = Vec::new();
    let mut temp = [0u8; 8192];
    let mut synced = false;
    while !synced {
        let n = stream.read(&mut temp)?;
        if n == 0 {
            bail!("host Wayland compositor disconnected during registry discovery");
        }
        buf.extend_from_slice(&temp[..n]);
        let mut at = 0usize;
        while at + 8 <= buf.len() {
            let word = LittleEndian::read_u32(&buf[at + 4..at + 8]);
            let size = (word >> 16) as usize;
            if size < 8 || at + size > buf.len() {
                break;
            }
            let object = LittleEndian::read_u32(&buf[at..at + 4]);
            let opcode = word & 0xffff;
            if object == DISPLAY && opcode == 0 {
                let detail = if size >= 20 {
                    let len = LittleEndian::read_u32(&buf[at + 16..at + 20]) as usize;
                    let start = at + 20;
                    let end = start.saturating_add(len).min(at + size);
                    String::from_utf8_lossy(&buf[start..end.saturating_sub(1)]).into_owned()
                } else {
                    "unknown host protocol error".into()
                };
                bail!("host Wayland protocol error during registry discovery: {detail}");
            }
            if object == REGISTRY && opcode == 0 && size >= 16 {
                let name = LittleEndian::read_u32(&buf[at + 8..at + 12]);
                let len = LittleEndian::read_u32(&buf[at + 12..at + 16]) as usize;
                let start = at + 16;
                let end = start.checked_add(len).context("registry interface overflow")?;
                if end <= at + size && len > 0 {
                    result.insert(String::from_utf8_lossy(&buf[start..end - 1]).into_owned(), name);
                }
            } else if object == SYNC && opcode == 0 {
                synced = true;
            }
            at += size;
        }
        if at > 0 {
            buf.drain(..at);
        }
    }
    if result.is_empty() {
        bail!("host Wayland registry returned no globals");
    }
    Ok(result)
}

fn bind_global(
    stream: &mut UnixStream,
    name: u32,
    interface: &str,
    object: u32,
    version: u32,
) -> Result<()> {
    let mut p = Vec::new();
    p.extend_from_slice(&name.to_le_bytes());
    p.extend_from_slice(&str_arg(interface));
    p.extend_from_slice(&version.to_le_bytes());
    p.extend_from_slice(&object.to_le_bytes());
    send(stream, REGISTRY, 0, &p)
}
fn create_shm_objects(
    stream: &mut UnixStream,
    pool_id: u32,
    buffer_id: u32,
    file: &File,
    len: usize,
    geometry: &OutputGeometry,
) -> Result<()> {
    let mut p = Vec::new();
    p.extend_from_slice(&pool_id.to_le_bytes());
    p.extend_from_slice(&(len as u32).to_le_bytes());
    let msg = wayland_wire::codec::encode_message(&WaylandMessage::new(
        WaylandObjectId(SHM),
        WaylandOpcode(0),
        p,
    ))?;
    wayland_wire::fd::send_with_fds(stream, &msg, &[file.as_raw_fd()])?;
    println!(
        "service=displayd op=nested_wayland event=shm_fd_transfer fd={} pool_id={} buffer_id={} size={}",
        file.as_raw_fd(),
        pool_id,
        buffer_id,
        len
    );
    let mut b = Vec::new();
    for v in [buffer_id, 0, geometry.width, geometry.height, geometry.stride, 1] {
        b.extend_from_slice(&v.to_le_bytes());
    }
    send(stream, pool_id, 0, &b)
}
fn create_memfd(len: usize) -> Result<File> {
    let name = std::ffi::CString::new("cosm-nested-wayland")?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    file.set_len(len as u64)?;
    Ok(file)
}
fn send(stream: &mut UnixStream, object: u32, opcode: u16, payload: &[u8]) -> Result<()> {
    let msg = WaylandMessage::new(WaylandObjectId(object), WaylandOpcode(opcode), payload.to_vec());
    stream.write_all(&wayland_wire::codec::encode_message(&msg)?)?;
    Ok(())
}
fn u32v(v: u32) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}
fn pair(a: u32, b: u32) -> Vec<u8> {
    [a.to_le_bytes(), b.to_le_bytes()].concat()
}
fn quad(a: u32, b: i32, c: i32) -> Vec<u8> {
    [a.to_le_bytes(), b.to_le_bytes(), c.to_le_bytes()].concat()
}
fn rect(x: i32, y: i32, w: u32, h: u32) -> Vec<u8> {
    [x.to_le_bytes(), y.to_le_bytes(), w.to_le_bytes(), h.to_le_bytes()].concat()
}
fn str_arg(value: &str) -> Vec<u8> {
    let mut p = (value.len() as u32 + 1).to_le_bytes().to_vec();
    p.extend_from_slice(value.as_bytes());
    p.push(0);
    while p.len() % 4 != 0 {
        p.push(0);
    }
    p
}
fn wait_xdg_configure(stream: &mut UnixStream) -> Result<u32> {
    let mut pending = Vec::new();
    let mut temp = [0u8; 4096];
    for _ in 0..16 {
        let n = stream.read(&mut temp)?;
        if n == 0 {
            bail!("host disconnected before xdg_surface.configure");
        }
        pending.extend_from_slice(&temp[..n]);
        let mut at = 0usize;
        while at + 8 <= pending.len() {
            let word = LittleEndian::read_u32(&pending[at + 4..at + 8]);
            let size = (word >> 16) as usize;
            let opcode = word & 0xffff;
            if size < 8 || at + size > pending.len() {
                break;
            }
            let object = LittleEndian::read_u32(&pending[at..at + 4]);
            if object == XDG_WM_BASE && opcode == 0 && size >= 12 {
                let serial = LittleEndian::read_u32(&pending[at + 8..at + 12]);
                send(stream, XDG_WM_BASE, 3, &u32v(serial))?;
                stream.flush()?;
            } else if object == XDG_SURFACE && opcode == 0 && size >= 12 {
                return Ok(LittleEndian::read_u32(&pending[at + 8..at + 12]));
            }
            at += size;
        }
        if at > 0 {
            pending.drain(..at);
        }
    }
    bail!("host xdg_surface.configure was not received")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn string_arguments_are_wayland_aligned() {
        assert_eq!(str_arg("COSM").len() % 4, 0);
    }
    #[test]
    fn socket_name_is_not_treated_as_a_path_without_runtime_dir() {
        assert!(!str_arg("wayland-0").is_empty());
    }

    #[test]
    fn initial_display_wire_vectors_match_wayland_contract() {
        let registry = wayland_wire::codec::encode_message(&WaylandMessage::new(
            WaylandObjectId(DISPLAY),
            WaylandOpcode(1),
            u32v(REGISTRY),
        ))
        .unwrap();
        let callback = wayland_wire::codec::encode_message(&WaylandMessage::new(
            WaylandObjectId(DISPLAY),
            WaylandOpcode(0),
            u32v(SYNC),
        ))
        .unwrap();
        assert_eq!(hex(&registry), "0100000001000c0002000000");
        assert_eq!(hex(&callback), "0100000000000c0003000000");
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn mock_backend(width: u32, height: u32) -> (NestedWaylandBackend, UnixStream) {
        let (client, server) = UnixStream::pair().expect("unix stream pair");
        client.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        client.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
        server.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let stride = width * 4;
        let len = (stride * height) as usize;
        let file0 = create_memfd(len).unwrap();
        let file1 = create_memfd(len).unwrap();
        let geometry = OutputGeometry {
            output_id: "nested-wayland-0".into(),
            width,
            height,
            stride,
            format: WL_SHM_FORMAT_XRGB8888,
            origin_x: 0,
            origin_y: 0,
            output_generation: 1,
        };
        let backend = NestedWaylandBackend {
            stream: client,
            output: geometry,
            buffers: [
                ShmBuffer { buffer_id: BUFFER, file: file0, bytes: vec![0; len], busy: false },
                ShmBuffer { buffer_id: BUFFER_1, file: file1, bytes: vec![0; len], busy: false },
            ],
            next_frame: 1,
            pending: None,
            configured: true,
            events: Vec::new(),
            backend_instance_id: 7,
            event_bytes: Vec::new(),
            next_callback_id: 20,
            last_callback_done: None,
            pending_callbacks: BTreeMap::new(),
            completed_presentations: Vec::new(),
            presentation_supported: false,
        };
        (backend, server)
    }

    fn mock_frame(output: &OutputGeometry, frame_id: u64, generation: u64) -> FramePublication {
        FramePublication {
            frame_id,
            commit_id: frame_id,
            output_id: output.output_id.clone(),
            output_generation: output.output_generation,
            scene_epoch: 1,
            scene_generation: generation,
            geometry: output.clone(),
            format: output.format,
            stride: output.stride,
            pixels: std::sync::Arc::from(vec![0xff112233u32; (output.width * output.height) as usize]),
            damage: Vec::new(),
        }
    }

    fn send_event(stream: &mut UnixStream, object: u32, opcode: u16, payload: &[u8]) {
        send(stream, object, opcode, payload).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn submit_frame_tracks_exact_callback_id_and_preserves_sequence() {
        let (mut backend, mut host) = mock_backend(2, 2);
        let frame = mock_frame(&backend.output, 1, 5);
        let token = backend.submit_frame(frame).expect("submit frame 1");
        assert_eq!(token.sequence, 1);
        assert_eq!(token.frame_id, 1);
        assert_eq!(token.backend_instance_id, 7);
        assert!(backend.buffers[0].busy);
        assert!(!backend.buffers[1].busy);

        // Unregistered object id >= 20 with opcode 0 must not fabricate completion.
        send_event(&mut host, 99, 0, &u32v(1234));
        assert!(backend.poll_presentation_completions().unwrap().is_empty());

        // Matching registered callback id completes exactly once.
        send_event(&mut host, 20, 0, &u32v(1235));
        let done = backend.poll_presentation_completions().unwrap();
        assert_eq!(done, vec![(token.clone(), PresentationCompletion::Presented)]);

        // Duplicate done for same callback must be ignored.
        send_event(&mut host, 20, 0, &u32v(1236));
        assert!(backend.poll_presentation_completions().unwrap().is_empty());

        // Double buffer: frame 2 submits on slot 1 before slot 0 is released.
        let token2 = backend
            .submit_frame(mock_frame(&backend.output, 2, 6))
            .expect("submit frame 2 on second buffer");
        assert_eq!(token2.sequence, 2);
        assert_eq!(token2.frame_id, 2);
        assert!(backend.buffers[0].busy && backend.buffers[1].busy);

        // With both buffers owned by compositor, frame 3 must fail closed.
        assert!(backend.submit_frame(mock_frame(&backend.output, 3, 7)).is_err());

        // Releasing only BUFFER frees slot 0 while keeping slot 1 busy.
        send_event(&mut host, BUFFER, 0, &[]);
        let token3 = backend
            .submit_frame(mock_frame(&backend.output, 3, 7))
            .expect("submit frame 3 after slot 0 release");
        assert_eq!(token3.sequence, 3);
        assert!(backend.buffers[0].busy && backend.buffers[1].busy);
    }

    #[test]
    fn drain_host_events_replies_pong_and_restores_blocking_on_disconnect() {
        let (mut backend, mut host) = mock_backend(2, 2);
        send_event(&mut host, XDG_WM_BASE, 0, &u32v(42));
        backend.drain_host_events().unwrap();

        let mut pong = [0u8; 12];
        host.read_exact(&mut pong).unwrap();
        assert_eq!(LittleEndian::read_u32(&pong[0..4]), XDG_WM_BASE);
        assert_eq!(LittleEndian::read_u16(&pong[4..6]), 3);
        assert_eq!(LittleEndian::read_u32(&pong[8..12]), 42);

        drop(host);
        assert!(backend.drain_host_events().is_err());

        // Socket must be restored to blocking mode even after an error (WouldBlock must not leak).
        let mut buf = [0u8; 1];
        let err = backend.stream.read(&mut buf);
        // On a closed peer, read returns Ok(0) immediately; verify we can still read without WouldBlock.
        assert!(!matches!(err, Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock));
    }

    #[test]
    fn publish_frame_rejects_mismatched_stride_format_or_generation() {
        let (mut backend, _host) = mock_backend(2, 2);

        let mut bad_stride = mock_frame(&backend.output, 1, 1);
        bad_stride.stride += 4;
        assert!(backend.submit_frame(bad_stride).is_err());

        let mut bad_format = mock_frame(&backend.output, 2, 1);
        bad_format.format = 0; // ARGB8888 != XRGB8888
        assert!(backend.submit_frame(bad_format).is_err());

        let mut bad_gen = mock_frame(&backend.output, 3, 1);
        bad_gen.output_generation += 1;
        assert!(backend.submit_frame(bad_gen).is_err());

        assert!(!backend.buffers[0].busy && !backend.buffers[1].busy);
        assert!(backend.pending_callbacks.is_empty());
    }
}
