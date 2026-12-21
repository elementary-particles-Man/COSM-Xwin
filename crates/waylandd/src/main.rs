#[cfg(target_os = "linux")]
mod xkb_keymap;

use std::{
    env, fs,
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::{
    fs::PermissionsExt,
    io::AsRawFd,
    net::{UnixListener, UnixStream},
};

use anyhow::{Context, Result, bail};
use byteorder::ByteOrder;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{
    Arc, LazyLock, Mutex,
    mpsc::{Receiver, SyncSender, sync_channel},
};
static GLOBAL_REGISTRY: Mutex<Option<SurfaceRegistrySnapshot>> = Mutex::new(None);
static CANONICAL_SCENE: LazyLock<Mutex<CanonicalSceneState>> =
    LazyLock::new(|| Mutex::new(CanonicalSceneState::default()));
static PIXEL_TRANSPORT: LazyLock<Mutex<PixelTransportStore>> =
    LazyLock::new(|| Mutex::new(PixelTransportStore::default()));
static TOPOLOGY_RECEIVER: LazyLock<Mutex<Option<Receiver<TopologyInput>>>> =
    LazyLock::new(|| Mutex::new(None));
static TOPOLOGY_SENDER: LazyLock<Mutex<Option<SyncSender<TopologyInput>>>> =
    LazyLock::new(|| Mutex::new(None));
struct TopologyRegistry {
    clients: BTreeMap<u64, TopologyClientEndpoint>,
    epoch: u64,
    sequence: u64,
    projection: BTreeMap<String, OutputTopologyEntry>,
}

#[derive(Clone)]
struct TopologyClientEndpoint {
    sender: SyncSender<ClientCommand>,
    resync_requested: Arc<AtomicBool>,
}
static TOPOLOGY_REGISTRY: LazyLock<(Mutex<TopologyRegistry>, std::sync::Condvar)> =
    LazyLock::new(|| {
        (
            Mutex::new(TopologyRegistry {
                clients: BTreeMap::new(),
                epoch: 0,
                sequence: 0,
                projection: BTreeMap::new(),
            }),
            std::sync::Condvar::new(),
        )
    });
static ACTIVE_TOPOLOGY_CONSUMERS: AtomicU64 = AtomicU64::new(0);
static ACTIVE_PRODUCTION_WAYLAND_CLIENTS: AtomicUsize = AtomicUsize::new(0);
static SCENE_COMMIT_GATE: LazyLock<(Mutex<bool>, std::sync::Condvar)> =
    LazyLock::new(|| (Mutex::new(false), std::sync::Condvar::new()));

#[derive(Debug, Clone)]
#[allow(dead_code)]
enum ClientCommand {
    PhysicalInput { event: PhysicalInputEvent, surface_id: u32 },
    InitialTopology { epoch: u64, sequence: u64, outputs: Vec<OutputTopologyEntry> },
    AddGlobal { epoch: u64, sequence: u64, output: OutputTopologyEntry },
    RemoveGlobal { epoch: u64, sequence: u64, output_id: String, output_generation: u64 },
    ReconfigureOutput { epoch: u64, sequence: u64, output: OutputTopologyEntry },
    RecalculateMembership { epoch: u64, sequence: u64 },
    TopologyReset { epoch: u64, sequence: u64 },
    Disconnect { epoch: u64, sequence: u64 },
}

const TOPOLOGY_DELTA_BUFFER_LIMIT: usize = 32;
const TOPOLOGY_QUEUE_CAPACITY: usize = 64;
const SNAPSHOT_RETRY_LIMIT: u8 = 3;

const MAX_SCENE_SURFACES: usize = 4096;
const MAX_SCENE_PIXEL_PAYLOADS: usize = MAX_SCENE_SURFACES;
const MAX_SCENE_PIXEL_BYTES: usize = 256 * 1024 * 1024;
const MAX_SINGLE_PIXEL_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_PENDING_FRAME_CALLBACKS: usize = 4096;
const MAX_PENDING_PRESENTATION_FEEDBACKS: usize = 4096;
const MAX_PRODUCTION_WAYLAND_CLIENTS: usize = 256;
const MAX_PENDING_WAYLAND_FDS: usize = 64;
const MAX_WAYLAND_CLIENT_RECEIVE_BYTES: usize = wayland_wire::codec::MAX_WIRE_MESSAGE_BYTES + 4096;
const SIMD_COPY_THRESHOLD: usize = 512;
const IPC_SCENE_IO_TIMEOUT: Duration = Duration::from_secs(30);
const IPC_CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(5);
const TOPOLOGY_RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const TOPOLOGY_RECONNECT_MAX: Duration = Duration::from_millis(2000);
const SCENE_RETRY_INITIAL: Duration = Duration::from_millis(250);
const SCENE_RETRY_MAX: Duration = Duration::from_millis(2000);
const WAYLAND_CLIENT_POLL_TIMEOUT_MS: i32 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SceneResourceUsage {
    surfaces: usize,
    pixel_payloads: usize,
    pixel_bytes: usize,
}

fn scene_resource_usage(
    surfaces: &[SurfaceSnapshot],
    pixel_payloads: &[PixelTransportPayload],
) -> SceneResourceUsage {
    SceneResourceUsage {
        surfaces: surfaces.len(),
        pixel_payloads: pixel_payloads.len(),
        pixel_bytes: pixel_payloads
            .iter()
            .fold(0usize, |total, payload| total.saturating_add(payload.pixels.len())),
    }
}

fn validate_scene_budget(
    surfaces: &[SurfaceSnapshot],
    pixel_payloads: &[PixelTransportPayload],
) -> Result<SceneResourceUsage> {
    let usage = scene_resource_usage(surfaces, pixel_payloads);

    if usage.surfaces > MAX_SCENE_SURFACES {
        bail!("scene surface budget exceeded: {} > {}", usage.surfaces, MAX_SCENE_SURFACES);
    }
    if usage.pixel_payloads > MAX_SCENE_PIXEL_PAYLOADS {
        bail!(
            "scene PixelTransport payload budget exceeded: {} > {}",
            usage.pixel_payloads,
            MAX_SCENE_PIXEL_PAYLOADS
        );
    }

    let mut surface_ids = std::collections::BTreeSet::new();
    let mut surface_handles = std::collections::BTreeSet::new();
    for surface in surfaces {
        if surface.id.is_empty() || !surface_ids.insert(surface.id.as_str()) {
            bail!("scene contains empty or duplicate surface identity");
        }
        if let Some(handle) = surface.pixel_transport.as_ref() {
            let key = (
                handle.client_id,
                handle.surface_id.clone(),
                handle.buffer_generation,
                handle.scene_generation,
            );
            if !surface_handles.insert(key) {
                bail!("duplicate PixelTransport surface handle for {}", surface.id);
            }
        }
    }
    let mut payload_handles = std::collections::BTreeSet::new();

    for payload in pixel_payloads {
        if payload.pixels.len() > MAX_SINGLE_PIXEL_PAYLOAD_BYTES {
            bail!(
                "single PixelTransport payload budget exceeded: {} > {} for {}",
                payload.pixels.len(),
                MAX_SINGLE_PIXEL_PAYLOAD_BYTES,
                payload.handle.surface_id
            );
        }

        let expected_len = (payload.stride as usize)
            .checked_mul(payload.height as usize)
            .ok_or_else(|| anyhow::anyhow!("PixelTransport payload dimensions overflow"))?;
        if expected_len != payload.pixels.len() {
            bail!(
                "PixelTransport payload size mismatch for {}: bytes={} expected={}",
                payload.handle.surface_id,
                payload.pixels.len(),
                expected_len
            );
        }
        if payload.width > 0 && payload.stride < payload.width.saturating_mul(4) {
            bail!(
                "PixelTransport stride too small for {}: stride={} width={}",
                payload.handle.surface_id,
                payload.stride,
                payload.width
            );
        }

        let key = (
            payload.handle.client_id,
            payload.handle.surface_id.clone(),
            payload.handle.buffer_generation,
            payload.handle.scene_generation,
        );
        if !payload_handles.insert(key.clone()) {
            bail!("duplicate PixelTransport payload handle for {}", payload.handle.surface_id);
        }
        if !surface_handles.contains(&key) {
            bail!("orphan PixelTransport payload for {}", payload.handle.surface_id);
        }
    }

    if !surface_handles.is_subset(&payload_handles) {
        bail!("canonical surface references PixelTransport payload that is not attached");
    }

    if usage.pixel_bytes > MAX_SCENE_PIXEL_BYTES {
        bail!(
            "scene PixelTransport byte budget exceeded: {} > {}",
            usage.pixel_bytes,
            MAX_SCENE_PIXEL_BYTES
        );
    }

    Ok(usage)
}

fn copy_bytes_accel(src: &[u8]) -> Vec<u8> {
    let mut dst = vec![0u8; src.len()];
    if src.is_empty() {
        return dst;
    }

    #[cfg(target_arch = "x86_64")]
    {
        let simd_disabled = env::var_os("TUFF_XWIN_DISABLE_SIMD").is_some()
            || env::var_os("TUFF_XWIN_DISABLE_ACCEL").is_some();
        if !simd_disabled
            && src.len() >= SIMD_COPY_THRESHOLD
            && std::arch::is_x86_feature_detected!("avx2")
        {
            unsafe {
                copy_bytes_avx2(src, &mut dst);
            }
            return dst;
        }
    }

    dst.copy_from_slice(src);
    dst
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn copy_bytes_avx2(src: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_storeu_si256};

    debug_assert_eq!(src.len(), dst.len());
    let mut offset = 0usize;

    while offset + 128 <= src.len() {
        for lane in [0usize, 32, 64, 96] {
            let value =
                unsafe { _mm256_loadu_si256(src.as_ptr().add(offset + lane).cast::<__m256i>()) };
            unsafe {
                _mm256_storeu_si256(dst.as_mut_ptr().add(offset + lane).cast::<__m256i>(), value);
            }
        }
        offset += 128;
    }

    while offset + 32 <= src.len() {
        let value = unsafe { _mm256_loadu_si256(src.as_ptr().add(offset).cast::<__m256i>()) };
        unsafe { _mm256_storeu_si256(dst.as_mut_ptr().add(offset).cast::<__m256i>(), value) };
        offset += 32;
    }

    if offset < src.len() {
        dst[offset..].copy_from_slice(&src[offset..]);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResyncState {
    Streaming,
    SnapshotPending,
    SnapshotApplying,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResyncReason {
    Reset,
    SnapshotRequired,
    SequenceGap,
    StreamOverflow,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum TopologyInput {
    Event(DisplayEvent),
    SubscriptionSnapshot {
        epoch: u64,
        sequence: u64,
        outputs: Vec<OutputTopologyEntry>,
    },
    SubscriptionLost {
        reason: String,
    },
    Overflow,
    SnapshotResult {
        resync_generation: u64,
        result: std::result::Result<(u64, u64, Vec<OutputTopologyEntry>), String>,
    },
}
static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);
static PHYSICAL_INPUT_AUTHORITY: LazyLock<Mutex<Option<(u32, u64)>>> =
    LazyLock::new(|| Mutex::new(None));
use tempfile::NamedTempFile;
use vulkan_backend::{
    VulkanBackend, VulkanBackendConfig, VulkanBatchSubmission, VulkanWorkloadClass,
};
use waybroker_common::{
    CommitTarget, DisplayCommand, DisplayEvent, FocusTarget, ImeBridgeMode, ImeCommand, ImeEvent,
    ImeStatus, IpcEnvelope, MessageKind, OutputMode, OutputTopologyDelta, OutputTopologyEntry,
    OutputTopologyTransition, PhysicalInputEvent, PixelTransportHandle, PixelTransportPayload,
    PixelTransportStore, ServiceBanner, ServiceEndpoint, ServiceRole, ServiceStream,
    SurfacePlacement, SurfaceRegistrySnapshot, SurfaceSnapshot, WaylandCommand, WaylandEvent,
    WaylandSelectionHandoff, WaylandSelectionState, WaylandSurfaceRole, WaylandSurfaceState,
    accel::global_accel_policy, bind_service_socket, connect_service_socket, ensure_runtime_dir,
    is_recoverable_accept_error, now_unix_timestamp, read_ipc_envelope, send_ipc_display_command,
    send_ipc_envelope, session_artifact_path, validate_session_instance_id,
};

fn run_wire_headless_test() -> Result<()> {
    use byteorder::{ByteOrder, LittleEndian};
    use wayland_wire::{WaylandMessage, WaylandObjectId, WaylandOpcode, core::HeadlessWireCore};

    println!("service=waylandd op=wire_headless_test event=begin");
    let mut core = HeadlessWireCore::default();

    // 1. Get Registry
    let mut payload = vec![0u8; 4];
    LittleEndian::write_u32(&mut payload[0..4], 2);
    core.dispatch(WaylandMessage::new(WaylandObjectId::DISPLAY, WaylandOpcode(1), payload))
        .map_err(|e| anyhow::anyhow!(e))?;

    // 2. Bind wl_compositor (assume name 1)
    // Signature: name (u32), interface (string), version (u32), id (new_id)
    let mut bind_payload = vec![0u8; 4 + 4 + 16 + 4 + 4];
    LittleEndian::write_u32(&mut bind_payload[0..4], 1); // name
    LittleEndian::write_u32(&mut bind_payload[4..8], 14); // interface len "wl_compositor\0"
    bind_payload[8..22].copy_from_slice(b"wl_compositor\0");
    LittleEndian::write_u32(&mut bind_payload[24..28], 4); // version
    LittleEndian::write_u32(&mut bind_payload[28..32], 3); // new_id
    core.dispatch(WaylandMessage::new(WaylandObjectId(2), WaylandOpcode(0), bind_payload))
        .map_err(|e| anyhow::anyhow!(e))?;

    // 3. Create Surface
    let mut surf_payload = vec![0u8; 4];
    LittleEndian::write_u32(&mut surf_payload[0..4], 4);
    core.dispatch(WaylandMessage::new(WaylandObjectId(3), WaylandOpcode(0), surf_payload))
        .map_err(|e| anyhow::anyhow!(e))?;

    // 4. Commit
    core.dispatch(WaylandMessage::new(WaylandObjectId(4), WaylandOpcode(6), vec![]))
        .map_err(|e| anyhow::anyhow!(e))?;

    while let Some(ev) = core.pop_event() {
        println!(
            "service=waylandd op=wire_headless_test event=pop_event object_id={} opcode={} size={}",
            ev.header.object_id.0, ev.header.opcode.0, ev.header.size
        );
    }

    println!(
        "service=waylandd op=wire_headless_test event=success surface_count={}",
        core.surfaces.surfaces.len()
    );
    Ok(())
}

const DEFAULT_SESSION_INSTANCE_ID: &str = "default-single-session";

#[derive(Debug, Clone)]
struct ImeRuntimeState {
    bridge_mode: ImeBridgeMode,
    focused_surface_id: Option<String>,
    preedit_active: bool,
    commit_count: u64,
    cursor_rect: Option<waybroker_common::Rect>,
    surrounding_text: Option<String>,
    surrounding_cursor: u32,
    content_purpose: u32,
}

impl Default for ImeRuntimeState {
    fn default() -> Self {
        Self {
            bridge_mode: ImeBridgeMode::Disabled,
            focused_surface_id: None,
            preedit_active: false,
            commit_count: 0,
            cursor_rect: None,
            surrounding_text: None,
            surrounding_cursor: 0,
            content_purpose: 0,
        }
    }
}

impl ImeRuntimeState {
    fn status(&self) -> ImeStatus {
        ImeStatus {
            bridge_mode: self.bridge_mode,
            focused_surface_id: self.focused_surface_id.clone(),
            preedit_active: self.preedit_active,
            commit_count: self.commit_count,
            cursor_rect: self.cursor_rect,
            surrounding_text: self.surrounding_text.clone(),
            surrounding_cursor: self.surrounding_cursor,
            content_purpose: self.content_purpose,
        }
    }
}

trait ImeBackend {
    fn set_cursor_rect(&mut self, rect: waybroker_common::Rect);
    fn set_surrounding_text(&mut self, text: &str, cursor: u32, anchor: u32);
    fn set_content_type(&mut self, hint: u32, purpose: u32);
    fn clear_focus(&mut self);
    fn focus_surface(&mut self, surface_id: &str);
}

struct FakeImeBackend;

impl ImeBackend for FakeImeBackend {
    fn set_cursor_rect(&mut self, _rect: waybroker_common::Rect) {}
    fn set_surrounding_text(&mut self, _text: &str, _cursor: u32, _anchor: u32) {}
    fn set_content_type(&mut self, _hint: u32, _purpose: u32) {}
    fn clear_focus(&mut self) {}
    fn focus_surface(&mut self, _surface_id: &str) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DnDStatus {
    Inactive,
    Dragging,
    Dropped,
}

#[derive(Debug, Clone)]
struct DnDState {
    status: DnDStatus,
    source_id: Option<String>,
    origin_surface_id: Option<String>,
    target_surface_id: Option<String>,
    x: f64,
    y: f64,
    mime_types: Vec<String>,
}

impl Default for DnDState {
    fn default() -> Self {
        Self {
            status: DnDStatus::Inactive,
            source_id: None,
            origin_surface_id: None,
            target_surface_id: None,
            x: 0.0,
            y: 0.0,
            mime_types: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct DataPayloadRegistry {
    dnd: DnDState,
    fake_buffers: std::collections::HashMap<(String, String), Vec<u8>>, // (source_id, mime_type) -> data
}

#[tokio::main]
async fn main() -> Result<()> {
    let config = Config::from_args(env::args().skip(1))?;
    let banner = ServiceBanner::new(
        ServiceRole::Waylandd,
        "wayland endpoint, client lifecycle, clipboard core",
    );
    println!("{}", banner.render());

    if let Some(check_socket) = config.check_readiness.as_ref() {
        let socket_path = resolve_wayland_display_path(check_socket)?;
        match run_readiness_check(&socket_path) {
            Ok(_) => {
                println!("service=waylandd op=readiness_check event=success");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("service=waylandd op=readiness_check event=failure reason={:?}", e);
                std::process::exit(1);
            }
        }
    }

    if config.smoke_check {
        match run_smoke_check() {
            Ok(_) => {
                println!("service=waylandd op=smoke_check event=success");
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("service=waylandd op=smoke_check event=failure reason={:?}", e);
                std::process::exit(1);
            }
        }
    }

    let vulkan = if config.use_vulkan && global_accel_policy().prefers_vulkan() {
        let backend = VulkanBackend::new(VulkanBackendConfig::default());
        let caps = backend.initialize();
        println!(
            "service=waylandd op=vulkan_init event=success driver={} device={}",
            caps.driver_name, caps.device_name
        );
        Some(backend)
    } else {
        None
    };

    if let Some(socket_path) = config.wire_test_socket.as_ref() {
        println!("service=waylandd op=wire_test_socket event=begin path={}", socket_path.display());
        println!(
            "service=waylandd info=\"this is an isolated test socket, NOT for production use\""
        );
        let mut server =
            wayland_wire::server::WireServer::new(wayland_wire::server::WireServerConfig {
                socket_path: socket_path.clone(),
            })?;
        server.run_once()?;
        return Ok(());
    }

    if config.wire_headless_test {
        run_wire_headless_test()?;
        return Ok(());
    }

    if config.serve_ipc {
        let mut registry = load_surface_registry(config.registry_path.as_ref())?;
        {
            let mut global = GLOBAL_REGISTRY.lock().unwrap();
            *global = Some(registry.clone());
        }
        let mut ime_state = ImeRuntimeState::default();
        let mut data_payloads = DataPayloadRegistry::default();
        write_surface_registry_artifact(&registry, &config.session_instance_id)?;
        log_surface_registry(&registry);

        if config.print_registry {
            println!("{}", serde_json::to_string_pretty(&registry)?);
        }

        match query_output_inventory() {
            Ok(outputs) => println!("waylandd displayd_outputs={}", format_outputs(&outputs)),
            Err(err) if config.require_displayd => {
                return Err(err).context("failed to query output inventory before serving IPC");
            }
            Err(err) => println!("waylandd displayd_state=unreachable reason={err}"),
        }

        let mut ime_backend = FakeImeBackend;
        serve_ipc(
            &config,
            &mut registry,
            &mut ime_state,
            &mut ime_backend,
            &mut data_payloads,
            vulkan.as_ref(),
        )
        .await?;
        return Ok(());
    }

    match query_output_inventory() {
        Ok(outputs) => println!("waylandd displayd_outputs={}", format_outputs(&outputs)),
        Err(err) if config.require_displayd => return Err(err),
        Err(err) => println!("waylandd displayd_state=unreachable reason={err}"),
    }

    if config.print_registry {
        let registry = load_surface_registry(config.registry_path.as_ref())?;
        log_surface_registry(&registry);
        println!("{}", serde_json::to_string_pretty(&registry)?);
    }

    Ok(())
}

#[derive(Debug, Clone, Default)]
struct Config {
    require_displayd: bool,
    serve_ipc: bool,
    serve_once: bool,
    print_registry: bool,
    registry_path: Option<PathBuf>,
    bind_wayland_display: Option<String>,
    use_vulkan: bool,
    session_instance_id: String,
    scene_epoch: u64,
    wire_headless_test: bool,
    wire_test_socket: Option<PathBuf>,
    diagnostic_only: bool,
    production: bool,
    headless_socket: Option<PathBuf>,
    check_readiness: Option<String>,
    smoke_check: bool,
}

impl Config {
    fn from_args(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let mut config = Self {
            session_instance_id: DEFAULT_SESSION_INSTANCE_ID.to_string(),
            scene_epoch: generate_scene_epoch(),
            diagnostic_only: true,
            ..Self::default()
        };
        // waylandd currently tracks protocol/state; GPU scene work is owned by
        // compd/displayd until a real buffer import path is available here.

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--require-displayd" => config.require_displayd = true,
                "--serve-ipc" => config.serve_ipc = true,
                "--once" => config.serve_once = true,
                "--print-registry" => config.print_registry = true,
                "--vulkan" => config.use_vulkan = true,
                "--no-vulkan" => config.use_vulkan = false,
                "--wire-headless-test" => config.wire_headless_test = true,
                "--wire-test-socket" => {
                    let path = args.next().context("--wire-test-socket requires a path")?;
                    let path = PathBuf::from(path);
                    let path_str = path.to_string_lossy();
                    if path_str.contains("/run/user")
                        || path_str.contains("waybroker")
                        || path_str.contains("XDG_RUNTIME_DIR")
                    {
                        bail!("Forbidden socket path for --wire-test-socket: {}", path_str);
                    }
                    config.wire_test_socket = Some(path);
                }
                "--session-instance-id" => {
                    config.session_instance_id =
                        args.next().context("--session-instance-id requires an id")?;
                }
                "--registry" => {
                    let path = args.next().context("--registry requires a path")?;
                    config.registry_path = Some(PathBuf::from(path));
                }
                "--bind-wayland-display" => {
                    config.bind_wayland_display =
                        Some(args.next().context("--bind-wayland-display requires a socket name")?);
                }
                "--diagnostic-only" => {
                    config.diagnostic_only = true;
                    config.production = false;
                }
                "--production" => {
                    config.production = true;
                    config.diagnostic_only = false;
                }
                "--headless-socket" => {
                    config.headless_socket = Some(PathBuf::from(
                        args.next().context("--headless-socket requires a path")?,
                    ));
                }
                "--check-readiness" => {
                    config.check_readiness = Some(
                        args.next().context("--check-readiness requires a socket name or path")?,
                    );
                }
                "--smoke-check" => {
                    config.smoke_check = true;
                }
                "--help" | "-h" => {
                    println!(
                        "usage: waylandd [--require-displayd] [--serve-ipc] [--once] [--print-registry] [--registry PATH] [--bind-wayland-display NAME] [--vulkan|--no-vulkan] [--session-instance-id ID] [--wire-headless-test] [--wire-test-socket PATH] [--diagnostic-only] [--production] [--headless-socket PATH] [--check-readiness SOCKET] [--smoke-check]"
                    );
                    std::process::exit(0);
                }
                _ => bail!("unknown argument: {arg}"),
            }
        }

        if !validate_session_instance_id(&config.session_instance_id) {
            bail!("invalid --session-instance-id: {}", config.session_instance_id);
        }
        Ok(config)
    }
}

async fn serve_ipc(
    config: &Config,
    registry: &mut SurfaceRegistrySnapshot,
    ime_state: &mut ImeRuntimeState,
    ime_backend: &mut dyn ImeBackend,
    data_payloads: &mut DataPayloadRegistry,
    vulkan: Option<&VulkanBackend>,
) -> Result<()> {
    if config.production {
        start_topology_subscription().context("failed to start displayd topology subscription")?;
        start_topology_supervisor();
    }
    let _wayland_display = if let Some(name) = config.bind_wayland_display.as_deref() {
        Some(bind_wayland_display_socket_ext(name, config.production, config.scene_epoch)?)
    } else if let Some(path) = config.headless_socket.as_ref() {
        Some(bind_wayland_display_socket_absolute(path, config.production, config.scene_epoch)?)
    } else {
        None
    };

    let listener = bind_service_socket(ServiceRole::Waylandd)?;
    let _socket_guard = SocketGuard::new(listener.endpoint().clone());
    println!("service=waylandd op=listen event=socket_bound path={}", listener.endpoint());

    let mut served = 0usize;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) if is_recoverable_accept_error(&err) => {
                println!("service=waylandd op=accept event=recoverable_error reason=\"{}\"", err);
                continue;
            }
            Err(err) => {
                println!("service=waylandd op=accept event=fatal_error reason=\"{}\"", err);
                return Err(err).context("waylandd IPC accept failed");
            }
        };
        match handle_client(
            stream,
            registry,
            ime_state,
            ime_backend,
            data_payloads,
            vulkan,
            config,
            &config.session_instance_id,
        )
        .await
        {
            Ok(()) => served += 1,
            Err(ClientHandlingError::Client(err)) => {
                println!("service=waylandd op=client event=local_failure reason=\"{}\"", err);
                continue;
            }
            Err(ClientHandlingError::Internal(err)) => {
                return Err(err).context("waylandd IPC internal state failure");
            }
        }

        if config.serve_once {
            break;
        }
    }

    println!("service=waylandd op=terminate event=finished served_requests={served}");
    Ok(())
}

enum ClientHandlingError {
    Client(anyhow::Error),
    Internal(anyhow::Error),
}

#[allow(clippy::too_many_arguments)]
async fn handle_client(
    mut stream: ServiceStream,
    registry: &mut SurfaceRegistrySnapshot,
    ime_state: &mut ImeRuntimeState,
    ime_backend: &mut dyn ImeBackend,
    data_payloads: &mut DataPayloadRegistry,
    vulkan: Option<&VulkanBackend>,
    config: &Config,
    session_instance_id: &str,
) -> std::result::Result<(), ClientHandlingError> {
    stream
        .set_read_timeout(Some(IPC_CLIENT_READ_TIMEOUT))
        .map_err(|err| ClientHandlingError::Client(err.into()))?;
    stream
        .set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))
        .map_err(|err| ClientHandlingError::Client(err.into()))?;
    {
        if let Some(ref global) = *GLOBAL_REGISTRY.lock().unwrap() {
            *registry = global.clone();
        }
    }
    let request: IpcEnvelope = {
        let mut reader = BufReader::new(
            stream.try_clone().map_err(|err| ClientHandlingError::Client(err.into()))?,
        );
        read_ipc_envelope(&mut reader).map_err(ClientHandlingError::Client)?
    };

    if let MessageKind::WaylandCommand(WaylandCommand::InjectPhysicalInput { ref event }) =
        request.kind
    {
        let event = event.clone();
        let response = match verify_physical_input_peer(&stream, &request)
            .and_then(|pid| route_physical_input(&event, pid))
        {
            Ok(()) => WaylandEvent::PhysicalInputQueued { sequence: event.sequence },
            Err(error) => WaylandEvent::Rejected { reason: error.to_string() },
        };
        let envelope = IpcEnvelope::new(
            ServiceRole::Waylandd,
            request.source,
            MessageKind::WaylandEvent(response),
        );
        send_ipc_envelope(&mut stream, &envelope).map_err(ClientHandlingError::Client)?;
        return Ok(());
    }

    let mut candidate = registry.clone();
    let (response, registry_changed) = build_response(
        request,
        &mut candidate,
        ime_state,
        ime_backend,
        data_payloads,
        vulkan,
        config,
    )
    .await;
    if registry_changed {
        write_surface_registry_artifact(&candidate, session_instance_id)
            .map_err(ClientHandlingError::Internal)?;
        *registry = candidate;
        {
            let mut global = GLOBAL_REGISTRY.lock().unwrap();
            *global = Some(registry.clone());
        }
    }
    send_ipc_envelope(&mut stream, &response).map_err(ClientHandlingError::Client)?;
    Ok(())
}

/// Do not trust the envelope's source role as a credential. A production input
/// injection must originate from the real systemd-managed displayd process.
#[cfg(target_os = "linux")]
fn verify_physical_input_peer(stream: &ServiceStream, request: &IpcEnvelope) -> Result<u32> {
    if request.source != ServiceRole::Displayd || request.destination != ServiceRole::Waylandd {
        bail!("physical input requires displayd-to-waylandd routing");
    }
    let (pid, uid) =
        stream.linux_peer_pid_uid()?.context("physical input requires Unix peer credentials")?;
    if uid != unsafe { libc::geteuid() } {
        bail!("physical input caller UID mismatch");
    }
    let executable = fs::read_link(format!("/proc/{pid}/exe"))?;
    if executable.file_name().and_then(|name| name.to_str()) != Some("displayd") {
        bail!("physical input peer is not the displayd binary");
    }
    let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    if !cgroup.lines().any(|line| {
        line.ends_with("/tuff-xwin-displayd.service")
            || line.ends_with("/tuff-xwin-current-session-displayd.service")
    }) {
        bail!("physical input peer is not in an authorized displayd service cgroup");
    }
    Ok(pid)
}

#[cfg(not(target_os = "linux"))]
fn verify_physical_input_peer(_stream: &ServiceStream, _request: &IpcEnvelope) -> Result<u32> {
    bail!("physical input is Linux-only")
}

/// Reuse the compositor-published focus instead of letting an input packet
/// select arbitrary clients or surfaces.
fn route_physical_input(event: &PhysicalInputEvent, pid: u32) -> Result<()> {
    event.validate().map_err(anyhow::Error::msg)?;
    let mut socket = connect_service_socket(ServiceRole::Displayd)?;
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.set_write_timeout(Some(Duration::from_secs(2)))?;
    send_ipc_display_command(
        &mut socket,
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        &DisplayCommand::GetSceneSnapshot { output: None },
    )?;
    let response: IpcEnvelope = read_ipc_envelope(&mut BufReader::new(socket))?;
    if response.source != ServiceRole::Displayd || response.destination != ServiceRole::Waylandd {
        bail!("physical input focus response identity mismatch");
    }
    let snapshot = match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::SceneSnapshot { snapshot: Some(snapshot) }) => {
            snapshot
        }
        _ => bail!("physical input rejected: no authoritative presented scene"),
    };
    let FocusTarget::Surface { id: focus_id } = snapshot.focus else {
        bail!("physical input rejected: compositor has no focused surface");
    };
    if !snapshot.surfaces.iter().any(|surface| surface.id == focus_id && surface.placement.visible)
    {
        bail!("physical input focus is not a visible committed surface");
    }
    let (client_id, surface_id) = {
        let scene = CANONICAL_SCENE.lock().unwrap();
        let mut owner = None;
        for (client_id, surfaces) in &scene.clients {
            if surfaces.iter().any(|surface| surface.id == focus_id && surface.placement.visible) {
                let prefix = format!("client-{client_id}-surface-");
                if let Some(surface) = focus_id.strip_prefix(&prefix) {
                    owner = Some((*client_id, surface.parse::<u32>()?));
                    break;
                }
            }
        }
        owner.context("physical input focus has no active Wayland client")?
    };
    let endpoint = {
        let (lock, _) = &*TOPOLOGY_REGISTRY;
        lock.lock().unwrap().clients.get(&client_id).cloned()
    }
    .context("physical input focus client is disconnected")?;
    {
        let mut authority = PHYSICAL_INPUT_AUTHORITY.lock().unwrap();
        if let Some((previous_pid, previous_sequence)) = *authority {
            if previous_pid == pid && event.sequence <= previous_sequence {
                bail!("physical input event sequence was replayed or reordered");
            }
        }
        endpoint
            .sender
            .try_send(ClientCommand::PhysicalInput { event: event.clone(), surface_id })
            .map_err(|_| anyhow::anyhow!("physical input client queue is full or closed"))?;
        *authority = Some((pid, event.sequence));
    }
    Ok(())
}

async fn build_response(
    request: IpcEnvelope,
    registry: &mut SurfaceRegistrySnapshot,
    ime_state: &mut ImeRuntimeState,
    ime_backend: &mut dyn ImeBackend,
    data_payloads: &mut DataPayloadRegistry,
    vulkan: Option<&VulkanBackend>,
    config: &Config,
) -> (IpcEnvelope, bool) {
    let source = request.source;
    let (response_kind, registry_changed) = match request.kind {
        MessageKind::WaylandCommand(command) if request.destination == ServiceRole::Waylandd => {
            let (event, changed) = handle_wayland_command_with_source(
                source,
                command,
                registry,
                data_payloads,
                vulkan,
                config,
            )
            .await;
            (MessageKind::WaylandEvent(event), changed)
        }
        MessageKind::ImeCommand(command) if request.destination == ServiceRole::Waylandd => {
            if let Some(rejected) = authorize_ime_command(source, &command) {
                (MessageKind::ImeEvent(rejected), false)
            } else {
                let event = handle_ime_command(command, ime_state, ime_backend);
                (MessageKind::ImeEvent(event), false)
            }
        }
        MessageKind::WaylandCommand(_) | MessageKind::ImeCommand(_) => (
            MessageKind::WaylandEvent(WaylandEvent::Rejected {
                reason: format!(
                    "waylandd received message addressed to {}",
                    request.destination.as_str()
                ),
            }),
            false,
        ),
        other => (
            MessageKind::WaylandEvent(WaylandEvent::Rejected {
                reason: format!("waylandd does not handle {other:?}"),
            }),
            false,
        ),
    };

    (IpcEnvelope::new(ServiceRole::Waylandd, source, response_kind), registry_changed)
}

fn handle_ime_command(
    command: ImeCommand,
    state: &mut ImeRuntimeState,
    backend: &mut dyn ImeBackend,
) -> ImeEvent {
    match command {
        ImeCommand::GetImeStatus => ImeEvent::Status { status: state.status() },
        ImeCommand::SetImeBridgeMode { mode } => {
            state.bridge_mode = mode;
            println!("service=waylandd op=ime_bridge_mode event=changed mode={:?}", mode);
            ImeEvent::BridgeModeChanged { mode }
        }
        ImeCommand::FocusTextSurface { surface_id } => {
            state.focused_surface_id = Some(surface_id.clone());
            backend.focus_surface(&surface_id);
            println!("service=waylandd op=ime_focus event=changed surface_id={}", surface_id);
            ImeEvent::TextFocusChanged { surface_id: Some(surface_id) }
        }
        ImeCommand::ClearTextFocus => {
            state.focused_surface_id = None;
            state.preedit_active = false; // also clear preedit on defocus
            backend.clear_focus();
            println!("service=waylandd op=ime_focus event=cleared");
            ImeEvent::TextFocusChanged { surface_id: None }
        }
        ImeCommand::CommitString { text } => {
            state.commit_count = state.commit_count.saturating_add(1);
            state.preedit_active = false;
            println!("service=waylandd op=ime_commit_string event=committed");
            ImeEvent::StringCommitted { text }
        }
        ImeCommand::PreeditString { text, cursor_begin, cursor_end } => {
            state.preedit_active = !text.is_empty();
            println!("service=waylandd op=ime_preedit_string event=updated");
            ImeEvent::PreeditUpdated { text, cursor_begin, cursor_end }
        }
        ImeCommand::DeleteSurroundingText { before_length, after_length } => {
            println!("service=waylandd op=ime_delete_surrounding_text event=deleted");
            ImeEvent::SurroundingTextDeleted { before_length, after_length }
        }
        ImeCommand::SetCursorRect { x, y, width, height } => {
            let rect = waybroker_common::Rect { x, y, width, height };
            state.cursor_rect = Some(rect);
            backend.set_cursor_rect(rect);
            println!("service=waylandd op=ime_cursor_rect event=updated");
            ImeEvent::CursorRectChanged { rect }
        }
        ImeCommand::SetSurroundingText { text, cursor, anchor } => {
            state.surrounding_text = Some(text.clone());
            state.surrounding_cursor = cursor;
            backend.set_surrounding_text(&text, cursor, anchor);
            println!("service=waylandd op=ime_surrounding_text event=updated");
            ImeEvent::SurroundingTextChanged { text, cursor, anchor }
        }
        ImeCommand::SetContentType { hint, purpose } => {
            state.content_purpose = purpose;
            backend.set_content_type(hint, purpose);
            println!("service=waylandd op=ime_content_type event=updated");
            ImeEvent::ContentTypeChanged { hint, purpose }
        }
    }
}

fn client_profile_for_role(role: ServiceRole) -> xwin_sec::ClientProfile {
    match role {
        ServiceRole::Displayd => xwin_sec::ClientProfile::system_app("displayd", "cosm.displayd"),
        ServiceRole::Sessiond => xwin_sec::ClientProfile::system_app("sessiond", "cosm.sessiond"),
        ServiceRole::Lockd => xwin_sec::ClientProfile::system_app("lockd", "cosm.lockd"),
        ServiceRole::Watchdog => xwin_sec::ClientProfile::system_app("watchdog", "cosm.watchdog"),
        ServiceRole::Compd => xwin_sec::ClientProfile::native_app("compd", "cosm.compd"),
        ServiceRole::Waylandd => xwin_sec::ClientProfile::native_app("waylandd", "cosm.waylandd"),
        ServiceRole::X11Bridge => xwin_sec::browser_hostile_client("x11bridge", "cosm.x11bridge"),
    }
}

fn authorize_ime_command(source: ServiceRole, command: &ImeCommand) -> Option<ImeEvent> {
    if matches!(command, ImeCommand::GetImeStatus) {
        return None;
    }
    if matches!(
        source,
        ServiceRole::Waylandd | ServiceRole::Displayd | ServiceRole::Sessiond | ServiceRole::Compd
    ) {
        return None;
    }
    Some(ImeEvent::Rejected {
        reason: format!(
            "{}: ime command denied for {}",
            xwin_sec::DecisionReason::ImeCrossWindowDenied.code(),
            source.as_str()
        ),
    })
}

fn authorize_wayland_command(
    source: ServiceRole,
    command: &WaylandCommand,
) -> Option<WaylandEvent> {
    use xwin_sec::{
        BrowserSecurityPolicy, CapabilityGrant, GrantLifetime, GrantScope, PolicyContext,
        SecurityDecision, SecurityPolicy, XwinCapability,
    };

    let (capability, scope) = match command {
        WaylandCommand::ApplySelectionHandoff { .. } | WaylandCommand::WriteData { .. } => {
            let profile = client_profile_for_role(source);
            (XwinCapability::WriteClipboard, GrantScope::App(profile.app_id))
        }
        WaylandCommand::ReadData { .. } => {
            let profile = client_profile_for_role(source);
            (XwinCapability::ReadClipboard, GrantScope::App(profile.app_id))
        }
        WaylandCommand::StartDrag { .. } => {
            let profile = client_profile_for_role(source);
            (XwinCapability::SendDroppedData, GrantScope::App(profile.app_id))
        }
        WaylandCommand::DragEnter { .. }
        | WaylandCommand::DragMotion { .. }
        | WaylandCommand::DragDrop
        | WaylandCommand::DragLeave
        | WaylandCommand::DragCancel => {
            let profile = client_profile_for_role(source);
            (XwinCapability::ReceiveDroppedData, GrantScope::App(profile.app_id))
        }
        WaylandCommand::CaptureOutput { output }
        | WaylandCommand::StartRecord { output, .. }
        | WaylandCommand::StopRecord { output } => (
            XwinCapability::RequestScreenCapture,
            GrantScope::VisibleSurface(output.as_str().into()),
        ),
        WaylandCommand::GetSurfaceRegistry => (
            XwinCapability::ReadOtherSurface,
            GrantScope::Surface("registry".into()),
        ),
        WaylandCommand::InjectRelativePointerMotion { surface_id, .. } => {
            if matches!(
                source,
                ServiceRole::Waylandd
                    | ServiceRole::Displayd
                    | ServiceRole::Sessiond
                    | ServiceRole::Compd
            ) {
                return None;
            }
            return Some(WaylandEvent::Rejected {
                reason: format!(
                    "{}: relative pointer injection denied for {} on {}",
                    xwin_sec::DecisionReason::GlobalInputDenied.code(),
                    source.as_str(),
                    surface_id
                ),
            });
        }
        WaylandCommand::InjectPhysicalInput { .. } => return None,
    };

    let mut ctx = PolicyContext::new(client_profile_for_role(source));
    if matches!(capability, XwinCapability::RequestScreenCapture)
        && let GrantScope::VisibleSurface(ref surface) = scope
    {
        ctx = ctx.with_visible_surface(surface.clone());
    }
    if matches!(capability, XwinCapability::ReadOtherSurface)
        && let GrantScope::Surface(ref surface) = scope
    {
        ctx = ctx.with_target_surface(surface.clone());
    }
    let grant_allowed = match capability {
        XwinCapability::RequestScreenCapture => {
            matches!(source, ServiceRole::Waylandd | ServiceRole::Displayd | ServiceRole::Sessiond)
        }
        XwinCapability::WriteClipboard
        | XwinCapability::ReadClipboard
        | XwinCapability::SendDroppedData
        | XwinCapability::ReceiveDroppedData => {
            matches!(
                source,
                ServiceRole::Waylandd
                    | ServiceRole::Displayd
                    | ServiceRole::Sessiond
                    | ServiceRole::Compd
            )
        }
        XwinCapability::ReadOtherSurface => !matches!(source, ServiceRole::X11Bridge),
        _ => false,
    };
    if grant_allowed {
        ctx = ctx.with_grant(CapabilityGrant::new(capability, scope, GrantLifetime::OneShot));
    }

    match BrowserSecurityPolicy.decide(&ctx, capability) {
        SecurityDecision::Allow => None,
        SecurityDecision::Deny { reason }
        | SecurityDecision::RequireUserGrant { reason, .. }
        | SecurityDecision::Degrade { reason } => Some(WaylandEvent::Rejected {
            reason: format!(
                "{}: wayland command {:?} denied for {}",
                reason.code(),
                capability,
                source.as_str()
            ),
        }),
    }
}

#[cfg(test)]
async fn handle_wayland_command(
    command: WaylandCommand,
    registry: &mut SurfaceRegistrySnapshot,
    data_payloads: &mut DataPayloadRegistry,
    vulkan: Option<&VulkanBackend>,
    config: &Config,
) -> (WaylandEvent, bool) {
    handle_wayland_command_with_source(
        ServiceRole::Waylandd,
        command,
        registry,
        data_payloads,
        vulkan,
        config,
    )
    .await
}

async fn handle_wayland_command_with_source(
    source: ServiceRole,
    command: WaylandCommand,
    registry: &mut SurfaceRegistrySnapshot,
    data_payloads: &mut DataPayloadRegistry,
    vulkan: Option<&VulkanBackend>,
    config: &Config,
) -> (WaylandEvent, bool) {
    if let Some(rejected) = authorize_wayland_command(source, &command) {
        return (rejected, false);
    }
    match command {
        WaylandCommand::InjectPhysicalInput { .. } => (
            WaylandEvent::Rejected {
                reason: "physical input requires verified displayd peer".into(),
            },
            false,
        ),
        WaylandCommand::GetSurfaceRegistry => {
            println!(
                "service=waylandd op=get_surface_registry event=success generation={} surfaces={} clipboard_owner={} primary_selection_owner={}",
                registry.generation,
                registry.surfaces.len(),
                format_owner(registry.selection.clipboard_owner.as_deref()),
                format_owner(registry.selection.primary_selection_owner.as_deref())
            );
            (WaylandEvent::SurfaceRegistry { snapshot: registry.clone() }, false)
        }
        WaylandCommand::ApplySelectionHandoff { handoff } => {
            if let Err(reason) = validate_selection_handoff(&handoff, registry) {
                return (WaylandEvent::Rejected { reason }, false);
            }

            if let Some(vulkan) = vulkan {
                let handle = vulkan.submit_batch(VulkanBatchSubmission {
                    workload: VulkanWorkloadClass::AuditScan,
                    payload_len: 1024,
                    surface_words: None,
                    timeout: Duration::from_millis(50),
                    requires_zeroize: true,
                    allows_gpu: true,
                });
                let result = vulkan.wait_for_completion(handle).await;
                println!(
                    "service=waylandd op=vulkan_audit event=completed workload={:?} path={:?}",
                    result.workload, result.path
                );
            }

            registry.selection = handoff.selection.clone();
            registry.generation = registry.generation.saturating_add(1);
            registry.unix_timestamp = now_unix_timestamp();

            println!(
                "service=waylandd op=selection_handoff event=applied generation={} focus={:?} clipboard_owner={} primary_selection_owner={}",
                registry.generation,
                handoff.focus,
                format_owner(registry.selection.clipboard_owner.as_deref()),
                format_owner(registry.selection.primary_selection_owner.as_deref())
            );
            (
                WaylandEvent::SelectionHandoffApplied { generation: registry.generation, handoff },
                true,
            )
        }
        WaylandCommand::CaptureOutput { output } => {
            handle_wayland_capture_request(&output, config, vulkan).await
        }
        WaylandCommand::StartRecord { output, fps } => {
            handle_wayland_record_request(&output, Some(fps), config, vulkan).await
        }
        WaylandCommand::StopRecord { output } => {
            handle_wayland_record_request(&output, None, config, vulkan).await
        }
        WaylandCommand::StartDrag { source_id, surface_id, mime_types } => {
            data_payloads.dnd.status = DnDStatus::Dragging;
            data_payloads.dnd.source_id = Some(source_id.clone());
            data_payloads.dnd.origin_surface_id = Some(surface_id);
            data_payloads.dnd.mime_types = mime_types;
            (WaylandEvent::DragStarted { source_id }, false)
        }
        WaylandCommand::DragEnter { surface_id, x, y, mime_types } => {
            data_payloads.dnd.target_surface_id = Some(surface_id.clone());
            data_payloads.dnd.x = x;
            data_payloads.dnd.y = y;
            data_payloads.dnd.mime_types = mime_types; // update or match
            (WaylandEvent::DragEntered { surface_id }, false)
        }
        WaylandCommand::DragMotion { surface_id, x, y, time: _ } => {
            data_payloads.dnd.x = x;
            data_payloads.dnd.y = y;
            (WaylandEvent::DragMotioned { surface_id }, false)
        }
        WaylandCommand::DragDrop => {
            data_payloads.dnd.status = DnDStatus::Dropped;
            (WaylandEvent::DragDropped, false)
        }
        WaylandCommand::DragLeave => {
            data_payloads.dnd.target_surface_id = None;
            (WaylandEvent::DragLeft, false)
        }
        WaylandCommand::DragCancel => {
            data_payloads.dnd = DnDState::default();
            (WaylandEvent::DragCancelled, false)
        }
        WaylandCommand::WriteData { source_id, mime_type, data } => {
            data_payloads.fake_buffers.insert((source_id, mime_type), data);
            // We just return a success acknowledgement using DataRead with the written data, or maybe we don't have a specific Write response.
            // Let's just return a dummy event. We can reuse rejected for missing or just use DataRead as an ack.
            (
                WaylandEvent::DataRead { source_id: "".into(), mime_type: "".into(), data: None },
                false,
            )
        }
        WaylandCommand::ReadData { source_id, mime_type } => {
            let data =
                data_payloads.fake_buffers.get(&(source_id.clone(), mime_type.clone())).cloned();
            (WaylandEvent::DataRead { source_id, mime_type, data }, false)
        }
        WaylandCommand::InjectRelativePointerMotion {
            surface_id,
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            timestamp,
        } => (
            WaylandEvent::RelativePointerMotion {
                surface_id,
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
                timestamp,
            },
            false,
        ),
    }
}

async fn handle_wayland_record_request(
    output: &str,
    fps: Option<u32>,
    _config: &Config,
    _vulkan: Option<&VulkanBackend>,
) -> (WaylandEvent, bool) {
    let op = if fps.is_some() { "start_record" } else { "stop_record" };
    println!("service=waylandd op={op} event=bridge_to_displayd output={output}");

    match request_record_from_displayd(output, fps) {
        Ok(event) => match event {
            DisplayEvent::RecordStarted { output, session_id } => {
                println!(
                    "service=waylandd op=start_record event=success output={output} session_id={session_id}"
                );
                (WaylandEvent::RecordStarted { output, session_id }, false)
            }
            DisplayEvent::RecordStopped { output, session_id, artifact_path } => {
                println!(
                    "service=waylandd op=stop_record event=success output={output} path={artifact_path}"
                );
                (WaylandEvent::RecordStopped { output, session_id, artifact_path }, false)
            }
            DisplayEvent::Rejected { reason } => {
                println!("service=waylandd op={op} event=rejected reason=\"{reason}\"");
                (WaylandEvent::Rejected { reason }, false)
            }
            other => {
                println!(
                    "service=waylandd op={op} event=failed reason=\"unexpected response: {other:?}\""
                );
                (WaylandEvent::Rejected { reason: "unexpected displayd response".into() }, false)
            }
        },
        Err(err) => {
            println!("service=waylandd op={op} event=failed reason=\"{err}\"");
            (WaylandEvent::Rejected { reason: err.to_string() }, false)
        }
    }
}

fn request_record_from_displayd(output: &str, fps: Option<u32>) -> Result<DisplayEvent> {
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    let command = if let Some(fps) = fps {
        DisplayCommand::StartRecord { output: output.to_string(), fps }
    } else {
        DisplayCommand::StopRecord { output: output.to_string() }
    };

    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(command),
    );
    send_ipc_envelope(&mut stream, &request)?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let response: IpcEnvelope = read_ipc_envelope(&mut reader)?;

    match response.kind {
        MessageKind::DisplayEvent(event) => Ok(event),
        other => bail!("unexpected displayd response kind: {other:?}"),
    }
}

async fn handle_wayland_capture_request(
    output: &str,
    _config: &Config,
    _vulkan: Option<&VulkanBackend>,
) -> (WaylandEvent, bool) {
    println!("service=waylandd op=wayland_capture event=bridge_to_displayd output={output}");

    match request_capture_from_displayd(output) {
        Ok(event) => {
            if let DisplayEvent::OutputCaptured { output, width, height, format, artifact_path } =
                event
            {
                println!(
                    "service=waylandd op=wayland_capture event=success output={output} path={artifact_path}"
                );
                (
                    WaylandEvent::OutputCaptured { output, width, height, format, artifact_path },
                    false,
                )
            } else {
                (WaylandEvent::Rejected { reason: "unexpected displayd response".into() }, false)
            }
        }
        Err(err) => {
            println!("service=waylandd op=wayland_capture event=failed reason=\"{err}\"");
            (WaylandEvent::Rejected { reason: err.to_string() }, false)
        }
    }
}

fn request_capture_from_displayd(output: &str) -> Result<DisplayEvent> {
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::CaptureOutput { output: output.to_string() }),
    );
    send_ipc_envelope(&mut stream, &request)?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let response: IpcEnvelope = read_ipc_envelope(&mut reader)?;

    if response.source != ServiceRole::Displayd {
        bail!("unexpected response source: {}", response.source.as_str());
    }

    match response.kind {
        MessageKind::DisplayEvent(event) => Ok(event),
        other => bail!("unexpected displayd response kind: {other:?}"),
    }
}

fn validate_selection_handoff(
    handoff: &WaylandSelectionHandoff,
    registry: &SurfaceRegistrySnapshot,
) -> std::result::Result<(), String> {
    let active_registry = active_surface_registry(registry);

    if let FocusTarget::Surface { id } = &handoff.focus {
        if !active_registry.contains_key(id.as_str()) {
            return Err(format!("focus target {id} is not active in waylandd registry"));
        }
    }

    for (label, owner) in [
        ("clipboard", handoff.selection.clipboard_owner.as_deref()),
        ("primary-selection", handoff.selection.primary_selection_owner.as_deref()),
    ] {
        if let Some(id) = owner {
            if !active_registry.contains_key(id) {
                return Err(format!("{label} owner {id} is not active in waylandd registry"));
            }
        }
    }

    validate_selection_metadata(
        "clipboard",
        handoff.selection.clipboard_owner.as_deref(),
        handoff.selection.clipboard_payload_id.as_deref(),
        handoff.selection.clipboard_source_serial,
    )?;
    validate_selection_metadata(
        "primary-selection",
        handoff.selection.primary_selection_owner.as_deref(),
        handoff.selection.primary_selection_payload_id.as_deref(),
        handoff.selection.primary_selection_source_serial,
    )?;

    Ok(())
}

fn validate_selection_metadata(
    label: &str,
    owner: Option<&str>,
    payload_id: Option<&str>,
    source_serial: Option<u64>,
) -> std::result::Result<(), String> {
    if owner.is_none() && (payload_id.is_some() || source_serial.is_some()) {
        return Err(format!("{label} metadata requires an active owner"));
    }

    if payload_id.is_some() ^ source_serial.is_some() {
        return Err(format!("{label} payload_id and source_serial must be paired"));
    }

    Ok(())
}

fn active_surface_registry(
    registry: &SurfaceRegistrySnapshot,
) -> std::collections::BTreeMap<&str, &WaylandSurfaceState> {
    registry
        .surfaces
        .iter()
        .filter(|surface| surface.mapped && surface.buffer_attached)
        .map(|surface| (surface.id.as_str(), surface))
        .collect()
}

fn query_output_inventory() -> Result<Vec<OutputMode>> {
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::EnumerateOutputs),
    );
    send_ipc_envelope(&mut stream, &request)?;

    let mut reader = BufReader::new(stream);
    let response: IpcEnvelope = read_ipc_envelope(&mut reader)?;

    if response.source != ServiceRole::Displayd {
        bail!("unexpected response source: {}", response.source.as_str());
    }

    if response.destination != ServiceRole::Waylandd {
        bail!("unexpected response destination: {}", response.destination.as_str());
    }

    match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::OutputInventory { outputs }) => Ok(outputs),
        MessageKind::DisplayEvent(DisplayEvent::Rejected { reason }) => {
            bail!("displayd rejected request: {reason}")
        }
        other => bail!("unexpected displayd response: {other:?}"),
    }
}

#[allow(dead_code)]
fn query_output_topology() -> Result<Vec<OutputTopologyEntry>> {
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::GetOutputTopology),
    );
    send_ipc_envelope(&mut stream, &request)?;
    let mut reader = BufReader::new(stream);
    let response: IpcEnvelope = read_ipc_envelope(&mut reader)?;
    if response.source != ServiceRole::Displayd || response.destination != ServiceRole::Waylandd {
        bail!("invalid displayd topology response envelope");
    }
    match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::OutputTopology { outputs, .. }) => Ok(outputs),
        MessageKind::DisplayEvent(DisplayEvent::Rejected { reason }) => {
            bail!("displayd rejected topology: {reason}")
        }
        other => bail!("unexpected displayd topology response: {other:?}"),
    }
}

fn query_output_snapshot() -> Result<(u64, u64, Vec<OutputTopologyEntry>)> {
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::GetOutputTopology),
    );
    send_ipc_envelope(&mut stream, &request)?;
    let mut reader = BufReader::new(stream);
    let response: IpcEnvelope = read_ipc_envelope(&mut reader)?;
    match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::OutputTopology { epoch, sequence, outputs }) => {
            Ok((epoch, sequence, outputs))
        }
        MessageKind::DisplayEvent(DisplayEvent::Rejected { reason }) => {
            bail!("displayd rejected topology snapshot: {reason}")
        }
        other => bail!("unexpected topology snapshot response: {other:?}"),
    }
}

fn query_output_snapshot_with_retry(
    current_epoch: u64,
    current_sequence: u64,
) -> Result<(u64, u64, Vec<OutputTopologyEntry>)> {
    let mut last_error = None;
    for _ in 0..SNAPSHOT_RETRY_LIMIT {
        match query_output_snapshot() {
            Ok((epoch, sequence, outputs)) => {
                validate_output_snapshot(&outputs)?;
                if epoch < current_epoch || (epoch == current_epoch && sequence < current_sequence)
                {
                    bail!("stale topology snapshot");
                }
                return Ok((epoch, sequence, outputs));
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("topology snapshot retry exhausted")))
}

fn validate_output_snapshot(outputs: &[OutputTopologyEntry]) -> Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    for output in outputs {
        if output.geometry.output_id.is_empty()
            || !ids.insert(output.geometry.output_id.clone())
            || output.name.is_empty()
            || !names.insert(output.name.clone())
            || output.geometry.width == 0
            || output.geometry.height == 0
            || output.geometry.stride < output.geometry.width.saturating_mul(4)
            || output.scale == 0
            || output.refresh_hz == 0
            || output.geometry.width.checked_mul(output.geometry.height).is_none()
        {
            bail!("malformed or duplicate topology snapshot output");
        }
    }
    Ok(())
}

fn start_topology_subscription() -> Result<()> {
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    stream.set_read_timeout(Some(IPC_CLIENT_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::GetReconciliation),
    );
    send_ipc_envelope(&mut stream, &request)?;
    let mut reader = BufReader::new(stream);
    let response: IpcEnvelope = read_ipc_envelope(&mut reader)?;
    if response.source != ServiceRole::Displayd || response.destination != ServiceRole::Waylandd {
        bail!("invalid displayd reconciliation envelope");
    }
    let epoch = match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::Reconciliation { epoch, .. }) => epoch,
        other => bail!("unexpected displayd reconciliation response: {other:?}"),
    };
    drop(reader);
    let mut stream = connect_service_socket(ServiceRole::Displayd)?;
    stream.set_read_timeout(Some(IPC_CLIENT_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::SubscribeOutputTopology { epoch, sequence: 0 }),
    );
    send_ipc_envelope(&mut stream, &request)?;
    let mut reader = BufReader::new(stream);
    // Keep one bounded slot reserved for the terminal overflow marker.
    let (sender, receiver): (SyncSender<TopologyInput>, Receiver<TopologyInput>) =
        sync_channel(TOPOLOGY_QUEUE_CAPACITY + 1);
    let initial: IpcEnvelope = read_ipc_envelope(&mut reader)?;
    if initial.source != ServiceRole::Displayd || initial.destination != ServiceRole::Waylandd {
        bail!("invalid displayd topology envelope");
    }
    if let MessageKind::DisplayEvent(DisplayEvent::OutputTopology { epoch, sequence, outputs }) =
        initial.kind
    {
        validate_output_snapshot(&outputs)?;
        sender
            .try_send(TopologyInput::SubscriptionSnapshot { epoch, sequence, outputs })
            .map_err(|_| anyhow::anyhow!("topology receiver overflow"))?;
    } else {
        bail!("invalid topology subscription snapshot");
    }
    *TOPOLOGY_SENDER.lock().unwrap() = Some(sender.clone());
    *TOPOLOGY_RECEIVER.lock().unwrap() = Some(receiver);
    std::thread::spawn(move || {
        let mut backoff = TOPOLOGY_RECONNECT_INITIAL;
        loop {
            match read_ipc_envelope(&mut reader) {
                Ok(message) => {
                    if message.source != ServiceRole::Displayd
                        || message.destination != ServiceRole::Waylandd
                    {
                        eprintln!("service=waylandd op=topology event=invalid_envelope");
                        continue;
                    }
                    let event = match message.kind {
                        MessageKind::DisplayEvent(event) => event,
                        _ => continue,
                    };
                    if sender.try_send(TopologyInput::Event(event)).is_err() {
                        let _ = sender.try_send(TopologyInput::Overflow);
                        break;
                    }
                }
                Err(error) => {
                    eprintln!(
                        "service=waylandd op=topology event=subscription_lost reason={} retry_ms={}",
                        error,
                        backoff.as_millis()
                    );
                    let _ = sender
                        .try_send(TopologyInput::SubscriptionLost { reason: error.to_string() });
                    std::thread::sleep(backoff);
                    match reconnect_topology_subscription() {
                        Ok((new_reader, epoch, sequence, outputs)) => {
                            reader = new_reader;
                            if sender
                                .try_send(TopologyInput::SubscriptionSnapshot {
                                    epoch,
                                    sequence,
                                    outputs,
                                })
                                .is_err()
                            {
                                break;
                            }
                            backoff = TOPOLOGY_RECONNECT_INITIAL;
                        }
                        Err(reconnect_error) => {
                            eprintln!(
                                "service=waylandd op=topology event=reconnect_failed reason={} retry_ms={}",
                                reconnect_error,
                                backoff.as_millis()
                            );
                            backoff = next_topology_reconnect_backoff(backoff);
                        }
                    }
                }
            }
        }
    });
    Ok(())
}

fn next_topology_reconnect_backoff(current: Duration) -> Duration {
    std::cmp::min(current.saturating_mul(2), TOPOLOGY_RECONNECT_MAX)
}

fn reconnect_topology_subscription()
-> Result<(BufReader<waybroker_common::ServiceStream>, u64, u64, Vec<OutputTopologyEntry>)> {
    let mut reconciliation = connect_service_socket(ServiceRole::Displayd)?;
    reconciliation.set_read_timeout(Some(IPC_CLIENT_READ_TIMEOUT))?;
    reconciliation.set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::GetReconciliation),
    );
    send_ipc_envelope(&mut reconciliation, &request)?;
    let response = read_ipc_envelope(&mut BufReader::new(reconciliation))?;
    if response.source != ServiceRole::Displayd || response.destination != ServiceRole::Waylandd {
        bail!("invalid displayd reconciliation envelope during reconnect");
    }
    let epoch = match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::Reconciliation { epoch, .. }) => epoch,
        other => bail!("unexpected displayd reconciliation response: {other:?}"),
    };
    let mut subscription = connect_service_socket(ServiceRole::Displayd)?;
    subscription.set_read_timeout(Some(IPC_CLIENT_READ_TIMEOUT))?;
    subscription.set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))?;
    let request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Displayd,
        MessageKind::DisplayCommand(DisplayCommand::SubscribeOutputTopology { epoch, sequence: 0 }),
    );
    send_ipc_envelope(&mut subscription, &request)?;
    let mut reader = BufReader::new(subscription);
    let response = read_ipc_envelope(&mut reader)?;
    if response.source != ServiceRole::Displayd || response.destination != ServiceRole::Waylandd {
        bail!("invalid displayd topology envelope during reconnect");
    }
    match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::OutputTopology { epoch, sequence, outputs }) => {
            validate_output_snapshot(&outputs)?;
            Ok((reader, epoch, sequence, outputs))
        }
        other => bail!("unexpected displayd topology response during reconnect: {other:?}"),
    }
}

#[allow(unused_assignments)]
fn start_topology_supervisor() {
    let receiver = TOPOLOGY_RECEIVER.lock().unwrap().take();
    let Some(receiver) = receiver else {
        return;
    };
    let sender = TOPOLOGY_SENDER.lock().unwrap().clone().unwrap();
    start_topology_supervisor_loop(receiver, sender, query_output_snapshot_with_retry);
}

#[allow(unused_assignments)]
fn start_topology_supervisor_loop<F>(
    receiver: std::sync::mpsc::Receiver<TopologyInput>,
    sender: std::sync::mpsc::SyncSender<TopologyInput>,
    snapshot_fetcher: F,
) where
    F: Fn(u64, u64) -> anyhow::Result<(u64, u64, Vec<OutputTopologyEntry>)> + Send + Sync + 'static,
{
    ACTIVE_TOPOLOGY_CONSUMERS.fetch_add(1, Ordering::SeqCst);
    let fetcher = std::sync::Arc::new(snapshot_fetcher);
    std::thread::spawn(move || {
        struct ConsumerGuard;
        impl Drop for ConsumerGuard {
            fn drop(&mut self) {
                ACTIVE_TOPOLOGY_CONSUMERS.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _consumer_guard = ConsumerGuard;

        let mut state = ResyncState::Streaming;
        let mut pending_reason = None;
        let mut buffered_deltas: VecDeque<OutputTopologyDelta> =
            VecDeque::with_capacity(TOPOLOGY_DELTA_BUFFER_LIMIT);
        let mut resync_gen = 0u64;

        let trigger_resync = |reason: ResyncReason,
                              resync_generation_counter: &mut u64,
                              state: &mut ResyncState,
                              pending_reason: &mut Option<ResyncReason>,
                              req_epoch: u64,
                              req_seq: u64| {
            if *state == ResyncState::SnapshotPending || *state == ResyncState::SnapshotApplying {
                let current_priority = match pending_reason.unwrap_or(ResyncReason::StreamOverflow)
                {
                    ResyncReason::Reset => 4,
                    ResyncReason::SnapshotRequired => 3,
                    ResyncReason::SequenceGap => 2,
                    ResyncReason::StreamOverflow => 1,
                };
                let new_priority = match reason {
                    ResyncReason::Reset => 4,
                    ResyncReason::SnapshotRequired => 3,
                    ResyncReason::SequenceGap => 2,
                    ResyncReason::StreamOverflow => 1,
                };
                if new_priority > current_priority {
                    *pending_reason = Some(reason);
                }
                return;
            }
            *state = ResyncState::SnapshotPending;
            *pending_reason = Some(reason);
            *resync_generation_counter += 1;
            let target_gen = *resync_generation_counter;
            let tx = sender.clone();
            let fetcher_clone = fetcher.clone();
            std::thread::spawn(move || {
                let res = fetcher_clone(req_epoch, req_seq).map_err(|e| e.to_string());
                let _ = tx.try_send(TopologyInput::SnapshotResult {
                    resync_generation: target_gen,
                    result: res,
                });
            });
        };

        while let Ok(input) = receiver.recv() {
            if state == ResyncState::Failed {
                break;
            }

            match input {
                TopologyInput::SubscriptionLost { reason } => {
                    eprintln!(
                        "service=waylandd op=topology event=reconnect_pending reason={reason}"
                    );
                    state = ResyncState::SnapshotPending;
                    buffered_deltas.clear();
                    resync_gen = resync_gen.saturating_add(1);
                    pending_reason = Some(ResyncReason::Reset);
                }
                TopologyInput::SubscriptionSnapshot { epoch, sequence, outputs } => {
                    if validate_output_snapshot(&outputs).is_err() {
                        eprintln!("service=waylandd op=topology event=invalid_snapshot");
                        continue;
                    }
                    if apply_authoritative_topology_snapshot(epoch, sequence, outputs) {
                        buffered_deltas.clear();
                        state = ResyncState::Streaming;
                        pending_reason = None;
                        eprintln!(
                            "service=waylandd op=topology event=reconnected epoch={} sequence={}",
                            epoch, sequence
                        );
                    }
                }
                TopologyInput::Overflow => {
                    state = ResyncState::Failed;
                    break;
                }
                TopologyInput::SnapshotResult { resync_generation, result } => {
                    if resync_generation != resync_gen {
                        continue; // Stale completion
                    }
                    if state != ResyncState::SnapshotPending
                        && state != ResyncState::SnapshotApplying
                    {
                        continue;
                    }
                    match result {
                        Ok((fresh_epoch, fresh_sequence, fresh_outputs)) => {
                            state = ResyncState::SnapshotApplying;
                            let fresh = fresh_outputs
                                .into_iter()
                                .map(|output| (output.geometry.output_id.clone(), output))
                                .collect::<BTreeMap<_, _>>();

                            let mut reg = TOPOLOGY_REGISTRY.0.lock().unwrap();
                            let previous = std::mem::replace(&mut reg.projection, fresh);
                            reg.epoch = fresh_epoch;
                            reg.sequence = fresh_sequence;

                            let diff_commands = projection_diff_commands(
                                &previous,
                                &reg.projection,
                                reg.epoch,
                                reg.sequence,
                            );
                            for cmd in diff_commands {
                                broadcast_client_command(cmd, &mut reg);
                            }

                            let has_gap = buffered_deltas
                                .iter()
                                .filter(|d| {
                                    d.epoch == reg.epoch && d.topology_sequence > reg.sequence
                                })
                                .map(|d| d.topology_sequence)
                                .min()
                                .map(|min_seq| min_seq > reg.sequence + 1)
                                .unwrap_or(false);

                            replay_buffered_deltas(&mut buffered_deltas, &mut reg);

                            // Notify any waiting clients that epoch is now != 0
                            TOPOLOGY_REGISTRY.1.notify_all();

                            let epoch = reg.epoch;
                            let sequence = reg.sequence;
                            drop(reg);

                            if has_gap {
                                state = ResyncState::SnapshotPending;
                                pending_reason = Some(ResyncReason::SequenceGap);
                                resync_gen += 1;
                                let target_gen = resync_gen;
                                let tx = sender.clone();
                                let fetcher_clone = fetcher.clone();
                                let req_epoch = epoch;
                                let req_seq = sequence;
                                std::thread::spawn(move || {
                                    let res = fetcher_clone(req_epoch, req_seq)
                                        .map_err(|e| e.to_string());
                                    let _ = tx.try_send(TopologyInput::SnapshotResult {
                                        resync_generation: target_gen,
                                        result: res,
                                    });
                                });
                            } else {
                                buffered_deltas.clear(); // Drop obsolete
                                state = ResyncState::Streaming;
                                pending_reason = None;
                            }
                        }
                        Err(error) => {
                            eprintln!(
                                "service=waylandd op=topology event=snapshot_retry_failed reason={error}"
                            );
                            // Keep the last valid projection and continue consuming the
                            // subscription. A later delta or authoritative reconnect snapshot
                            // will drive the next bounded resynchronization attempt.
                            buffered_deltas.clear();
                            state = ResyncState::Streaming;
                            pending_reason = None;
                        }
                    }
                }
                TopologyInput::Event(event) => {
                    if state != ResyncState::Streaming {
                        if let DisplayEvent::OutputTopologyDelta(delta) = event {
                            if buffered_deltas.len() == TOPOLOGY_DELTA_BUFFER_LIMIT {
                                buffered_deltas.clear();
                                let (req_epoch, req_seq) = {
                                    let reg = TOPOLOGY_REGISTRY.0.lock().unwrap();
                                    (reg.epoch, reg.sequence)
                                };
                                trigger_resync(
                                    ResyncReason::StreamOverflow,
                                    &mut resync_gen,
                                    &mut state,
                                    &mut pending_reason,
                                    req_epoch,
                                    req_seq,
                                );
                            } else {
                                buffered_deltas.push_back(delta);
                            }
                        }
                        continue;
                    }
                    match event {
                        DisplayEvent::OutputTopology {
                            epoch: next_epoch,
                            sequence: next_sequence,
                            outputs,
                        } => {
                            if validate_output_snapshot(&outputs).is_err() {
                                continue;
                            }
                            let mut reg = TOPOLOGY_REGISTRY.0.lock().unwrap();
                            if reg.epoch == next_epoch && next_sequence < reg.sequence {
                                continue;
                            }
                            if next_epoch != reg.epoch {
                                let previous = reg.projection.clone();
                                let next = outputs
                                    .into_iter()
                                    .map(|output| (output.geometry.output_id.clone(), output))
                                    .collect::<BTreeMap<_, _>>();
                                let _ = apply_authoritative_topology_snapshot_locked(
                                    &mut reg,
                                    previous,
                                    next,
                                    next_epoch,
                                    next_sequence,
                                );
                                TOPOLOGY_REGISTRY.1.notify_all();
                                continue;
                            }
                            let next = outputs
                                .into_iter()
                                .map(|output| (output.geometry.output_id.clone(), output))
                                .collect::<BTreeMap<_, _>>();
                            let previous = std::mem::replace(&mut reg.projection, next.clone());
                            reg.epoch = next_epoch;
                            reg.sequence = next_sequence;
                            if previous.is_empty() {
                                broadcast_client_command(
                                    ClientCommand::InitialTopology {
                                        epoch: reg.epoch,
                                        sequence: reg.sequence,
                                        outputs: reg.projection.values().cloned().collect(),
                                    },
                                    &mut reg,
                                );
                            } else {
                                let diff_commands = projection_diff_commands(
                                    &previous,
                                    &reg.projection,
                                    reg.epoch,
                                    reg.sequence,
                                );
                                for cmd in diff_commands {
                                    broadcast_client_command(cmd, &mut reg);
                                }
                            }
                            TOPOLOGY_REGISTRY.1.notify_all();
                        }
                        DisplayEvent::OutputTopologyDelta(delta) => {
                            let mut reg = TOPOLOGY_REGISTRY.0.lock().unwrap();
                            if delta.epoch != reg.epoch
                                || delta.topology_sequence < reg.sequence
                                || delta.topology_sequence > reg.sequence.saturating_add(1)
                            {
                                let req_epoch = reg.epoch;
                                let req_seq = reg.sequence;
                                drop(reg);
                                if buffered_deltas.len() < TOPOLOGY_DELTA_BUFFER_LIMIT {
                                    buffered_deltas.push_back(delta);
                                } else {
                                    buffered_deltas.clear();
                                }
                                trigger_resync(
                                    ResyncReason::SequenceGap,
                                    &mut resync_gen,
                                    &mut state,
                                    &mut pending_reason,
                                    req_epoch,
                                    req_seq,
                                );
                                continue;
                            }
                            let command = match delta.transition {
                                OutputTopologyTransition::Added
                                | OutputTopologyTransition::Enabled
                                | OutputTopologyTransition::Reconfigured
                                | OutputTopologyTransition::Disabled
                                | OutputTopologyTransition::Removed => {
                                    let Some(command) =
                                        apply_topology_delta(&mut reg.projection, &delta)
                                    else {
                                        continue;
                                    };
                                    command
                                }
                                OutputTopologyTransition::Reset
                                | OutputTopologyTransition::SnapshotRequired => {
                                    let req_epoch = reg.epoch;
                                    let req_seq = reg.sequence;
                                    drop(reg);
                                    trigger_resync(
                                        match delta.transition {
                                            OutputTopologyTransition::Reset => ResyncReason::Reset,
                                            _ => ResyncReason::SnapshotRequired,
                                        },
                                        &mut resync_gen,
                                        &mut state,
                                        &mut pending_reason,
                                        req_epoch,
                                        req_seq,
                                    );
                                    continue;
                                }
                            };
                            reg.epoch = delta.epoch;
                            reg.sequence = delta.topology_sequence;
                            broadcast_client_command(command, &mut reg);
                            broadcast_client_command(
                                ClientCommand::RecalculateMembership {
                                    epoch: reg.epoch,
                                    sequence: reg.sequence,
                                },
                                &mut reg,
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    });
}
fn apply_topology_delta(
    projection: &mut BTreeMap<String, OutputTopologyEntry>,
    delta: &OutputTopologyDelta,
) -> Option<ClientCommand> {
    match delta.transition {
        OutputTopologyTransition::Added | OutputTopologyTransition::Enabled => {
            let output = delta.output.clone()?;
            projection.insert(output.geometry.output_id.clone(), output.clone());
            Some(ClientCommand::AddGlobal {
                epoch: delta.epoch,
                sequence: delta.topology_sequence,
                output,
            })
        }
        OutputTopologyTransition::Reconfigured => {
            let output = delta.output.clone()?;
            projection.insert(output.geometry.output_id.clone(), output.clone());
            Some(ClientCommand::ReconfigureOutput {
                epoch: delta.epoch,
                sequence: delta.topology_sequence,
                output,
            })
        }
        OutputTopologyTransition::Disabled | OutputTopologyTransition::Removed => {
            let output_id = delta.output_id.clone()?;
            projection.remove(&output_id);
            Some(ClientCommand::RemoveGlobal {
                epoch: delta.epoch,
                sequence: delta.topology_sequence,
                output_id,
                output_generation: delta.output_generation.unwrap_or(0),
            })
        }
        OutputTopologyTransition::Reset | OutputTopologyTransition::SnapshotRequired => None,
    }
}

fn apply_authoritative_topology_snapshot(
    epoch: u64,
    sequence: u64,
    outputs: Vec<OutputTopologyEntry>,
) -> bool {
    let mut reg = TOPOLOGY_REGISTRY.0.lock().unwrap();
    let previous = reg.projection.clone();
    let next = outputs
        .into_iter()
        .map(|output| (output.geometry.output_id.clone(), output))
        .collect::<BTreeMap<_, _>>();
    let applied =
        apply_authoritative_topology_snapshot_locked(&mut reg, previous, next, epoch, sequence);
    if applied {
        TOPOLOGY_REGISTRY.1.notify_all();
    }
    applied
}

fn apply_authoritative_topology_snapshot_locked(
    reg: &mut TopologyRegistry,
    previous: BTreeMap<String, OutputTopologyEntry>,
    next: BTreeMap<String, OutputTopologyEntry>,
    epoch: u64,
    sequence: u64,
) -> bool {
    if epoch == reg.epoch && sequence < reg.sequence {
        return false;
    }
    let epoch_changed = epoch != reg.epoch;
    reg.projection = next.clone();
    reg.epoch = epoch;
    reg.sequence = sequence;
    if epoch_changed {
        broadcast_client_command(ClientCommand::TopologyReset { epoch, sequence }, reg);
        for (output_id, old) in &previous {
            broadcast_client_command(
                ClientCommand::RemoveGlobal {
                    epoch,
                    sequence,
                    output_id: output_id.clone(),
                    output_generation: old.geometry.output_generation,
                },
                reg,
            );
        }
        for output in next.values() {
            broadcast_client_command(
                ClientCommand::AddGlobal { epoch, sequence, output: output.clone() },
                reg,
            );
        }
    } else {
        for command in projection_diff_commands(&previous, &next, epoch, sequence) {
            broadcast_client_command(command, reg);
        }
    }
    broadcast_client_command(ClientCommand::RecalculateMembership { epoch, sequence }, reg);
    true
}

fn replay_buffered_deltas(
    buffered: &mut VecDeque<OutputTopologyDelta>,
    reg: &mut TopologyRegistry,
) {
    let mut queued = buffered.drain(..).collect::<Vec<_>>();
    queued.sort_by_key(|delta| delta.topology_sequence);
    for delta in queued {
        if delta.epoch != reg.epoch || delta.topology_sequence < reg.sequence {
            continue;
        }
        if delta.topology_sequence > reg.sequence.saturating_add(1) {
            continue;
        }
        let Some(command) = apply_topology_delta(&mut reg.projection, &delta) else {
            continue;
        };
        reg.sequence = delta.topology_sequence;
        broadcast_client_command(command, reg);
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: reg.epoch, sequence: reg.sequence },
            reg,
        );
    }
}

fn broadcast_client_command(command: ClientCommand, reg: &mut TopologyRegistry) {
    let mut failed = Vec::new();
    for (id, endpoint) in &reg.clients {
        if endpoint.resync_requested.load(Ordering::Acquire)
            && !matches!(command, ClientCommand::TopologyReset { .. })
        {
            continue;
        }
        match endpoint.sender.try_send(command.clone()) {
            Ok(()) => {}
            Err(std::sync::mpsc::TrySendError::Full(_)) => {
                endpoint.resync_requested.store(true, Ordering::Release);
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                failed.push(*id);
            }
        }
    }
    for id in failed {
        reg.clients.remove(&id);
    }
}

fn projection_diff_commands(
    previous: &BTreeMap<String, OutputTopologyEntry>,
    next: &BTreeMap<String, OutputTopologyEntry>,
    epoch: u64,
    sequence: u64,
) -> Vec<ClientCommand> {
    let mut commands = Vec::new();
    for (output_id, old) in previous {
        if !next.contains_key(output_id) {
            commands.push(ClientCommand::RemoveGlobal {
                epoch,
                sequence,
                output_id: output_id.clone(),
                output_generation: old.geometry.output_generation,
            });
        }
    }
    for (output_id, output) in next {
        match previous.get(output_id) {
            None => {
                commands.push(ClientCommand::AddGlobal { epoch, sequence, output: output.clone() })
            }
            Some(old) if old != output => commands.push(ClientCommand::ReconfigureOutput {
                epoch,
                sequence,
                output: output.clone(),
            }),
            Some(_) => {}
        }
    }
    commands.push(ClientCommand::RecalculateMembership { epoch, sequence });
    commands
}

fn load_surface_registry(path: Option<&PathBuf>) -> Result<SurfaceRegistrySnapshot> {
    match path {
        Some(path) => {
            let raw = fs::read_to_string(path)
                .with_context(|| format!("failed to read surface registry {}", path.display()))?;
            serde_json::from_str(&raw)
                .with_context(|| format!("failed to decode surface registry {}", path.display()))
        }
        None => Ok(mock_surface_registry()),
    }
}

fn mock_surface_registry() -> SurfaceRegistrySnapshot {
    SurfaceRegistrySnapshot {
        generation: 1,
        surfaces: vec![
            WaylandSurfaceState {
                id: "konsole-1".into(),
                app_id: "org.kde.konsole".into(),
                role: WaylandSurfaceRole::Toplevel,
                mapped: true,
                buffer_attached: true,
                ..Default::default()
            },
            WaylandSurfaceState {
                id: "background-1".into(),
                app_id: "org.kde.plasmashell.wallpaper".into(),
                role: WaylandSurfaceRole::Background,
                mapped: true,
                buffer_attached: true,
                ..Default::default()
            },
        ],
        foreign_toplevels: vec![],
        selection: WaylandSelectionState {
            clipboard_owner: Some("konsole-1".into()),
            clipboard_payload_id: Some("konsole-clipboard-v1".into()),
            clipboard_source_serial: Some(11),
            clipboard_offer: None,
            primary_selection_owner: None,
            primary_selection_payload_id: None,
            primary_selection_source_serial: None,
            primary_offer: None,
        },
        unix_timestamp: now_unix_timestamp(),
    }
}

fn log_surface_registry(registry: &SurfaceRegistrySnapshot) {
    println!(
        "service=waylandd op=surface_registry event=loaded generation={} surfaces={} clipboard_owner={} primary_selection_owner={} timestamp={}",
        registry.generation,
        registry.surfaces.len(),
        format_owner(registry.selection.clipboard_owner.as_deref()),
        format_owner(registry.selection.primary_selection_owner.as_deref()),
        registry.unix_timestamp
    );
}

fn write_surface_registry_artifact(
    registry: &SurfaceRegistrySnapshot,
    session_instance_id: &str,
) -> Result<PathBuf> {
    let runtime = ensure_runtime_dir()?;
    let path = session_artifact_path(session_instance_id, "surface-registry");
    let mut temp = NamedTempFile::new_in(&runtime)
        .with_context(|| format!("failed to create registry snapshot in {}", runtime.display()))?;
    #[cfg(unix)]
    temp.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    let json = serde_json::to_string_pretty(registry)?;
    temp.write_all(json.as_bytes())?;
    temp.as_file().sync_all()?;
    if let Err(err) = temp.persist(&path) {
        let _ = err.file;
        return Err(err.error).with_context(|| {
            format!("failed to atomically persist runtime surface registry {}", path.display())
        });
    }
    Ok(path)
}

fn format_owner(owner: Option<&str>) -> &str {
    owner.unwrap_or("none")
}

fn format_outputs(outputs: &[OutputMode]) -> String {
    let mut rendered = Vec::with_capacity(outputs.len());
    for output in outputs {
        rendered.push(format!(
            "{}:{}x{}@{}Hz",
            output.name, output.width, output.height, output.refresh_hz
        ));
    }

    rendered.join(",")
}

#[cfg(unix)]
fn bind_wayland_display_socket_ext(
    name: &str,
    production: bool,
    scene_epoch: u64,
) -> Result<WaylandDisplaySocket> {
    let mut candidates = vec![name.to_string()];
    if let Some((prefix, display_num)) = split_wayland_display_name(name) {
        candidates.push(format!("{prefix}{}", display_num + 1));
        candidates.push(format!("{prefix}{}", display_num + 2));
    }

    let mut last_err = None;
    for candidate in candidates {
        let path = resolve_wayland_display_path(&candidate)?;
        let lock_path = wayland_lock_path(&path);
        match bind_single_wayland_display_socket_ext(&path, &lock_path, production, scene_epoch) {
            Ok(socket) => return Ok(socket),
            Err(err) => {
                println!(
                    "service=waylandd op=wayland_display event=bind_failed name={} path={} reason={}",
                    candidate,
                    path.display(),
                    err
                );
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to bind Wayland display socket")))
}

#[cfg(unix)]
fn bind_wayland_display_socket_absolute(
    path: &Path,
    production: bool,
    scene_epoch: u64,
) -> Result<WaylandDisplaySocket> {
    let lock_path = wayland_lock_path(path);
    bind_single_wayland_display_socket_ext(path, &lock_path, production, scene_epoch)
}

#[cfg(unix)]
fn bind_single_wayland_display_socket_ext(
    path: &Path,
    lock_path: &Path,
    production: bool,
    scene_epoch: u64,
) -> Result<WaylandDisplaySocket> {
    if path.exists() {
        bail!("Wayland display socket already exists: {}", path.display());
    }
    if lock_path.exists() {
        if socket_lock_is_stale(path, lock_path) {
            println!(
                "service=waylandd op=wayland_display event=stale_lock_removed path={} lock={}",
                path.display(),
                lock_path.display()
            );
            fs::remove_file(lock_path).with_context(|| {
                format!("failed to remove stale Wayland display lock {}", lock_path.display())
            })?;
        } else {
            bail!("Wayland display lock already exists: {}", lock_path.display());
        }
    }

    let listener = UnixListener::bind(path)
        .with_context(|| format!("failed to bind Wayland display socket {}", path.display()))?;
    fs::write(lock_path, format!("{}\n", std::process::id()))
        .with_context(|| format!("failed to write Wayland display lock {}", lock_path.display()))?;

    let log_path = path.to_path_buf();
    thread::Builder::new()
        .name("wayland-display-listener".to_string())
        .spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        if production {
                            println!(
                                "service=waylandd op=wayland_display event=client_connected path={} mode=production",
                                log_path.display()
                            );
                            let client_path = log_path.clone();
                            let permit = match ProductionClientPermit::acquire() {
                                Ok(permit) => permit,
                                Err(err) => {
                                    eprintln!(
                                        "service=waylandd op=wayland_display event=client_rejected reason={:?}",
                                        err
                                    );
                                    drop(stream);
                                    continue;
                                }
                            };
                            let spawn_result = thread::Builder::new()
                                .name("wayland-client".to_string())
                                .spawn(move || {
                                if let Err(err) = handle_production_client(stream, scene_epoch, permit) {
                                    eprintln!(
                                        "service=waylandd op=wayland_display event=production_client_error path={} reason={:?}",
                                        client_path.display(),
                                        err
                                    );

}
                            });
                            if let Err(err) = spawn_result {
                                eprintln!(
                                    "service=waylandd op=wayland_display event=client_thread_spawn_failed reason={:?}",
                                    err
                                );
                            }
                        } else {
                            println!(
                                "service=waylandd op=wayland_display event=client_connected path={} info=\"connection accepted by diagnostic listener (no data read)\"",
                                log_path.display()
                            );

}

}
                    Err(err) => {
                        println!(
                            "service=waylandd op=wayland_display event=accept_failed path={} reason={}",
                            log_path.display(),
                            err
                        );
                        break;

}

}

}
        })
        .context("failed to spawn Wayland display listener")?;

    if production {
        println!(
            "service=waylandd op=wayland_display event=production_listener_bound path={} info=\"this listener handles real Wayland clients\"",
            path.display()
        );
    } else {
        println!(
            "service=waylandd op=wayland_display event=diagnostic_listener_bound path={} info=\"this is a minimal listener for connection observation only\"",
            path.display()
        );
    }
    Ok(WaylandDisplaySocket { path: path.to_path_buf(), lock_path: lock_path.to_path_buf() })
}

struct ProductionClientPermit;

impl ProductionClientPermit {
    fn acquire() -> Result<Self> {
        let mut current = ACTIVE_PRODUCTION_WAYLAND_CLIENTS.load(Ordering::Acquire);
        loop {
            if current >= MAX_PRODUCTION_WAYLAND_CLIENTS {
                bail!(
                    "production Wayland client budget exhausted: {}",
                    MAX_PRODUCTION_WAYLAND_CLIENTS
                );
            }
            match ACTIVE_PRODUCTION_WAYLAND_CLIENTS.compare_exchange(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(Self),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for ProductionClientPermit {
    fn drop(&mut self) {
        ACTIVE_PRODUCTION_WAYLAND_CLIENTS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SceneCommitPermit;

impl SceneCommitPermit {
    fn acquire() -> Self {
        let (lock, cvar) = &*SCENE_COMMIT_GATE;
        let mut active = lock.lock().unwrap();
        while *active {
            active = cvar.wait(active).unwrap();
        }
        *active = true;
        drop(active);
        Self
    }
}

impl Drop for SceneCommitPermit {
    fn drop(&mut self) {
        let (lock, cvar) = &*SCENE_COMMIT_GATE;
        if let Ok(mut active) = lock.lock() {
            *active = false;
            cvar.notify_one();
        }
    }
}

fn handle_production_client(
    stream: UnixStream,
    scene_epoch: u64,
    _client_permit: ProductionClientPermit,
) -> Result<()> {
    let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    let (command_sender, command_receiver) = sync_channel(64);
    let resync_requested = Arc::new(AtomicBool::new(false));
    let endpoint = TopologyClientEndpoint {
        sender: command_sender.clone(),
        resync_requested: resync_requested.clone(),
    };
    let _command_guard = ClientCommandGuard { client_id };
    let mut core = wayland_wire::core::HeadlessWireCore::default();
    core.set_defer_frame_callbacks(true);
    core.set_defer_presentation_feedback(true);

    let (initial_epoch, initial_sequence, topology) = {
        let (lock, cvar) = &*TOPOLOGY_REGISTRY;
        let mut reg = lock.lock().unwrap();
        while reg.epoch == 0 {
            reg = cvar.wait(reg).unwrap();
        }
        let topology = reg.projection.values().cloned().collect::<Vec<_>>();
        if topology.is_empty() {
            bail!("production Wayland requires at least one real displayd output");
        }
        reg.clients.insert(client_id, endpoint);
        (reg.epoch, reg.sequence, topology)
    };

    let mut live_projection = topology
        .iter()
        .cloned()
        .map(|entry| (entry.geometry.output_id.clone(), entry))
        .collect::<BTreeMap<_, _>>();
    let mut outputs = output_modes_from_projection(&live_projection);
    let mut registry_guard =
        ClientRegistryGuard { client_id, outputs: outputs.clone(), scene_epoch, finalized: false };
    let mut received_fds = Vec::new();
    let mut pending_callbacks = PendingFrameCallbacks::default();
    let mut pending_feedbacks = PendingPresentationFeedbacks::default();
    let mut last_observed_presentation_generation = 0u64;
    let mut command_epoch = 0u64;
    let mut command_sequence = 0u64;
    command_sender
        .try_send(ClientCommand::InitialTopology {
            epoch: initial_epoch,
            sequence: initial_sequence,
            outputs: topology.clone(),
        })
        .map_err(|_| anyhow::anyhow!("client command endpoint initialization overflow"))?;
    let mut buffer = Vec::with_capacity(4096);
    let mut read_buf = [0u8; 4096];

    // A production Wayland connection is long-lived; idle clients must not be
    // disconnected merely because no request arrived for a fixed interval.
    stream.set_read_timeout(None)?;

    loop {
        if resync_requested.load(Ordering::Acquire) {
            core.drain_events();
            reconcile_client_topology(
                client_id,
                &command_receiver,
                &resync_requested,
                &mut core,
                &mut command_epoch,
                &mut command_sequence,
                &mut live_projection,
                &mut outputs,
                &mut registry_guard,
            )?;
            flush_pending_client_events(&stream, &mut core).map_err(|error| match error {
                ClientEventFlushError::Write(error) => anyhow::anyhow!(error),
                ClientEventFlushError::Encode(error) => error,
            })?;
        }
        while let Ok(command) = command_receiver.try_recv() {
            if apply_client_command(
                &mut core,
                command,
                &mut command_epoch,
                &mut command_sequence,
                &mut live_projection,
            )? {
                return Ok(());
            }
            outputs = output_modes_from_projection(&live_projection);
            registry_guard.outputs = outputs.clone();
            if resync_requested.load(Ordering::Acquire) {
                break;
            }
            if let Err(error) = flush_pending_client_events(&stream, &mut core) {
                match error {
                    ClientEventFlushError::Write(_) => return Ok(()),
                    ClientEventFlushError::Encode(error) => return Err(error),
                }
            }
        }
        if resync_requested.load(Ordering::Acquire) {
            continue;
        }
        outputs = output_modes_from_projection(&live_projection);
        registry_guard.outputs = outputs.clone();
        match retry_pending_canonical_scene(&outputs, scene_epoch) {
            RetryPendingOutcome::Success { generation, event } => {
                release_presented_callbacks(
                    &stream,
                    &mut core,
                    &mut pending_callbacks,
                    client_id,
                    generation,
                    &event,
                    outputs.first().map(|output| output.name.as_str()).unwrap_or_default(),
                )?;
                release_presentation_feedbacks(
                    &stream,
                    &mut core,
                    &mut pending_feedbacks,
                    client_id,
                    generation,
                    &event,
                    outputs.first().map(|output| output.name.as_str()).unwrap_or_default(),
                )?;
                last_observed_presentation_generation =
                    last_observed_presentation_generation.max(generation);
            }
            RetryPendingOutcome::Recoverable | RetryPendingOutcome::NotDue => {}
            RetryPendingOutcome::Fatal(error) => return Err(error),
        }
        if let Some((presented_generation, event)) =
            shared_presentation_since(last_observed_presentation_generation)
        {
            release_presented_callbacks(
                &stream,
                &mut core,
                &mut pending_callbacks,
                client_id,
                presented_generation,
                &event,
                outputs.first().map(|output| output.name.as_str()).unwrap_or_default(),
            )?;
            release_presentation_feedbacks(
                &stream,
                &mut core,
                &mut pending_feedbacks,
                client_id,
                presented_generation,
                &event,
                outputs.first().map(|output| output.name.as_str()).unwrap_or_default(),
            )?;
            last_observed_presentation_generation = presented_generation;
        }

        let mut poll_fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        let poll_result = unsafe { libc::poll(&mut poll_fd, 1, WAYLAND_CLIENT_POLL_TIMEOUT_MS) };
        if poll_result < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            bail!("Wayland client poll failed: {error}");
        }
        if poll_result == 0 {
            continue;
        }
        if poll_fd.revents & libc::POLLNVAL != 0 {
            bail!("Wayland client poll reported an invalid socket");
        }
        let (n, fds) = wayland_wire::fd::recv_with_fds(&stream, &mut read_buf)?;
        if n == 0 && fds.is_empty() {
            break;
        }
        if poll_fd.revents & libc::POLLERR != 0 && poll_fd.revents & libc::POLLIN == 0 {
            bail!("Wayland client poll reported a failed socket after a non-EOF read");
        }
        buffer.extend_from_slice(&read_buf[..n]);
        received_fds.extend(fds);
        if buffer.len() > MAX_WAYLAND_CLIENT_RECEIVE_BYTES {
            bail!(
                "Wayland client receive buffer exceeded {} bytes",
                MAX_WAYLAND_CLIENT_RECEIVE_BYTES
            );
        }
        if received_fds.len() > MAX_PENDING_WAYLAND_FDS {
            bail!("Wayland client pending FD budget exceeded: {}", MAX_PENDING_WAYLAND_FDS);
        }

        let mut consumed = 0;
        loop {
            let remaining = &buffer[consumed..];
            if remaining.len() < 8 {
                break;
            }

            match wayland_wire::codec::decode_message(remaining) {
                Ok(msg) => {
                    let size = msg.header.size as usize;
                    consumed += size;
                    let is_commit = msg.header.opcode.0 == 6
                        && core
                            .registry
                            .get_object(msg.header.object_id)
                            .map(|object| object.interface == "wl_surface")
                            .unwrap_or(false);
                    let is_surface_destroy = msg.header.opcode.0 == 0
                        && core
                            .registry
                            .get_object(msg.header.object_id)
                            .map(|object| object.interface == "wl_surface")
                            .unwrap_or(false);
                    let committed_surface = msg.header.object_id;
                    let keyboard_binding = if msg.header.opcode.0 == 1
                        && core
                            .registry
                            .get_object(msg.header.object_id)
                            .is_ok_and(|object| object.interface == "wl_seat")
                        && msg.payload.len() >= 4
                    {
                        Some(wayland_wire::WaylandObjectId(byteorder::LittleEndian::read_u32(
                            &msg.payload[..4],
                        )))
                    } else {
                        None
                    };

                    match core.dispatch_with_fds(msg.clone(), &mut received_fds) {
                        Ok(_) => {}
                        Err(error) => {
                            eprintln!(
                                "service=waylandd op=dispatch event=failed client_id={} object_id={} opcode={} size={} payload={} error={:?}",
                                client_id,
                                msg.header.object_id.0,
                                msg.header.opcode.0,
                                msg.header.size,
                                msg.payload.len(),
                                error,
                            );
                            return Err(error.into());
                        }
                    }
                    if let Some(keyboard_id) = keyboard_binding {
                        #[cfg(target_os = "linux")]
                        {
                            let version = core.registry.get_object(keyboard_id)?.version;
                            xkb_keymap::send_keymap(&stream, keyboard_id, version >= 4)
                                .context("production wl_keyboard keymap bootstrap")?;
                        }
                    }
                    if let Err(error) = flush_pending_client_events(&stream, &mut core) {
                        match error {
                            ClientEventFlushError::Write(_) => return Ok(()),
                            ClientEventFlushError::Encode(error) => return Err(error),
                        }
                    }
                    if is_commit {
                        let (scene_generation, committed_surfaces) =
                            upsert_client_scene(client_id, &core)?;
                        let surface = committed_surfaces.into_iter().find(|surface| {
                            surface.id
                                == format!("client-{client_id}-surface-{}", committed_surface.0)
                        });
                        let output_viewports = output_viewports_from_projection(&live_projection);
                        for callback_id in core.take_frame_callbacks(committed_surface) {
                            let intersecting_outputs = surface
                                .as_ref()
                                .map(|surface| {
                                    intersecting_output_ids(&surface.placement, &output_viewports)
                                })
                                .unwrap_or_default();
                            pending_callbacks.register(
                                client_id,
                                callback_id,
                                committed_surface.0,
                                scene_generation,
                                intersecting_outputs,
                            )?;
                        }
                        for feedback_id in core.take_presentation_feedbacks(committed_surface) {
                            let intersecting_outputs = surface
                                .as_ref()
                                .map(|surface| {
                                    intersecting_output_ids(&surface.placement, &output_viewports)
                                })
                                .unwrap_or_default();
                            if intersecting_outputs.is_empty() {
                                emit_discarded_feedback(&stream, &mut core, feedback_id)?;
                            } else {
                                pending_feedbacks.register(
                                    client_id,
                                    feedback_id,
                                    committed_surface.0,
                                    scene_generation,
                                    intersecting_outputs,
                                )?;
                            }
                        }

                        match commit_canonical_scene(&outputs, scene_epoch) {
                            Ok(presentation) => {
                                release_presented_callbacks(
                                    &stream,
                                    &mut core,
                                    &mut pending_callbacks,
                                    client_id,
                                    scene_generation,
                                    &presentation,
                                    outputs
                                        .first()
                                        .map(|output| output.name.as_str())
                                        .unwrap_or_default(),
                                )?;
                                release_presentation_feedbacks(
                                    &stream,
                                    &mut core,
                                    &mut pending_feedbacks,
                                    client_id,
                                    scene_generation,
                                    &presentation,
                                    outputs
                                        .first()
                                        .map(|output| output.name.as_str())
                                        .unwrap_or_default(),
                                )?;
                                last_observed_presentation_generation = scene_generation;
                            }
                            Err(CommitProductionSceneError::Recoverable(_)) => {
                                // Keep the Wayland connection and callback alive while the
                                // canonical scene waits for compd to return.
                            }
                            Err(CommitProductionSceneError::Fatal(error)) => return Err(error),
                        }
                    }
                    if !core.surfaces.surfaces.contains_key(&committed_surface) {
                        pending_callbacks.remove_surface(client_id, committed_surface.0);
                        if is_surface_destroy {
                            for feedback_id in
                                pending_feedbacks.remove_surface(client_id, committed_surface.0)
                            {
                                emit_discarded_feedback(
                                    &stream,
                                    &mut core,
                                    wayland_wire::WaylandObjectId(feedback_id),
                                )?;
                            }
                        }
                    }
                }
                Err(wayland_wire::WireError::Incomplete) => break,
                Err(e) => return Err(e.into()),
            }
        }

        if consumed > 0 {
            buffer.drain(0..consumed);
            sync_core_to_global_registry(&core, client_id);
        }
    }
    registry_guard.finalize()?;
    Ok(())
}

struct ClientCommandGuard {
    client_id: u64,
}

#[derive(Debug)]
enum ClientEventFlushError {
    Encode(anyhow::Error),
    Write(io::Error),
}

fn flush_pending_client_events(
    stream: &UnixStream,
    core: &mut wayland_wire::core::HeadlessWireCore,
) -> std::result::Result<(), ClientEventFlushError> {
    let mut stream = stream;
    for event in core.drain_events() {
        let encoded = wayland_wire::codec::encode_message(&event)
            .map_err(|error| ClientEventFlushError::Encode(error.into()))?;
        stream.write_all(&encoded).map_err(ClientEventFlushError::Write)?;
        core.acknowledge_event_delivery(&event)
            .map_err(|error| ClientEventFlushError::Encode(error.into()))?;
    }
    Ok(())
}

impl Drop for ClientCommandGuard {
    fn drop(&mut self) {
        TOPOLOGY_REGISTRY.0.lock().unwrap().clients.remove(&self.client_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn reconcile_client_topology(
    client_id: u64,
    command_receiver: &Receiver<ClientCommand>,
    resync_requested: &Arc<AtomicBool>,
    core: &mut wayland_wire::core::HeadlessWireCore,
    command_epoch: &mut u64,
    command_sequence: &mut u64,
    live_projection: &mut BTreeMap<String, OutputTopologyEntry>,
    outputs: &mut Vec<OutputMode>,
    registry_guard: &mut ClientRegistryGuard,
) -> Result<()> {
    let (epoch, sequence, authoritative) = {
        let (lock, _) = &*TOPOLOGY_REGISTRY;
        let reg = lock.lock().unwrap();
        while command_receiver.try_recv().is_ok() {}
        let authoritative = reg.projection.clone();
        resync_requested.store(false, Ordering::Release);
        (reg.epoch, reg.sequence, authoritative)
    };

    apply_client_command(
        core,
        ClientCommand::TopologyReset { epoch, sequence },
        command_epoch,
        command_sequence,
        live_projection,
    )?;
    let old_ids = live_projection.keys().cloned().collect::<Vec<_>>();
    for output_id in old_ids {
        apply_client_command(
            core,
            ClientCommand::RemoveGlobal { epoch, sequence, output_id, output_generation: 0 },
            command_epoch,
            command_sequence,
            live_projection,
        )?;
    }
    for output in authoritative.values() {
        apply_client_command(
            core,
            ClientCommand::AddGlobal { epoch, sequence, output: output.clone() },
            command_epoch,
            command_sequence,
            live_projection,
        )?;
    }
    apply_client_command(
        core,
        ClientCommand::RecalculateMembership { epoch, sequence },
        command_epoch,
        command_sequence,
        live_projection,
    )?;
    *outputs = output_modes_from_projection(live_projection);
    registry_guard.outputs = outputs.clone();
    let _ = client_id;
    Ok(())
}

fn output_modes_from_projection(
    projection: &BTreeMap<String, OutputTopologyEntry>,
) -> Vec<OutputMode> {
    projection
        .values()
        .map(|entry| OutputMode {
            name: entry.geometry.output_id.clone(),
            width: entry.geometry.width,
            height: entry.geometry.height,
            refresh_hz: entry.refresh_hz,
        })
        .collect()
}

fn apply_client_command(
    core: &mut wayland_wire::core::HeadlessWireCore,
    command: ClientCommand,
    epoch: &mut u64,
    sequence: &mut u64,
    projection: &mut BTreeMap<String, OutputTopologyEntry>,
) -> Result<bool> {
    if let ClientCommand::PhysicalInput { event, surface_id } = &command {
        core.inject_physical_input(wayland_wire::WaylandObjectId(*surface_id), event)
            .map_err(|error| anyhow::anyhow!(error))?;
        return Ok(false);
    }
    let (command_epoch, command_sequence) = match &command {
        ClientCommand::InitialTopology { epoch, sequence, .. }
        | ClientCommand::AddGlobal { epoch, sequence, .. }
        | ClientCommand::RemoveGlobal { epoch, sequence, .. }
        | ClientCommand::ReconfigureOutput { epoch, sequence, .. }
        | ClientCommand::RecalculateMembership { epoch, sequence }
        | ClientCommand::TopologyReset { epoch, sequence }
        | ClientCommand::Disconnect { epoch, sequence } => (*epoch, *sequence),
        ClientCommand::PhysicalInput { .. } => (*epoch, *sequence),
    };
    if matches!(command, ClientCommand::TopologyReset { .. }) {
        if *epoch != 0 && command_epoch == *epoch && command_sequence < *sequence {
            return Ok(false);
        }
        *epoch = command_epoch;
        *sequence = command_sequence;
        return Ok(false);
    }
    if *epoch != 0 && command_epoch != *epoch {
        if command_epoch < *epoch {
            return Ok(false);
        }
        bail!("client topology command epoch mismatch");
    }
    if command_sequence < *sequence {
        return Ok(false);
    }
    *epoch = command_epoch;
    *sequence = command_sequence;
    match command {
        ClientCommand::InitialTopology { outputs, .. } => {
            for output in outputs {
                projection.insert(output.geometry.output_id.clone(), output.clone());
                core.add_topology_output(
                    &output.geometry.output_id,
                    output.geometry.origin_x,
                    output.geometry.origin_y,
                    output.geometry.width as i32,
                    output.geometry.height as i32,
                    (1_000_000_000u64 / output.refresh_hz.max(1) as u64) as u32,
                    output.scale,
                );
            }
        }
        ClientCommand::AddGlobal { output, .. } => {
            projection.insert(output.geometry.output_id.clone(), output.clone());
            core.add_topology_output(
                &output.geometry.output_id,
                output.geometry.origin_x,
                output.geometry.origin_y,
                output.geometry.width as i32,
                output.geometry.height as i32,
                (1_000_000_000u64 / output.refresh_hz.max(1) as u64) as u32,
                output.scale,
            )
        }
        ClientCommand::RemoveGlobal { output_id, .. } => {
            projection.remove(&output_id);
            core.remove_topology_output(&output_id)
        }
        ClientCommand::ReconfigureOutput { output, .. } => {
            projection.insert(output.geometry.output_id.clone(), output.clone());
            core.reconfigure_topology_output(
                &output.geometry.output_id,
                output.geometry.origin_x,
                output.geometry.origin_y,
                output.geometry.width as i32,
                output.geometry.height as i32,
                (1_000_000_000u64 / output.refresh_hz.max(1) as u64) as u32,
                output.scale,
            )
            .map_err(|error| anyhow::anyhow!(error))?
        }
        ClientCommand::RecalculateMembership { .. } => {
            core.recalculate_surface_membership().map_err(|error| anyhow::anyhow!(error))?;
        }
        ClientCommand::TopologyReset { .. } => {}
        ClientCommand::Disconnect { .. } => return Ok(true),
        ClientCommand::PhysicalInput { .. } => {}
    }
    Ok(false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingFrameCallback {
    callback_id: u32,
    client_id: u64,
    surface_id: u32,
    scene_generation: u64,
    intersecting_outputs: Vec<String>,
}

#[derive(Debug, Default)]
struct PendingFrameCallbacks {
    callbacks: BTreeMap<(u64, u32), PendingFrameCallback>,
}

impl PendingFrameCallbacks {
    fn register(
        &mut self,
        client_id: u64,
        callback_id: wayland_wire::WaylandObjectId,
        surface_id: u32,
        scene_generation: u64,
        mut intersecting_outputs: Vec<String>,
    ) -> Result<()> {
        intersecting_outputs.sort();
        intersecting_outputs.dedup();
        let key = (client_id, callback_id.0);
        if self.callbacks.contains_key(&key) {
            bail!(
                "duplicate frame callback identity client={client_id} callback={}",
                callback_id.0
            );
        }
        if self.callbacks.len() >= MAX_PENDING_FRAME_CALLBACKS {
            bail!("pending frame callback budget exhausted: {}", MAX_PENDING_FRAME_CALLBACKS);
        }
        self.callbacks.insert(
            key,
            PendingFrameCallback {
                callback_id: callback_id.0,
                client_id,
                surface_id,
                scene_generation,
                intersecting_outputs,
            },
        );
        Ok(())
    }

    fn release_for_presented(
        &mut self,
        client_id: u64,
        presented_scene_generation: u64,
        output_id: &str,
    ) -> Vec<u32> {
        let keys: Vec<_> = self
            .callbacks
            .iter()
            .filter(|(_, callback)| {
                callback.client_id == client_id
                    && callback.scene_generation <= presented_scene_generation
                    && callback.intersecting_outputs.iter().any(|output| output == output_id)
            })
            .map(|(key, _)| *key)
            .collect();
        keys.into_iter()
            .filter_map(|key| self.callbacks.remove(&key).map(|callback| callback.callback_id))
            .collect()
    }

    fn remove_surface(&mut self, client_id: u64, surface_id: u32) {
        self.callbacks.retain(|_, callback| {
            !(callback.client_id == client_id && callback.surface_id == surface_id)
        });
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.callbacks.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingPresentationFeedback {
    feedback_id: u32,
    client_id: u64,
    surface_id: u32,
    scene_generation: u64,
    intersecting_outputs: Vec<String>,
}

#[derive(Debug, Default)]
struct PendingPresentationFeedbacks {
    feedbacks: BTreeMap<(u64, u32), PendingPresentationFeedback>,
}

impl PendingPresentationFeedbacks {
    fn register(
        &mut self,
        client_id: u64,
        feedback_id: wayland_wire::WaylandObjectId,
        surface_id: u32,
        scene_generation: u64,
        mut intersecting_outputs: Vec<String>,
    ) -> Result<()> {
        intersecting_outputs.sort();
        intersecting_outputs.dedup();
        let key = (client_id, feedback_id.0);
        if self.feedbacks.contains_key(&key) {
            bail!(
                "duplicate presentation feedback identity client={client_id} feedback={}",
                feedback_id.0
            );
        }
        if self.feedbacks.len() >= MAX_PENDING_PRESENTATION_FEEDBACKS {
            bail!(
                "pending presentation feedback budget exhausted: {}",
                MAX_PENDING_PRESENTATION_FEEDBACKS
            );
        }
        self.feedbacks.insert(
            key,
            PendingPresentationFeedback {
                feedback_id: feedback_id.0,
                client_id,
                surface_id,
                scene_generation,
                intersecting_outputs,
            },
        );
        Ok(())
    }

    fn resolve_for_presented(
        &mut self,
        client_id: u64,
        presented_generation: u64,
        output_id: &str,
    ) -> (Vec<u32>, Vec<u32>) {
        let keys: Vec<_> = self
            .feedbacks
            .iter()
            .filter(|(_, feedback)| {
                feedback.client_id == client_id
                    && (feedback.scene_generation < presented_generation
                        || (feedback.scene_generation == presented_generation
                            && feedback
                                .intersecting_outputs
                                .iter()
                                .any(|output| output == output_id)))
            })
            .map(|(key, _)| *key)
            .collect();
        let mut presented = Vec::new();
        let mut discarded = Vec::new();
        for key in keys {
            if let Some(feedback) = self.feedbacks.remove(&key) {
                if feedback.scene_generation == presented_generation
                    && feedback.intersecting_outputs.iter().any(|output| output == output_id)
                {
                    presented.push(feedback.feedback_id);
                } else {
                    discarded.push(feedback.feedback_id);
                }
            }
        }
        (presented, discarded)
    }

    fn remove_surface(&mut self, client_id: u64, surface_id: u32) -> Vec<u32> {
        let ids = self
            .feedbacks
            .iter()
            .filter(|(_, feedback)| {
                feedback.client_id == client_id && feedback.surface_id == surface_id
            })
            .map(|(_, feedback)| feedback.feedback_id)
            .collect();
        self.feedbacks.retain(|_, feedback| {
            !(feedback.client_id == client_id && feedback.surface_id == surface_id)
        });
        ids
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.feedbacks.len()
    }
}

fn output_viewports_from_projection(
    projection: &BTreeMap<String, OutputTopologyEntry>,
) -> Vec<(String, waybroker_common::Rect)> {
    projection
        .values()
        .map(|output| {
            (
                output.geometry.output_id.clone(),
                waybroker_common::Rect {
                    x: output.geometry.origin_x,
                    y: output.geometry.origin_y,
                    width: output.geometry.width,
                    height: output.geometry.height,
                },
            )
        })
        .collect()
}

fn intersecting_output_ids(
    placement: &SurfacePlacement,
    output_viewports: &[(String, waybroker_common::Rect)],
) -> Vec<String> {
    output_viewports
        .iter()
        .filter_map(|(output_id, viewport)| {
            let right = i64::from(placement.x) + i64::from(placement.width);
            let bottom = i64::from(placement.y) + i64::from(placement.height);
            let viewport_right = i64::from(viewport.x) + i64::from(viewport.width);
            let viewport_bottom = i64::from(viewport.y) + i64::from(viewport.height);
            (placement.visible
                && i64::from(placement.x) < viewport_right
                && right > i64::from(viewport.x)
                && i64::from(placement.y) < viewport_bottom
                && bottom > i64::from(viewport.y))
            .then(|| output_id.clone())
        })
        .collect()
}

struct ClientRegistryGuard {
    client_id: u64,
    outputs: Vec<OutputMode>,
    scene_epoch: u64,
    finalized: bool,
}

impl ClientRegistryGuard {
    fn finalize(&mut self) -> Result<()> {
        if self.finalized {
            return Ok(());
        }
        remove_client_from_global_registry(self.client_id);
        remove_client_scene(self.client_id);
        invalidate_client_pixel_payloads(self.client_id);
        self.finalized = true;
        commit_canonical_scene(&self.outputs, self.scene_epoch)
            .map(|_| ())
            .map_err(|err| anyhow::anyhow!(err))
            .map_err(|err| {
                eprintln!(
                    "service=waylandd op=canonical_recommit event=failed client_id={} reason={:?}",
                    self.client_id, err
                );
                err
            })
    }
}

impl Drop for ClientRegistryGuard {
    fn drop(&mut self) {
        if !self.finalized {
            if let Err(err) = self.finalize() {
                eprintln!(
                    "service=waylandd op=canonical_recommit event=aborted_disconnect_failed client_id={} reason={:?}",
                    self.client_id, err
                );
            }
        }
    }
}

fn production_scene_surfaces_for_generation(
    client_id: u64,
    core: &wayland_wire::core::HeadlessWireCore,
    scene_generation: u64,
) -> (Vec<SurfaceSnapshot>, Vec<PixelTransportPayload>) {
    let mut payloads = Vec::new();
    let surfaces = core
        .surfaces
        .surfaces
        .iter()
        .filter_map(|(id, surface)| {
            let buffer_id = surface.current.buffer_id?;
            let buffer = core.shm.buffers.get(&buffer_id)?;
            let surface_id = format!("client-{client_id}-surface-{}", id.0);
            let handle = PixelTransportHandle {
                client_id,
                surface_id: surface_id.clone(),
                buffer_generation: buffer_id.0 as u64,
                scene_generation,
            };

            let pixels = read_shm_buffer(buffer);
            let pixel_transport = if pixels.is_empty() {
                None
            } else {
                payloads.push(PixelTransportPayload {
                    handle: handle.clone(),
                    pixels,
                    width: buffer.width.max(0) as u32,
                    height: buffer.height.max(0) as u32,
                    stride: buffer.stride.max(0) as u32,
                    format: buffer.format,
                });
                Some(handle)
            };

            Some(SurfaceSnapshot {
                id: surface_id,
                app_id: "production-app".into(),
                placement: SurfacePlacement {
                    x: surface.current.offset_x,
                    y: surface.current.offset_y,
                    width: buffer.width.max(0) as u32,
                    height: buffer.height.max(0) as u32,
                    z: 0,
                    visible: true,
                },
                buffer_handle: Some(buffer_id.0.to_string()),
                buffer_generation: buffer_id.0 as u64,
                damage_rects: surface
                    .current
                    .damage
                    .iter()
                    .map(|r| waybroker_common::Rect {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    })
                    .collect(),
                pixel_transport,
                layer_class: 0,
                creation_sequence: id.0 as u64,
            })
        })
        .collect();

    (surfaces, payloads)
}

#[cfg(test)]
fn production_scene_surfaces(
    client_id: u64,
    core: &wayland_wire::core::HeadlessWireCore,
) -> (Vec<SurfaceSnapshot>, Vec<PixelTransportPayload>) {
    production_scene_surfaces_for_generation(client_id, core, next_canonical_scene_generation())
}

fn stamp_scene_generation(
    surfaces: &mut [SurfaceSnapshot],
    payloads: &mut [PixelTransportPayload],
    scene_generation: u64,
) {
    for surface in surfaces {
        if let Some(handle) = surface.pixel_transport.as_mut() {
            handle.scene_generation = scene_generation;
        }
    }
    for payload in payloads {
        payload.handle.scene_generation = scene_generation;
    }
}

fn replace_client_pixel_payloads(
    client_id: u64,
    payloads: Vec<PixelTransportPayload>,
) -> Result<()> {
    let mut store = PIXEL_TRANSPORT.lock().unwrap();

    let incoming_bytes = payloads.iter().try_fold(0usize, |total, payload| {
        total
            .checked_add(payload.pixels.len())
            .ok_or_else(|| anyhow::anyhow!("PixelTransport replacement byte accounting overflow"))
    })?;
    let retained_other_bytes =
        store.total_bytes().saturating_sub(store.bytes_for_client(client_id));
    let next_total_bytes = retained_other_bytes
        .checked_add(incoming_bytes)
        .ok_or_else(|| anyhow::anyhow!("PixelTransport retained byte accounting overflow"))?;
    if next_total_bytes > MAX_SCENE_PIXEL_BYTES {
        bail!(
            "retained PixelTransport byte budget exceeded: {} > {}",
            next_total_bytes,
            MAX_SCENE_PIXEL_BYTES
        );
    }

    let retained_other_count = store.len().saturating_sub(store.len_for_client(client_id));
    let next_payload_count = retained_other_count
        .checked_add(payloads.len())
        .ok_or_else(|| anyhow::anyhow!("PixelTransport retained payload accounting overflow"))?;
    if next_payload_count > MAX_SCENE_PIXEL_PAYLOADS {
        bail!(
            "retained PixelTransport payload budget exceeded: {} > {}",
            next_payload_count,
            MAX_SCENE_PIXEL_PAYLOADS
        );
    }

    store
        .replace_client(client_id, payloads)
        .map_err(|err| anyhow::anyhow!("PixelTransport replacement failed: {err:?}"))
}

fn upsert_client_scene(
    client_id: u64,
    core: &wayland_wire::core::HeadlessWireCore,
) -> Result<(u64, Vec<SurfaceSnapshot>)> {
    let (mut surfaces, mut payloads) = production_scene_surfaces_for_generation(client_id, core, 0);

    let mut scene = CANONICAL_SCENE.lock().unwrap();
    let scene_generation = scene.generation.saturating_add(1);
    stamp_scene_generation(&mut surfaces, &mut payloads, scene_generation);
    validate_scene_budget(&surfaces, &payloads)?;

    // Replace this client's transport set before publishing the canonical
    // generation. No callback can therefore observe a new generation paired
    // with stale transport ownership.
    let other_surface_count = scene
        .clients
        .iter()
        .filter(|(existing_client_id, _)| **existing_client_id != client_id)
        .try_fold(0usize, |total, (_, existing_surfaces)| {
            total
                .checked_add(existing_surfaces.len())
                .ok_or_else(|| anyhow::anyhow!("canonical surface accounting overflow"))
        })?;
    let next_surface_count = other_surface_count
        .checked_add(surfaces.len())
        .ok_or_else(|| anyhow::anyhow!("canonical surface accounting overflow"))?;
    if next_surface_count > MAX_SCENE_SURFACES {
        bail!(
            "canonical scene surface budget exceeded: {} > {}",
            next_surface_count,
            MAX_SCENE_SURFACES
        );
    }

    replace_client_pixel_payloads(client_id, payloads)?;
    scene.generation = scene_generation;
    scene.clients.insert(client_id, surfaces.clone());

    Ok((scene_generation, surfaces))
}

#[cfg(test)]
fn next_canonical_scene_generation() -> u64 {
    CANONICAL_SCENE.lock().unwrap().generation.saturating_add(1)
}

fn invalidate_client_pixel_payloads(client_id: u64) {
    PIXEL_TRANSPORT.lock().unwrap().invalidate_client(client_id);
}

fn remove_client_scene(client_id: u64) {
    let mut scene = CANONICAL_SCENE.lock().unwrap();
    if scene.clients.remove(&client_id).is_some() {
        scene.generation = scene.generation.saturating_add(1);
    }
}

struct CanonicalSceneState {
    generation: u64,
    clients: std::collections::BTreeMap<u64, Vec<SurfaceSnapshot>>,
    pending: Option<PendingCanonicalCommit>,
    last_accepted_generation: u64,
    last_presented_generation: u64,
    last_presentation: Option<DisplayEvent>,
    retry_delay: Duration,
    next_retry_at: Option<Instant>,
}

impl Default for CanonicalSceneState {
    fn default() -> Self {
        Self {
            generation: 0,
            clients: BTreeMap::new(),
            pending: None,
            last_accepted_generation: 0,
            last_presented_generation: 0,
            last_presentation: None,
            retry_delay: SCENE_RETRY_INITIAL,
            next_retry_at: None,
        }
    }
}

fn record_scene_commit_outcome(
    scene: &mut CanonicalSceneState,
    generation: u64,
    event: &DisplayEvent,
) {
    if scene
        .pending
        .as_ref()
        .map(|pending| should_clear_pending_commit(generation, pending.generation))
        .unwrap_or(false)
    {
        scene.pending = None;
    }
    if generation > scene.last_accepted_generation {
        scene.last_accepted_generation = generation;
    }
    if matches!(event, DisplayEvent::FramePresented { .. })
        && generation >= scene.last_presented_generation
    {
        scene.last_presented_generation = generation;
        scene.last_presentation = Some(event.clone());
    }
    reset_scene_retry(scene);
}

fn classify_presentation_rejection(reason: String) -> CommitProductionSceneError {
    if reason.contains("still pending") {
        CommitProductionSceneError::Recoverable(anyhow::anyhow!("presentation pending: {reason}"))
    } else {
        CommitProductionSceneError::Fatal(anyhow::anyhow!("presentation rejected: {reason}"))
    }
}

struct PendingCanonicalCommit {
    generation: u64,
    surfaces: Vec<SurfaceSnapshot>,
    #[cfg(test)]
    pixel_payloads: Vec<PixelTransportPayload>,
    reason: String,
}

#[derive(Debug)]
enum CommitProductionSceneError {
    Recoverable(anyhow::Error),
    Fatal(anyhow::Error),
}

impl std::fmt::Display for CommitProductionSceneError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Recoverable(error) => {
                write!(formatter, "recoverable scene transport failure: {error}")
            }
            Self::Fatal(error) => write!(formatter, "scene publication failure: {error}"),
        }
    }
}

impl std::error::Error for CommitProductionSceneError {}

fn coalesce_pending_commit(scene: &mut CanonicalSceneState, candidate: PendingCanonicalCommit) {
    let replace = scene
        .pending
        .as_ref()
        .map(|pending| candidate.generation >= pending.generation)
        .unwrap_or(true);
    if replace {
        scene.pending = Some(candidate);
    }
}

fn schedule_scene_retry(scene: &mut CanonicalSceneState) {
    scene.next_retry_at = Some(Instant::now() + scene.retry_delay);
    scene.retry_delay = std::cmp::min(scene.retry_delay.saturating_mul(2), SCENE_RETRY_MAX);
}

fn reset_scene_retry(scene: &mut CanonicalSceneState) {
    scene.retry_delay = SCENE_RETRY_INITIAL;
    scene.next_retry_at = None;
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
struct SceneOrderKey {
    layer_class: u32,
    z_index: i32,
    creation_sequence: u64,
    stable_surface_id: String,
}

fn canonical_scene_surfaces_from(scene: &CanonicalSceneState) -> (u64, Vec<SurfaceSnapshot>) {
    let surfaces: Vec<_> = scene.clients.values().flat_map(|items| items.iter().cloned()).collect();
    (scene.generation, order_scene_surfaces(surfaces))
}

fn order_scene_surfaces(mut surfaces: Vec<SurfaceSnapshot>) -> Vec<SurfaceSnapshot> {
    surfaces.sort_by_key(|surface| SceneOrderKey {
        layer_class: surface.layer_class,
        z_index: surface.placement.z,
        creation_sequence: surface.creation_sequence,
        stable_surface_id: surface.id.clone(),
    });
    for (z, surface) in surfaces.iter_mut().enumerate() {
        surface.placement.z = z as i32;
    }
    surfaces
}

fn commit_canonical_scene(
    outputs: &[OutputMode],
    scene_epoch: u64,
) -> std::result::Result<DisplayEvent, CommitProductionSceneError> {
    // Only one canonical scene publication owns a large transport snapshot at a
    // time. The permit is not a mutex guard and no mutex is held across IPC.
    let _commit_permit = SceneCommitPermit::acquire();

    let (generation, surfaces, pixel_payloads) = {
        // Snapshot canonical metadata and its exact generation-bound payloads
        // under the same lock order used by upsert (scene -> PixelTransport).
        // This prevents a concurrent client commit from invalidating payloads
        // between metadata capture and transport resolution.
        let mut scene = CANONICAL_SCENE.lock().unwrap();
        if scene
            .pending
            .as_ref()
            .map(|pending| pending.generation < scene.generation)
            .unwrap_or(false)
        {
            scene.pending = None;
        }

        if scene.pending.is_none() && scene.last_accepted_generation >= scene.generation {
            if scene.last_presented_generation >= scene.generation
                && let Some(event) = scene.last_presentation.clone()
            {
                return Ok(event);
            }
            return Ok(DisplayEvent::PresentationSkipped {
                commit_id: 0,
                reason: "generation already accepted without presentation obligation".into(),
            });
        }

        let (generation, surfaces) = match pending_replay_commit(&scene) {
            Some((generation, surfaces, reason)) => {
                eprintln!(
                    "service=waylandd op=canonical_recommit event=retry generation={} reason={}",
                    generation, reason
                );
                (generation, surfaces)
            }
            None => canonical_scene_surfaces_from(&scene),
        };

        let store = PIXEL_TRANSPORT.lock().unwrap();
        let pixel_payloads = resolve_pixel_payloads_for_surfaces_from_store(&store, &surfaces);
        (generation, surfaces, pixel_payloads)
    };

    let usage = validate_scene_budget(&surfaces, &pixel_payloads)
        .map_err(CommitProductionSceneError::Fatal)?;
    if usage.pixel_payloads > 0 {
        println!(
            "service=waylandd op=scene_admission event=accepted generation={} surfaces={} payloads={} bytes={}",
            generation, usage.surfaces, usage.pixel_payloads, usage.pixel_bytes
        );
    }

    let publication_epoch = if generation == 0 { 0 } else { scene_epoch };
    match commit_production_scene(&surfaces, pixel_payloads, generation, publication_epoch, outputs)
    {
        Ok(event) => {
            let mut scene = CANONICAL_SCENE.lock().unwrap();
            record_scene_commit_outcome(&mut scene, generation, &event);
            Ok(event)
        }
        Err(err @ CommitProductionSceneError::Recoverable(_)) => {
            let mut scene = CANONICAL_SCENE.lock().unwrap();
            let current_generation = scene.generation;
            let current_pending_generation =
                scene.pending.as_ref().map(|pending| pending.generation).unwrap_or(0);
            if should_store_pending_commit(
                generation,
                current_generation,
                current_pending_generation,
            ) {
                coalesce_pending_commit(
                    &mut scene,
                    PendingCanonicalCommit {
                        generation,
                        surfaces,
                        #[cfg(test)]
                        pixel_payloads: Vec::new(),
                        reason: err.to_string(),
                    },
                );
            }
            schedule_scene_retry(&mut scene);
            Err(err)
        }
        Err(err @ CommitProductionSceneError::Fatal(_)) => Err(err),
    }
}

enum RetryPendingOutcome {
    Recoverable,
    Fatal(anyhow::Error),
    Success { generation: u64, event: Box<DisplayEvent> },
    NotDue,
}

fn retry_pending_canonical_scene(outputs: &[OutputMode], scene_epoch: u64) -> RetryPendingOutcome {
    let due = {
        let scene = CANONICAL_SCENE.lock().unwrap();
        scene.pending.is_some()
            && scene.next_retry_at.map(|deadline| Instant::now() >= deadline).unwrap_or(false)
    };
    if !due {
        return RetryPendingOutcome::NotDue;
    }
    match commit_canonical_scene(outputs, scene_epoch) {
        Ok(event) => {
            let scene = CANONICAL_SCENE.lock().unwrap();
            let generation = if matches!(event, DisplayEvent::FramePresented { .. }) {
                scene.last_presented_generation
            } else {
                scene.last_accepted_generation
            };
            RetryPendingOutcome::Success { generation, event: Box::new(event) }
        }
        Err(CommitProductionSceneError::Recoverable(_)) => RetryPendingOutcome::Recoverable,
        Err(CommitProductionSceneError::Fatal(error)) => RetryPendingOutcome::Fatal(error),
    }
}

fn shared_presentation_since(last_generation: u64) -> Option<(u64, DisplayEvent)> {
    let scene = CANONICAL_SCENE.lock().unwrap();
    if scene.last_presented_generation <= last_generation {
        return None;
    }
    match scene.last_presentation.clone() {
        Some(event @ DisplayEvent::FramePresented { .. }) => {
            Some((scene.last_presented_generation, event))
        }
        _ => None,
    }
}

fn emit_discarded_feedback(
    stream: &UnixStream,
    core: &mut wayland_wire::core::HeadlessWireCore,
    feedback_id: wayland_wire::WaylandObjectId,
) -> Result<()> {
    let event = wayland_wire::codec::encode_event(
        feedback_id,
        wayland_wire::WaylandOpcode(2),
        &[],
        &core.registry,
    )?;
    let mut writer = stream;
    writer.write_all(&wayland_wire::codec::encode_message(&event)?)?;
    write_delete_id(stream, core, feedback_id)?;
    Ok(())
}

fn write_delete_id(
    stream: &UnixStream,
    core: &mut wayland_wire::core::HeadlessWireCore,
    object_id: wayland_wire::WaylandObjectId,
) -> Result<()> {
    core.registry.destroy_object(object_id)?;
    let mut payload = vec![0u8; 4];
    byteorder::LittleEndian::write_u32(&mut payload, object_id.0);
    let event = wayland_wire::WaylandMessage::new(
        wayland_wire::WaylandObjectId::DISPLAY,
        wayland_wire::WaylandOpcode(1),
        payload,
    );
    let mut writer = stream;
    writer.write_all(&wayland_wire::codec::encode_message(&event)?)?;
    core.acknowledge_event_delivery(&event)?;
    Ok(())
}

fn release_presentation_feedbacks(
    stream: &UnixStream,
    core: &mut wayland_wire::core::HeadlessWireCore,
    pending: &mut PendingPresentationFeedbacks,
    client_id: u64,
    presented_generation: u64,
    presentation: &DisplayEvent,
    output_id: &str,
) -> Result<()> {
    let DisplayEvent::FramePresented { timestamp, refresh_ns, seq, flags, .. } = presentation
    else {
        return Ok(());
    };
    let (presented, discarded) =
        pending.resolve_for_presented(client_id, presented_generation, output_id);
    let sec_hi = (*timestamp >> 32) as u32;
    let sec_lo = *timestamp as u32;
    let nsec = (*timestamp % 1_000_000_000) as u32;
    let args = [
        wayland_wire::WireArg::Uint(sec_hi),
        wayland_wire::WireArg::Uint(sec_lo),
        wayland_wire::WireArg::Uint(nsec),
        wayland_wire::WireArg::Uint(*refresh_ns),
        wayland_wire::WireArg::Uint((*seq >> 32) as u32),
        wayland_wire::WireArg::Uint(*seq as u32),
        wayland_wire::WireArg::Uint(*flags),
    ];
    let mut writer = stream;
    for feedback_id in presented {
        let event = wayland_wire::codec::encode_event(
            wayland_wire::WaylandObjectId(feedback_id),
            wayland_wire::WaylandOpcode(1),
            &args,
            &core.registry,
        )?;
        writer.write_all(&wayland_wire::codec::encode_message(&event)?)?;
        write_delete_id(stream, core, wayland_wire::WaylandObjectId(feedback_id))?;
    }
    for feedback_id in discarded {
        let event = wayland_wire::codec::encode_event(
            wayland_wire::WaylandObjectId(feedback_id),
            wayland_wire::WaylandOpcode(2),
            &[],
            &core.registry,
        )?;
        writer.write_all(&wayland_wire::codec::encode_message(&event)?)?;
    }
    Ok(())
}

fn release_presented_callbacks(
    stream: &UnixStream,
    core: &mut wayland_wire::core::HeadlessWireCore,
    pending_callbacks: &mut PendingFrameCallbacks,
    client_id: u64,
    scene_generation: u64,
    presentation: &DisplayEvent,
    output_id: &str,
) -> Result<()> {
    let DisplayEvent::FramePresented { .. } = presentation else {
        return Ok(());
    };
    let generation = scene_generation;
    for callback_id in pending_callbacks.release_for_presented(client_id, generation, output_id) {
        let mut payload = vec![0u8; 4];
        byteorder::LittleEndian::write_u32(&mut payload, 0);
        let event = wayland_wire::WaylandMessage::new(
            wayland_wire::WaylandObjectId(callback_id),
            wayland_wire::WaylandOpcode(0),
            payload,
        );
        let mut writer = stream;
        writer.write_all(&wayland_wire::codec::encode_message(&event)?)?;
        write_delete_id(stream, core, wayland_wire::WaylandObjectId(callback_id))?;
    }
    Ok(())
}

fn pending_replay_commit(
    scene: &CanonicalSceneState,
) -> Option<(u64, Vec<SurfaceSnapshot>, String)> {
    let pending = scene.pending.as_ref()?;
    (pending.generation >= scene.generation)
        .then(|| (pending.generation, pending.surfaces.clone(), pending.reason.clone()))
}

fn resolve_pixel_payloads_for_surfaces_from_store(
    store: &PixelTransportStore,
    surfaces: &[SurfaceSnapshot],
) -> Vec<PixelTransportPayload> {
    surfaces
        .iter()
        .filter_map(|surface| {
            surface.pixel_transport.as_ref().and_then(|handle| store.lookup(handle).cloned())
        })
        .collect()
}

fn should_store_pending_commit(
    failed_generation: u64,
    current_generation: u64,
    current_pending_generation: u64,
) -> bool {
    failed_generation >= current_generation && failed_generation >= current_pending_generation
}

fn should_clear_pending_commit(success_generation: u64, pending_generation: u64) -> bool {
    pending_generation <= success_generation
}

fn generate_scene_epoch() -> u64 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
    nanos ^ ((std::process::id() as u64) << 32)
}

fn read_shm_buffer(buffer: &wayland_wire::shm::ShmBuffer) -> Vec<u8> {
    let len = buffer.byte_len().unwrap_or(0);
    if len == 0 {
        return Vec::new();
    }
    let backing = match buffer.backing.lock() {
        Ok(backing) => backing,
        Err(_) => return Vec::new(),
    };
    match &*backing {
        wayland_wire::shm::ShmPoolStorage::FakeMemory(bytes) => {
            if len > MAX_SINGLE_PIXEL_PAYLOAD_BYTES {
                return Vec::new();
            }
            let start = buffer.offset.max(0) as usize;
            let Some(src) = bytes.get(start..start.saturating_add(len)) else {
                return Vec::new();
            };
            copy_bytes_accel(src)
        }
        wayland_wire::shm::ShmPoolStorage::ReceivedFd(fd) => {
            if len > MAX_SINGLE_PIXEL_PAYLOAD_BYTES {
                return Vec::new();
            }
            let mut pixels = vec![0u8; len];
            let read = unsafe {
                libc::pread(
                    fd.0.as_raw_fd(),
                    pixels.as_mut_ptr().cast(),
                    pixels.len(),
                    buffer.offset.max(0) as libc::off_t,
                )
            };
            if read == len as isize { pixels } else { Vec::new() }
        }
    }
}

fn commit_production_scene(
    surfaces: &[SurfaceSnapshot],
    pixel_payloads: Vec<PixelTransportPayload>,
    scene_generation: u64,
    scene_epoch: u64,
    outputs: &[OutputMode],
) -> std::result::Result<DisplayEvent, CommitProductionSceneError> {
    validate_scene_budget(surfaces, &pixel_payloads).map_err(CommitProductionSceneError::Fatal)?;
    let mut stream = connect_service_socket(ServiceRole::Compd)
        .context("production Wayland requires compd")
        .map_err(CommitProductionSceneError::Recoverable)?;
    stream
        .set_read_timeout(Some(IPC_SCENE_IO_TIMEOUT))
        .map_err(|error| CommitProductionSceneError::Recoverable(error.into()))?;
    stream
        .set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))
        .map_err(|error| CommitProductionSceneError::Recoverable(error.into()))?;
    let output = outputs.first().ok_or_else(|| {
        CommitProductionSceneError::Recoverable(anyhow::anyhow!("displayd returned no output"))
    })?;
    let command = DisplayCommand::CommitScene {
        target: CommitTarget::Output { name: output.name.clone() },
        focus: FocusTarget::None,
        selection: WaylandSelectionState::default(),
        surfaces: surfaces.to_vec(),
        pixel_payloads,
        scene_epoch,
        scene_generation,
    };
    send_ipc_display_command(&mut stream, ServiceRole::Waylandd, ServiceRole::Compd, &command)
        .map_err(CommitProductionSceneError::Recoverable)?;
    let mut reader = BufReader::new(stream);
    let response: IpcEnvelope =
        read_ipc_envelope(&mut reader).map_err(CommitProductionSceneError::Recoverable)?;
    if response.source != ServiceRole::Compd || response.destination != ServiceRole::Waylandd {
        return Err(CommitProductionSceneError::Fatal(anyhow::anyhow!(
            "invalid compd response routing: {:?} -> {:?}",
            response.source,
            response.destination
        )));
    }
    let commit_id = match response.kind {
        MessageKind::DisplayEvent(DisplayEvent::SceneCommitted { commit_id, .. }) => commit_id,
        MessageKind::DisplayEvent(DisplayEvent::Rejected { reason }) => {
            return Err(CommitProductionSceneError::Fatal(anyhow::anyhow!(
                "scene commit rejected: {reason}"
            )));
        }
        other => {
            return Err(CommitProductionSceneError::Fatal(anyhow::anyhow!(
                "scene commit failed before presentation: {other:?}"
            )));
        }
    };

    let mut feedback_stream = connect_service_socket(ServiceRole::Compd)
        .map_err(CommitProductionSceneError::Recoverable)?;
    feedback_stream
        .set_read_timeout(Some(IPC_SCENE_IO_TIMEOUT))
        .map_err(|error| CommitProductionSceneError::Recoverable(error.into()))?;
    feedback_stream
        .set_write_timeout(Some(IPC_SCENE_IO_TIMEOUT))
        .map_err(|error| CommitProductionSceneError::Recoverable(error.into()))?;
    let feedback_request = IpcEnvelope::new(
        ServiceRole::Waylandd,
        ServiceRole::Compd,
        MessageKind::DisplayCommand(DisplayCommand::GetPresentationFeedback { commit_id }),
    );
    send_ipc_envelope(&mut feedback_stream, &feedback_request)
        .map_err(CommitProductionSceneError::Recoverable)?;
    let mut feedback_reader = BufReader::new(feedback_stream);
    let feedback: IpcEnvelope =
        read_ipc_envelope(&mut feedback_reader).map_err(CommitProductionSceneError::Recoverable)?;
    if feedback.source != ServiceRole::Compd || feedback.destination != ServiceRole::Waylandd {
        return Err(CommitProductionSceneError::Fatal(anyhow::anyhow!(
            "invalid presentation response routing: {:?} -> {:?}",
            feedback.source,
            feedback.destination
        )));
    }
    match feedback.kind {
        MessageKind::DisplayEvent(event @ DisplayEvent::FramePresented { .. }) => Ok(event),
        MessageKind::DisplayEvent(event @ DisplayEvent::PresentationSkipped { .. }) => Ok(event),
        MessageKind::DisplayEvent(DisplayEvent::Rejected { reason }) => {
            Err(classify_presentation_rejection(reason))
        }
        other => Err(CommitProductionSceneError::Fatal(anyhow::anyhow!(
            "scene commit did not reach presentation: {other:?}"
        ))),
    }
}

fn sync_core_to_global_registry(core: &wayland_wire::core::HeadlessWireCore, client_id: u64) {
    let mut global = GLOBAL_REGISTRY.lock().unwrap();
    if let Some(ref mut reg) = *global {
        let prefix = format!("client-{client_id}-");
        reg.surfaces.retain(|surface| !surface.id.starts_with(&prefix));
        for (id, surf) in &core.surfaces.surfaces {
            let role = match core.surfaces.roles.get(id) {
                Some(wayland_wire::surface::SurfaceRoleKind::XdgSurface) => {
                    WaylandSurfaceRole::Toplevel
                }
                Some(wayland_wire::surface::SurfaceRoleKind::Popup) => WaylandSurfaceRole::Popup,
                Some(wayland_wire::surface::SurfaceRoleKind::LayerSurface) => {
                    WaylandSurfaceRole::Layer(waybroker_common::LayerMetadata::default())
                }
                _ => WaylandSurfaceRole::Toplevel,
            };

            reg.surfaces.push(WaylandSurfaceState {
                id: format!("client-{client_id}-surface-{}", id.0),
                app_id: "production-app".to_string(),
                role,
                mapped: surf.current.buffer_id.is_some(),
                buffer_attached: surf.current.buffer_id.is_some(),
                buffer_handle: surf.current.buffer_id.map(|b| b.0.to_string()),
                buffer_generation: surf.current.buffer_id.map(|b| b.0 as u64).unwrap_or(0),
                damage_rects: surf
                    .current
                    .damage
                    .iter()
                    .map(|r| waybroker_common::Rect {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    })
                    .collect(),
            });
        }
        reg.generation = reg.generation.saturating_add(1);
        reg.unix_timestamp = now_unix_timestamp();
    }
}

fn remove_client_from_global_registry(client_id: u64) {
    let mut global = GLOBAL_REGISTRY.lock().unwrap();
    if let Some(ref mut reg) = *global {
        let prefix = format!("client-{client_id}-");
        let before = reg.surfaces.len();
        reg.surfaces.retain(|surface| !surface.id.starts_with(&prefix));
        if reg.surfaces.len() != before {
            reg.generation = reg.generation.saturating_add(1);
            reg.unix_timestamp = now_unix_timestamp();
        }
    }
}

fn read_xdg_surface_configure(
    stream: &mut UnixStream,
    buf: &mut Vec<u8>,
    temp_buf: &mut [u8],
    xdg_surface_id: u32,
) -> Result<u32> {
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if std::time::Instant::now() >= deadline {
            bail!("xdg_surface.configure timed out");
        }
        match stream.read(temp_buf) {
            Ok(0) => bail!("Connection closed while waiting for xdg_surface.configure"),
            Ok(n) => buf.extend_from_slice(&temp_buf[..n]),
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        let mut consumed = 0;
        while consumed + 8 <= buf.len() {
            let header = wayland_wire::codec::decode_header(&buf[consumed..])?;
            if consumed + header.size as usize > buf.len() {
                break;
            }
            let msg = wayland_wire::codec::decode_message(
                &buf[consumed..consumed + header.size as usize],
            )?;
            consumed += header.size as usize;
            if msg.header.object_id.0 == xdg_surface_id && msg.header.opcode.0 == 0 {
                if msg.payload.len() < 4 {
                    bail!("invalid xdg_surface.configure payload");
                }
                let serial = byteorder::LittleEndian::read_u32(&msg.payload[..4]);
                buf.drain(..consumed);
                return Ok(serial);
            }
        }
        if consumed > 0 {
            buf.drain(..consumed);
        }
    }
}

fn run_readiness_check(socket_path: &Path) -> Result<()> {
    use byteorder::{ByteOrder, LittleEndian};
    use std::io::{Read, Write};
    use std::time::Duration;
    use wayland_wire::{WaylandMessage, WaylandObjectId, WaylandOpcode};

    println!("service=waylandd op=readiness_check event=begin path={}", socket_path.display());

    let mut stream = UnixStream::connect(socket_path)
        .context("Failed to connect to Wayland socket for readiness check")?;

    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;

    // 1. Send wl_display.get_registry (id: 1, opcode: 1, new_id: 2)
    let mut payload = vec![0u8; 4];
    LittleEndian::write_u32(&mut payload[0..4], 2);
    let msg1 = WaylandMessage::new(WaylandObjectId::DISPLAY, WaylandOpcode(1), payload);
    stream.write_all(&wayland_wire::codec::encode_message(&msg1)?)?;

    // 2. Send wl_display.sync (id: 1, opcode: 0, new_id: 3)
    let mut payload_sync = vec![0u8; 4];
    LittleEndian::write_u32(&mut payload_sync[0..4], 3);
    let msg2 = WaylandMessage::new(WaylandObjectId::DISPLAY, WaylandOpcode(0), payload_sync);
    stream.write_all(&wayland_wire::codec::encode_message(&msg2)?)?;

    let mut buf = Vec::new();
    let mut temp_buf = [0u8; 1024];
    let mut got_callback_done = false;
    let mut output_count = 0;
    let mut compositor_bound = false;
    let mut shm_bound = false;

    let start = std::time::Instant::now();
    while !got_callback_done && start.elapsed() < Duration::from_secs(2) {
        let n = match stream.read(&mut temp_buf) {
            Ok(0) => bail!("Connection closed during readiness check"),
            Ok(n) => n,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        buf.extend_from_slice(&temp_buf[..n]);

        let mut consumed = 0;
        while consumed + 8 <= buf.len() {
            let header = wayland_wire::codec::decode_header(&buf[consumed..])?;
            if consumed + header.size as usize > buf.len() {
                break;
            }
            let msg = wayland_wire::codec::decode_message(
                &buf[consumed..consumed + header.size as usize],
            )?;
            consumed += header.size as usize;

            #[allow(clippy::collapsible_if)]
            if msg.header.object_id.0 == 2 && msg.header.opcode.0 == 0 {
                if msg.payload.len() >= 8 {
                    let interface_len = LittleEndian::read_u32(&msg.payload[4..8]) as usize;
                    if msg.payload.len() >= 8 + interface_len {
                        let interface_name =
                            String::from_utf8_lossy(&msg.payload[8..8 + interface_len - 1])
                                .into_owned();
                        if interface_name == "wl_output" {
                            output_count += 1;
                        } else if interface_name == "wl_compositor" {
                            compositor_bound = true;
                        } else if interface_name == "wl_shm" {
                            shm_bound = true;
                        }
                    }
                }
            }

            if msg.header.object_id.0 == 3 && msg.header.opcode.0 == 0 {
                got_callback_done = true;
            }
        }
        if consumed > 0 {
            buf.drain(0..consumed);
        }
    }

    if !got_callback_done {
        bail!("Registry roundtrip timed out during readiness check");
    }

    // output inventory count >= 1
    // For smoke tests, KWin integration or test, output might not always be there unless displayd is running.
    // If not testing with displayd, we could inject outputs inside the core registry mock.
    // In production, we check output_count >= 1. We'll verify this condition.
    if output_count == 0 {
        bail!("No outputs advertised in registry. At least 1 output is required.");
    }
    if !compositor_bound || !shm_bound {
        bail!("Missing critical globals (wl_compositor/wl_shm)");
    }

    // 3. Bind wl_compositor (new_id 4)
    let mut bind_comp = Vec::new();
    bind_comp.extend_from_slice(&1u32.to_le_bytes()); // name
    let comp_iface = "wl_compositor\0";
    bind_comp.extend_from_slice(&(comp_iface.len() as u32).to_le_bytes());
    bind_comp.extend_from_slice(comp_iface.as_bytes());
    while bind_comp.len() % 4 != 0 {
        bind_comp.push(0);
    }
    bind_comp.extend_from_slice(&4u32.to_le_bytes()); // version
    bind_comp.extend_from_slice(&4u32.to_le_bytes()); // new_id
    let msg_bind_comp = WaylandMessage::new(WaylandObjectId(2), WaylandOpcode(0), bind_comp);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_bind_comp)?)?;

    // Bind wl_shm (new_id 7)
    let mut bind_shm = Vec::new();
    bind_shm.extend_from_slice(&2u32.to_le_bytes()); // name
    let shm_iface = "wl_shm\0";
    bind_shm.extend_from_slice(&(shm_iface.len() as u32).to_le_bytes());
    bind_shm.extend_from_slice(shm_iface.as_bytes());
    while bind_shm.len() % 4 != 0 {
        bind_shm.push(0);
    }
    bind_shm.extend_from_slice(&1u32.to_le_bytes()); // version
    bind_shm.extend_from_slice(&7u32.to_le_bytes()); // new_id
    let msg_bind_shm = WaylandMessage::new(WaylandObjectId(2), WaylandOpcode(0), bind_shm);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_bind_shm)?)?;

    // Bind xdg_wm_base (new_id 10)
    let mut bind_xdg = Vec::new();
    bind_xdg.extend_from_slice(&4u32.to_le_bytes()); // name
    let xdg_iface = "xdg_wm_base\0";
    bind_xdg.extend_from_slice(&(xdg_iface.len() as u32).to_le_bytes());
    bind_xdg.extend_from_slice(xdg_iface.as_bytes());
    while bind_xdg.len() % 4 != 0 {
        bind_xdg.push(0);
    }
    bind_xdg.extend_from_slice(&6u32.to_le_bytes()); // version
    bind_xdg.extend_from_slice(&10u32.to_le_bytes()); // new_id
    let msg_bind_xdg = WaylandMessage::new(WaylandObjectId(2), WaylandOpcode(0), bind_xdg);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_bind_xdg)?)?;

    // 4. Create Surface (id 4 (compositor), opcode 0, new_id 5)
    let mut create_surf = vec![0u8; 4];
    LittleEndian::write_u32(&mut create_surf[0..4], 5);
    let msg_create_surf = WaylandMessage::new(WaylandObjectId(4), WaylandOpcode(0), create_surf);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_create_surf)?)?;

    // Create Shm Pool (id 7 (wl_shm), opcode 0, new_id 8, size 4096)
    use std::os::unix::io::AsRawFd;
    let temp_file = tempfile::tempfile()?;
    let fd = temp_file.as_raw_fd();
    let mut create_pool = vec![0u8; 8];
    LittleEndian::write_u32(&mut create_pool[0..4], 8);
    LittleEndian::write_u32(&mut create_pool[4..8], 4096);
    let msg_create_pool = WaylandMessage::new(WaylandObjectId(7), WaylandOpcode(0), create_pool);
    let encoded_pool = wayland_wire::codec::encode_message(&msg_create_pool)?;
    wayland_wire::fd::send_with_fds(&stream, &encoded_pool, &[fd])?;

    // Create Buffer (id 8 (wl_shm_pool), opcode 0, new_id 9)
    let mut create_buf = vec![0u8; 24];
    LittleEndian::write_u32(&mut create_buf[0..4], 9); // new_id
    LittleEndian::write_u32(&mut create_buf[4..8], 0); // offset
    LittleEndian::write_u32(&mut create_buf[8..12], 1); // width
    LittleEndian::write_u32(&mut create_buf[12..16], 1); // height
    LittleEndian::write_u32(&mut create_buf[16..20], 4); // stride
    LittleEndian::write_u32(&mut create_buf[20..24], 0); // format (ARGB8888)
    let msg_create_buf = WaylandMessage::new(WaylandObjectId(8), WaylandOpcode(0), create_buf);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_create_buf)?)?;

    // Get Xdg Surface (id 10 (xdg_wm_base), opcode 2, new_id 11, surface 5)
    let mut get_xdg = vec![0u8; 8];
    LittleEndian::write_u32(&mut get_xdg[0..4], 11);
    LittleEndian::write_u32(&mut get_xdg[4..8], 5);
    let msg_get_xdg = WaylandMessage::new(WaylandObjectId(10), WaylandOpcode(2), get_xdg);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_get_xdg)?)?;

    // Get Toplevel (id 11 (xdg_surface), opcode 1, new_id 12)
    let mut get_top = vec![0u8; 4];
    LittleEndian::write_u32(&mut get_top[0..4], 12);
    let msg_get_top = WaylandMessage::new(WaylandObjectId(11), WaylandOpcode(1), get_top);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_get_top)?)?;

    // xdg-shell requires ack_configure before the first buffer commit.
    let configure_serial = read_xdg_surface_configure(&mut stream, &mut buf, &mut temp_buf, 11)?;
    let ack = WaylandMessage::new(
        WaylandObjectId(11),
        WaylandOpcode(4),
        configure_serial.to_le_bytes().to_vec(),
    );
    stream.write_all(&wayland_wire::codec::encode_message(&ack)?)?;

    // Attach Buffer (id 5 (wl_surface), opcode 1, buffer 9, x 0, y 0)
    let mut attach = vec![0u8; 12];
    LittleEndian::write_u32(&mut attach[0..4], 9);
    LittleEndian::write_i32(&mut attach[4..8], 0);
    LittleEndian::write_i32(&mut attach[8..12], 0);
    let msg_attach = WaylandMessage::new(WaylandObjectId(5), WaylandOpcode(1), attach);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_attach)?)?;

    // Damage (id 5, opcode 2, x 0, y 0, width 1, height 1)
    let mut damage = vec![0u8; 16];
    LittleEndian::write_i32(&mut damage[0..4], 0);
    LittleEndian::write_i32(&mut damage[4..8], 0);
    LittleEndian::write_i32(&mut damage[8..12], 1);
    LittleEndian::write_i32(&mut damage[12..16], 1);
    let msg_damage = WaylandMessage::new(WaylandObjectId(5), WaylandOpcode(2), damage);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_damage)?)?;

    // Frame callback (id 5, opcode 3, new_id 14)
    let mut frame_cb = vec![0u8; 4];
    LittleEndian::write_u32(&mut frame_cb[0..4], 14);
    let msg_frame = WaylandMessage::new(WaylandObjectId(5), WaylandOpcode(3), frame_cb);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_frame)?)?;

    // 5. Commit (id 5, opcode 6)
    let msg_commit = WaylandMessage::new(WaylandObjectId(5), WaylandOpcode(6), vec![]);
    stream.write_all(&wayland_wire::codec::encode_message(&msg_commit)?)?;

    // Wait for frame callback done (id 14, opcode 0)
    let mut got_frame_done = false;
    let start = std::time::Instant::now();
    while !got_frame_done && start.elapsed() < Duration::from_secs(3) {
        let n = match stream.read(&mut temp_buf) {
            Ok(0) => bail!("Connection closed during frame validation"),
            Ok(n) => n,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        buf.extend_from_slice(&temp_buf[..n]);

        let mut consumed = 0;
        while consumed + 8 <= buf.len() {
            let header = wayland_wire::codec::decode_header(&buf[consumed..])?;
            if consumed + header.size as usize > buf.len() {
                break;
            }
            let msg = wayland_wire::codec::decode_message(
                &buf[consumed..consumed + header.size as usize],
            )?;
            consumed += header.size as usize;

            if msg.header.object_id.0 == 14 && msg.header.opcode.0 == 0 {
                got_frame_done = true;
            }
        }
        if consumed > 0 {
            buf.drain(0..consumed);
        }
    }

    if !got_frame_done {
        bail!("Frame presented callback timed out during readiness check");
    }

    Ok(())
}

fn run_smoke_check() -> Result<()> {
    let temp_dir = std::env::temp_dir();
    let socket_path = temp_dir.join(format!("waybroker-smoke-{}.sock", std::process::id()));

    if socket_path.exists() {
        std::fs::remove_file(&socket_path)?;
    }

    // Start production server in background
    let s_path = socket_path.clone();
    let handle = thread::spawn(move || {
        let display = bind_wayland_display_socket_absolute(&s_path, true, 0).unwrap();
        // Keep the lock alive for the duration of the test
        std::thread::sleep(std::time::Duration::from_secs(5));
        drop(display);
    });

    // Wait for socket
    let mut found = false;
    for _ in 0..50 {
        if socket_path.exists() {
            found = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    if !found {
        bail!("Smoke test socket did not appear");
    }

    // Run readiness check
    let res = run_readiness_check(&socket_path);

    // Clean up
    let _ = std::fs::remove_file(&socket_path);
    let lock_path = wayland_lock_path(&socket_path);
    let _ = std::fs::remove_file(&lock_path);

    let _ = handle.join();
    res
}

#[cfg(not(unix))]
fn bind_wayland_display_socket_ext(
    _name: &str,
    _production: bool,
    _scene_epoch: u64,
) -> Result<WaylandDisplaySocket> {
    bail!("--bind-wayland-display is supported only on Unix platforms")
}

#[cfg(unix)]
fn resolve_wayland_display_path(name: &str) -> Result<PathBuf> {
    if name.is_empty() {
        bail!("Wayland display socket name must not be empty");
    }

    let path = Path::new(name);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }

    if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        bail!("Wayland display socket name must be a basename or absolute path: {name}");
    }

    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| env::temp_dir().join("wayland-runtime"));
    Ok(runtime_dir.join(name))
}

#[cfg(unix)]
fn wayland_lock_path(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    PathBuf::from(lock)
}

#[cfg(unix)]
fn split_wayland_display_name(name: &str) -> Option<(&str, u32)> {
    let suffix = name.strip_prefix("wayland-")?;
    let display_num = suffix.parse::<u32>().ok()?;
    Some(("wayland-", display_num))
}

#[cfg(unix)]
fn socket_lock_is_stale(path: &Path, lock_path: &Path) -> bool {
    !path.exists() && lock_path.exists()
}

struct SocketGuard {
    endpoint: ServiceEndpoint,
}

impl SocketGuard {
    fn new(endpoint: ServiceEndpoint) -> Self {
        Self { endpoint }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = self.endpoint.cleanup_stale();
    }
}

struct WaylandDisplaySocket {
    path: PathBuf,
    lock_path: PathBuf,
}

impl Drop for WaylandDisplaySocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let _ = fs::remove_file(&self.lock_path);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Config, MAX_PRODUCTION_WAYLAND_CLIENTS, PendingFrameCallbacks,
        PendingPresentationFeedbacks, ProductionClientPermit, ResyncState, SNAPSHOT_RETRY_LIMIT,
        TOPOLOGY_DELTA_BUFFER_LIMIT, TOPOLOGY_QUEUE_CAPACITY, handle_wayland_command,
        intersecting_output_ids, mock_surface_registry, next_topology_reconnect_backoff,
        output_viewports_from_projection, projection_diff_commands, release_presentation_feedbacks,
        should_clear_pending_commit, should_store_pending_commit, socket_lock_is_stale,
    };
    use byteorder::ByteOrder;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::net::UnixStream;

    use waybroker_common::{
        FocusTarget, OutputGeometry, OutputTopologyEntry, SurfacePlacement, SurfaceSnapshot,
        WaylandCommand, WaylandEvent, WaylandSelectionHandoff, WaylandSelectionState,
        WaylandSurfaceRole,
    };

    use super::{TopologyInput, start_topology_supervisor_loop};
    use std::sync::mpsc::sync_channel;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use waybroker_common::{DisplayEvent, OutputTopologyDelta, OutputTopologyTransition};

    fn test_entry(seq: u64) -> OutputTopologyEntry {
        OutputTopologyEntry {
            geometry: OutputGeometry {
                output_id: "test-1".into(),
                width: 1920,
                height: 1080,
                stride: 7680,
                format: 1,
                origin_x: 0,
                origin_y: 0,
                output_generation: seq,
            },
            refresh_hz: 60,
            scale: 1,
            transform: 0,
            enabled: true,
            name: "test-1".into(),
            description: "test".into(),
        }
    }

    #[test]
    fn session_instance_id_validation_rejects_invalid_values_before_runtime_use() {
        assert!(Config::from_args(std::iter::empty()).is_ok());
        assert!(
            Config::from_args(
                vec!["--session-instance-id", "valid-session"].into_iter().map(String::from)
            )
            .is_ok()
        );
        for invalid in ["", "../escape", "a/b", ".", "..", "bad\\id"] {
            assert!(
                Config::from_args(
                    vec!["--session-instance-id", invalid].into_iter().map(String::from)
                )
                .is_err()
            );
        }
        assert!(
            Config::from_args(
                vec!["--session-instance-id".to_string(), "x".repeat(129)].into_iter()
            )
            .is_err()
        );
    }

    #[test]
    fn production_client_permit_is_bounded_and_reusable() {
        let permits = (0..MAX_PRODUCTION_WAYLAND_CLIENTS)
            .map(|_| ProductionClientPermit::acquire().expect("permit below bound"))
            .collect::<Vec<_>>();
        assert!(ProductionClientPermit::acquire().is_err());
        drop(permits);
        let permit = ProductionClientPermit::acquire().expect("permit reusable");
        assert_eq!(
            super::ACTIVE_PRODUCTION_WAYLAND_CLIENTS.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        drop(permit);
        assert_eq!(
            super::ACTIVE_PRODUCTION_WAYLAND_CLIENTS.load(std::sync::atomic::Ordering::Acquire),
            0
        );
    }

    #[test]
    fn topology_reconnect_backoff_is_250_to_2000_ms_and_bounded() {
        let mut delay = Duration::from_millis(250);
        assert_eq!(delay, Duration::from_millis(250));
        delay = next_topology_reconnect_backoff(delay);
        assert_eq!(delay, Duration::from_millis(500));
        delay = next_topology_reconnect_backoff(delay);
        assert_eq!(delay, Duration::from_millis(1000));
        delay = next_topology_reconnect_backoff(delay);
        assert_eq!(delay, Duration::from_millis(2000));
        assert_eq!(next_topology_reconnect_backoff(delay), delay);
    }

    #[test]
    fn concurrent_snapshot_and_stream_buffering() {
        let (tx, rx) = sync_channel(100);
        let tx_clone = tx.clone();

        let (release_tx, release_rx) = sync_channel(1);
        let release_rx = Mutex::new(release_rx);
        let fetcher = move |_, _| {
            release_rx.lock().unwrap().recv().unwrap();
            Ok((1, 10, vec![test_entry(10)]))
        };

        let handle = std::thread::spawn(move || {
            start_topology_supervisor_loop(rx, tx_clone, fetcher);
        });

        tx.send(TopologyInput::Event(DisplayEvent::OutputTopologyDelta(OutputTopologyDelta {
            epoch: 1,
            topology_sequence: 1,
            output_id: None,
            output_generation: None,
            transition: OutputTopologyTransition::Reset,
            output: None,
            lifecycle_sequence: 1,
        })))
        .unwrap();

        std::thread::sleep(Duration::from_millis(10));

        tx.send(TopologyInput::Event(DisplayEvent::OutputTopologyDelta(OutputTopologyDelta {
            epoch: 1,
            topology_sequence: 11,
            output_id: Some("test-1".into()),
            output_generation: Some(11),
            transition: OutputTopologyTransition::Reconfigured,
            output: Some(test_entry(11)),
            lifecycle_sequence: 1,
        })))
        .unwrap();

        release_tx.send(()).unwrap();

        std::thread::sleep(Duration::from_millis(20));
        tx.send(TopologyInput::Overflow).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn discontinuous_buffered_delta_resync() {
        let (tx, rx) = sync_channel(100);
        let tx_clone = tx.clone();

        let fetch_count = Arc::new(Mutex::new(0));
        let fc = fetch_count.clone();

        let (release_tx, release_rx) = sync_channel(1);
        let release_rx = Mutex::new(release_rx);
        let fetcher = move |_, _| {
            *fc.lock().unwrap() += 1;
            release_rx.lock().unwrap().recv().unwrap();
            Ok((1, 10, vec![test_entry(10)]))
        };

        let handle = std::thread::spawn(move || {
            start_topology_supervisor_loop(rx, tx_clone, fetcher);
        });

        tx.send(TopologyInput::Event(DisplayEvent::OutputTopologyDelta(OutputTopologyDelta {
            epoch: 1,
            topology_sequence: 1,
            output_id: None,
            output_generation: None,
            transition: OutputTopologyTransition::Reset,
            output: None,
            lifecycle_sequence: 1,
        })))
        .unwrap();

        std::thread::sleep(Duration::from_millis(10));

        tx.send(TopologyInput::Event(DisplayEvent::OutputTopologyDelta(OutputTopologyDelta {
            epoch: 1,
            topology_sequence: 12,
            output_id: Some("test-1".into()),
            output_generation: Some(12),
            transition: OutputTopologyTransition::Reconfigured,
            output: Some(test_entry(12)),
            lifecycle_sequence: 1,
        })))
        .unwrap();

        release_tx.send(()).unwrap();

        std::thread::sleep(Duration::from_millis(20));
        release_tx.send(()).unwrap();

        tx.send(TopologyInput::Overflow).unwrap();
        handle.join().unwrap();

        assert_eq!(
            *fetch_count.lock().unwrap(),
            2,
            "Buffered discontinuity must trigger another resync"
        );
    }

    #[test]
    fn retry_exhaustion_behavior() {
        let (tx, rx) = sync_channel(100);
        let tx_clone = tx.clone();

        let fetcher = move |_, _| anyhow::bail!("failed snapshot");

        let handle = std::thread::spawn(move || {
            start_topology_supervisor_loop(rx, tx_clone, fetcher);
        });

        tx.send(TopologyInput::Event(DisplayEvent::OutputTopologyDelta(OutputTopologyDelta {
            epoch: 1,
            topology_sequence: 1,
            output_id: None,
            output_generation: None,
            transition: OutputTopologyTransition::Reset,
            output: None,
            lifecycle_sequence: 1,
        })))
        .unwrap();

        handle.join().unwrap();
    }

    #[test]
    fn reconnect_consumer_lifecycle() {
        let (tx, rx) = sync_channel(100);
        let tx_clone = tx.clone();

        let fetcher = move |_, _| Ok((1, 10, vec![test_entry(10)]));

        let handle = std::thread::spawn(move || {
            start_topology_supervisor_loop(rx, tx_clone, fetcher);
        });

        std::thread::sleep(Duration::from_millis(10));

        tx.send(TopologyInput::Overflow).unwrap();
        handle.join().unwrap();
    }
    #[test]
    fn topology_snapshot_validation_rejects_duplicates_and_zero_scale() {
        let entry = OutputTopologyEntry {
            geometry: OutputGeometry {
                output_id: "eDP-1".into(),
                width: 1920,
                height: 1080,
                stride: 7680,
                format: 1,
                origin_x: 0,
                origin_y: 0,
                output_generation: 1,
            },
            refresh_hz: 60,
            scale: 1,
            transform: 0,
            enabled: true,
            name: "eDP-1".into(),
            description: "test".into(),
        };
        assert!(super::validate_output_snapshot(&[entry.clone(), entry.clone()]).is_err());
        let mut invalid = entry;
        invalid.scale = 0;
        assert!(super::validate_output_snapshot(&[invalid]).is_err());
    }

    #[test]
    fn resynchronization_policy_is_explicit_and_bounded() {
        assert_eq!(ResyncState::Streaming, ResyncState::Streaming);
        assert_ne!(ResyncState::SnapshotPending, ResyncState::Streaming);
        assert_eq!(TOPOLOGY_DELTA_BUFFER_LIMIT, 32);
        assert_eq!(TOPOLOGY_QUEUE_CAPACITY, 64);
        assert_eq!(SNAPSHOT_RETRY_LIMIT, 3);
        // removed for concurrent testing
    }

    #[test]
    fn topology_snapshot_validation_rejects_invalid_identity_stride_and_overflow() {
        let mut entry = OutputTopologyEntry {
            geometry: OutputGeometry {
                output_id: "HDMI-A-1".into(),
                width: 1920,
                height: 1080,
                stride: 7680,
                format: 1,
                origin_x: 0,
                origin_y: 0,
                output_generation: 7,
            },
            refresh_hz: 60,
            scale: 1,
            transform: 0,
            enabled: true,
            name: "HDMI-A-1".into(),
            description: "test".into(),
        };
        entry.name.clear();
        assert!(super::validate_output_snapshot(&[entry.clone()]).is_err());
        entry.name = "HDMI-A-1".into();
        entry.geometry.stride = 1;
        assert!(super::validate_output_snapshot(&[entry.clone()]).is_err());
        entry.geometry.stride = u32::MAX;
        entry.geometry.width = u32::MAX;
        assert!(super::validate_output_snapshot(&[entry]).is_err());
    }

    #[test]
    fn snapshot_diff_preserves_stable_outputs_and_has_deterministic_minimal_order() {
        let output = |id: &str, generation: u64| OutputTopologyEntry {
            geometry: OutputGeometry {
                output_id: id.into(),
                width: 1920,
                height: 1080,
                stride: 7680,
                format: 1,
                origin_x: 0,
                origin_y: 0,
                output_generation: generation,
            },
            refresh_hz: 60,
            scale: 1,
            transform: 0,
            enabled: true,
            name: id.into(),
            description: "test".into(),
        };
        let old_a = output("A", 1);
        let old_b = output("B", 1);
        let old_c = output("C", 1);
        let mut previous = BTreeMap::new();
        previous.insert("A".into(), old_a.clone());
        previous.insert("B".into(), old_b);
        previous.insert("C".into(), old_c);
        let mut changed_a = old_a;
        changed_a.geometry.output_generation = 2;
        changed_a.scale = 2;
        let mut next = BTreeMap::new();
        next.insert("A".into(), changed_a);
        next.insert("D".into(), output("D", 4));

        let commands = projection_diff_commands(&previous, &next, 9, 12);
        assert!(
            matches!(&commands[0], super::ClientCommand::RemoveGlobal { output_id, .. } if output_id == "B")
        );
        assert!(
            matches!(&commands[1], super::ClientCommand::RemoveGlobal { output_id, .. } if output_id == "C")
        );
        assert!(
            matches!(&commands[2], super::ClientCommand::ReconfigureOutput { output, .. } if output.geometry.output_id == "A")
        );
        assert!(
            matches!(&commands[3], super::ClientCommand::AddGlobal { output, .. } if output.geometry.output_id == "D")
        );
        assert!(matches!(&commands[4], super::ClientCommand::RecalculateMembership { .. }));
        assert_eq!(commands.len(), 5);
    }

    #[test]
    fn frame_callback_waits_for_presented_and_delivers_once() {
        let mut callbacks = PendingFrameCallbacks::default();
        callbacks
            .register(
                7,
                wayland_wire::WaylandObjectId(42),
                3,
                11,
                vec!["HDMI-A-1".into(), "eDP-1".into()],
            )
            .unwrap();

        assert_eq!(callbacks.len(), 1);
        assert!(callbacks.release_for_presented(7, 10, "eDP-1").is_empty());
        assert_eq!(callbacks.len(), 1);
        assert_eq!(callbacks.release_for_presented(7, 11, "eDP-1"), vec![42]);
        assert!(callbacks.release_for_presented(7, 11, "HDMI-A-1").is_empty());
        assert_eq!(callbacks.len(), 0);
    }

    #[test]
    fn presentation_feedbacks_are_bounded_and_generation_scoped() {
        let mut pending = super::PendingPresentationFeedbacks::default();
        for id in 1..=super::MAX_PENDING_PRESENTATION_FEEDBACKS {
            pending
                .register(7, wayland_wire::WaylandObjectId(id as u32), 10, 4, vec!["eDP-1".into()])
                .unwrap();
        }
        assert_eq!(pending.len(), super::MAX_PENDING_PRESENTATION_FEEDBACKS);
        assert!(
            pending
                .register(7, wayland_wire::WaylandObjectId(4097), 10, 4, vec!["eDP-1".into()])
                .is_err()
        );

        let (presented, discarded) = pending.resolve_for_presented(7, 5, "eDP-1");
        assert!(presented.is_empty());
        assert_eq!(discarded.len(), super::MAX_PENDING_PRESENTATION_FEEDBACKS);
        assert_eq!(pending.len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn presentation_feedback_payload_uses_actual_frame_presented_values() {
        let (server, mut client) = UnixStream::pair().unwrap();
        let mut core = wayland_wire::core::HeadlessWireCore::default();
        core.registry
            .register_client_object(
                wayland_wire::WaylandObjectId(42),
                "wp_presentation_feedback",
                1,
            )
            .unwrap();
        let mut pending = PendingPresentationFeedbacks::default();
        pending
            .register(7, wayland_wire::WaylandObjectId(42), 3, 11, vec!["eDP-1".into()])
            .unwrap();
        release_presentation_feedbacks(
            &server,
            &mut core,
            &mut pending,
            7,
            11,
            &DisplayEvent::FramePresented {
                commit_id: 9,
                timestamp: 0x0000_0002_1234_5678,
                refresh_ns: 8_333_333,
                seq: 0x1122_3344_5566_7788,
                flags: 5,
            },
            "eDP-1",
        )
        .unwrap();
        let mut wire = [0u8; 36];
        client.read_exact(&mut wire).unwrap();
        let event = wayland_wire::codec::decode_message(&wire).unwrap();
        assert_eq!(event.header.object_id.0, 42);
        assert_eq!(event.header.opcode.0, 1);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[0..4]), 2);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[4..8]), 0x1234_5678);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[8..12]), 895_354_488);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[12..16]), 8_333_333);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[16..20]), 0x1122_3344);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[20..24]), 0x5566_7788);
        assert_eq!(byteorder::LittleEndian::read_u32(&event.payload[24..28]), 5);
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn frame_callback_ignores_non_intersecting_output_and_newer_generation() {
        let mut callbacks = PendingFrameCallbacks::default();
        callbacks
            .register(7, wayland_wire::WaylandObjectId(42), 3, 11, vec!["eDP-1".into()])
            .unwrap();

        assert!(callbacks.release_for_presented(7, 11, "DP-1").is_empty());
        assert!(callbacks.release_for_presented(7, 10, "eDP-1").is_empty());
        assert_eq!(callbacks.len(), 1);
    }

    #[test]
    fn completion_waylandd_pending_frame_callbacks_are_bounded() {
        let mut callbacks = PendingFrameCallbacks::default();
        for id in 1..=super::MAX_PENDING_FRAME_CALLBACKS {
            callbacks
                .register(7, wayland_wire::WaylandObjectId(id as u32), 3, 11, vec!["eDP-1".into()])
                .unwrap();
        }
        assert_eq!(callbacks.len(), super::MAX_PENDING_FRAME_CALLBACKS);
        let error = callbacks
            .register(
                7,
                wayland_wire::WaylandObjectId((super::MAX_PENDING_FRAME_CALLBACKS + 1) as u32),
                3,
                11,
                vec!["eDP-1".into()],
            )
            .unwrap_err();
        assert!(error.to_string().contains("callback budget exhausted"));
        assert_eq!(callbacks.len(), super::MAX_PENDING_FRAME_CALLBACKS);
    }

    #[test]
    fn frame_callback_cleanup_is_scoped_to_surface_and_client() {
        let mut callbacks = PendingFrameCallbacks::default();
        callbacks
            .register(1, wayland_wire::WaylandObjectId(2), 3, 1, vec!["eDP-1".into()])
            .unwrap();
        callbacks
            .register(2, wayland_wire::WaylandObjectId(2), 3, 1, vec!["eDP-1".into()])
            .unwrap();
        callbacks
            .register(1, wayland_wire::WaylandObjectId(4), 4, 1, vec!["eDP-1".into()])
            .unwrap();

        callbacks.remove_surface(1, 3);
        assert_eq!(callbacks.len(), 2);
        assert_eq!(callbacks.release_for_presented(2, 1, "eDP-1"), vec![2]);
        assert_eq!(callbacks.release_for_presented(1, 1, "eDP-1"), vec![4]);
    }

    #[test]
    fn output_intersection_is_deterministic_and_excludes_empty_viewports() {
        let mut projection = BTreeMap::new();
        let mut left = test_entry(1);
        left.geometry.output_id = "eDP-1".into();
        left.name = "eDP-1".into();
        left.geometry.width = 100;
        left.geometry.height = 100;
        let mut right = left.clone();
        right.geometry.output_id = "HDMI-A-1".into();
        right.name = "HDMI-A-1".into();
        right.geometry.origin_x = 100;
        projection.insert(left.geometry.output_id.clone(), left);
        projection.insert(right.geometry.output_id.clone(), right);
        let viewports = output_viewports_from_projection(&projection);
        let placement =
            SurfacePlacement { x: 90, y: 10, width: 30, height: 20, z: 0, visible: true };
        assert_eq!(intersecting_output_ids(&placement, &viewports), vec!["HDMI-A-1", "eDP-1"]);
        assert!(
            intersecting_output_ids(&SurfacePlacement { visible: false, ..placement }, &viewports)
                .is_empty()
        );
    }

    #[test]
    fn output_intersection_uses_authoritative_origins_gaps_negative_coordinates_and_overlap() {
        let mut projection = BTreeMap::new();
        let mut upper = test_entry(1);
        upper.geometry.output_id = "A".into();
        upper.name = "A".into();
        upper.geometry.origin_x = -200;
        upper.geometry.origin_y = -100;
        upper.geometry.width = 100;
        upper.geometry.height = 100;
        let mut lower = upper.clone();
        lower.geometry.output_id = "B".into();
        lower.name = "B".into();
        lower.geometry.origin_x = 500;
        lower.geometry.origin_y = 200;
        projection.insert("A".into(), upper);
        projection.insert("B".into(), lower);
        let viewports = output_viewports_from_projection(&projection);
        assert_eq!(
            intersecting_output_ids(
                &SurfacePlacement { x: -150, y: -50, width: 10, height: 10, z: 0, visible: true },
                &viewports,
            ),
            vec!["A"]
        );
        assert!(
            intersecting_output_ids(
                &SurfacePlacement { x: 300, y: 0, width: 100, height: 100, z: 0, visible: true },
                &viewports,
            )
            .is_empty()
        );

        let mut overlap = BTreeMap::new();
        let mut first = test_entry(1);
        first.geometry.output_id = "A".into();
        first.name = "A".into();
        first.geometry.origin_x = 0;
        first.geometry.origin_y = 0;
        first.geometry.width = 100;
        first.geometry.height = 100;
        let mut second = first.clone();
        second.geometry.output_id = "B".into();
        second.name = "B".into();
        second.geometry.origin_x = 50;
        overlap.insert("A".into(), first);
        overlap.insert("B".into(), second);
        assert_eq!(
            intersecting_output_ids(
                &SurfacePlacement { x: 60, y: 10, width: 10, height: 10, z: 0, visible: true },
                &output_viewports_from_projection(&overlap),
            ),
            vec!["A", "B"]
        );
    }

    #[test]
    fn mock_registry_contains_mapped_focusable_surface() {
        let registry = mock_surface_registry();
        assert_eq!(registry.surfaces.len(), 2);
        assert!(registry.surfaces.iter().any(|surface| {
            surface.role == WaylandSurfaceRole::Toplevel
                && surface.mapped
                && surface.buffer_attached
        }));
    }

    #[test]
    fn applies_selection_handoff_to_active_surface() {
        let mut registry = mock_surface_registry();
        let mut data_payloads = super::DataPayloadRegistry::default();
        let (event, changed) =
            tokio::runtime::Runtime::new().unwrap().block_on(handle_wayland_command(
                WaylandCommand::ApplySelectionHandoff {
                    handoff: WaylandSelectionHandoff {
                        focus: FocusTarget::Surface { id: "konsole-1".into() },
                        selection: WaylandSelectionState {
                            clipboard_owner: Some("konsole-1".into()),
                            clipboard_payload_id: Some("konsole-clipboard-v2".into()),
                            clipboard_source_serial: Some(12),
                            clipboard_offer: None,
                            primary_selection_owner: Some("konsole-1".into()),
                            primary_selection_payload_id: Some("konsole-primary-v1".into()),
                            primary_selection_source_serial: Some(13),
                            primary_offer: None,
                        },
                    },
                },
                &mut registry,
                &mut data_payloads,
                None,
                &super::Config::default(),
            ));

        assert!(changed);
        match event {
            WaylandEvent::SelectionHandoffApplied { generation, .. } => {
                assert_eq!(generation, 2);
            }
            other => panic!("expected handoff applied event, got {other:?}"),
        }
        assert_eq!(registry.selection.clipboard_owner.as_deref(), Some("konsole-1"));
        assert_eq!(
            registry.selection.clipboard_payload_id.as_deref(),
            Some("konsole-clipboard-v2")
        );
        assert_eq!(registry.selection.clipboard_source_serial, Some(12));
        assert_eq!(registry.selection.primary_selection_owner.as_deref(), Some("konsole-1"));
        assert_eq!(
            registry.selection.primary_selection_payload_id.as_deref(),
            Some("konsole-primary-v1")
        );
        assert_eq!(registry.selection.primary_selection_source_serial, Some(13));
    }

    #[test]
    fn pending_replay_only_tracks_latest_generation() {
        assert!(should_store_pending_commit(11, 11, 10));
        assert!(!should_store_pending_commit(10, 11, 10));
        assert!(!should_store_pending_commit(11, 12, 10));
        assert!(!should_store_pending_commit(10, 10, 11));
        assert!(should_clear_pending_commit(11, 10));
        assert!(!should_clear_pending_commit(10, 11));
    }

    #[test]
    fn scene_retry_backoff_is_bounded_and_resets_after_success() {
        let mut scene = super::CanonicalSceneState::default();
        assert_eq!(scene.retry_delay, super::SCENE_RETRY_INITIAL);
        super::schedule_scene_retry(&mut scene);
        assert_eq!(scene.retry_delay, Duration::from_millis(500));
        super::schedule_scene_retry(&mut scene);
        assert_eq!(scene.retry_delay, Duration::from_millis(1000));
        super::schedule_scene_retry(&mut scene);
        assert_eq!(scene.retry_delay, Duration::from_millis(2000));
        super::schedule_scene_retry(&mut scene);
        assert_eq!(scene.retry_delay, super::SCENE_RETRY_MAX);
        super::reset_scene_retry(&mut scene);
        assert_eq!(scene.retry_delay, Duration::from_millis(250));
        assert!(scene.next_retry_at.is_none());
    }

    #[test]
    fn recoverable_scene_failure_is_distinct_from_protocol_failure() {
        assert!(matches!(
            super::CommitProductionSceneError::Recoverable(anyhow::anyhow!("EOF")),
            super::CommitProductionSceneError::Recoverable(_)
        ));
        assert!(matches!(
            super::CommitProductionSceneError::Fatal(anyhow::anyhow!("rejected")),
            super::CommitProductionSceneError::Fatal(_)
        ));
    }

    #[test]
    fn canonical_scene_metadata_survives_without_transport_payload() {
        let scene = super::CanonicalSceneState {
            generation: 4,
            clients: [(7, {
                vec![SurfaceSnapshot {
                    id: "client-7-surface-3".into(),
                    app_id: "production-app".into(),
                    placement: SurfacePlacement { z: 9, visible: true, ..Default::default() },
                    pixel_transport: Some(waybroker_common::PixelTransportHandle {
                        client_id: 7,
                        surface_id: "client-7-surface-3".into(),
                        buffer_generation: 3,
                        scene_generation: 4,
                    }),
                    creation_sequence: 3,
                    ..Default::default()
                }]
            })]
            .into_iter()
            .collect(),
            pending: None,
            last_accepted_generation: 0,
            last_presented_generation: 0,
            last_presentation: None,
            retry_delay: super::SCENE_RETRY_INITIAL,
            next_retry_at: None,
        };

        let (generation, surfaces) = super::canonical_scene_surfaces_from(&scene);

        assert_eq!(generation, 4);
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].id, "client-7-surface-3");
        assert_eq!(surfaces[0].pixel_transport.as_ref().unwrap().scene_generation, 4);
    }

    #[test]
    fn production_scene_splits_shm_pixels_from_canonical_surface_metadata() {
        let mut core = wayland_wire::core::HeadlessWireCore::default();
        let surface_id = wayland_wire::WaylandObjectId(3);
        let pool_id = wayland_wire::WaylandObjectId(4);
        let buffer_id = wayland_wire::WaylandObjectId(5);
        core.shm.create_pool_from_fake(pool_id, 16).unwrap();
        core.shm.create_buffer(buffer_id, pool_id, 0, 2, 2, 8, 0).unwrap();
        core.surfaces.surfaces.insert(
            surface_id,
            wayland_wire::surface::SurfaceInstance {
                pending: Default::default(),
                current: wayland_wire::surface::SurfaceState {
                    buffer_id: Some(buffer_id),
                    offset_x: 10,
                    offset_y: 20,
                    damage: vec![wayland_wire::surface::Rect { x: 0, y: 0, width: 2, height: 2 }],
                    opaque_region: None,
                    input_region: None,
                },
                callbacks: vec![],
            },
        );

        let (surfaces, payloads) = super::production_scene_surfaces(7, &core);

        assert_eq!(surfaces.len(), 1);
        assert_eq!(payloads.len(), 1);
        assert_eq!(surfaces[0].id, "client-7-surface-3");
        assert_eq!(surfaces[0].placement.x, 10);
        assert_eq!(surfaces[0].placement.y, 20);
        assert_eq!(surfaces[0].buffer_generation, 5);
        assert!(surfaces[0].pixel_transport.is_some());
        assert_eq!(surfaces[0].pixel_transport.as_ref().unwrap(), &payloads[0].handle);
        assert_eq!(payloads[0].pixels.len(), 16);
        assert_eq!(payloads[0].format, 0);
    }

    #[test]
    fn pending_replay_retains_metadata_without_pixel_byte_duplication() {
        let handle = waybroker_common::PixelTransportHandle {
            client_id: 7,
            surface_id: "client-7-surface-3".into(),
            buffer_generation: 3,
            scene_generation: 4,
        };
        let scene = super::CanonicalSceneState {
            generation: 4,
            clients: Default::default(),
            pending: Some(super::PendingCanonicalCommit {
                generation: 4,
                surfaces: vec![SurfaceSnapshot {
                    id: handle.surface_id.clone(),
                    pixel_transport: Some(handle),
                    ..Default::default()
                }],
                #[cfg(test)]
                pixel_payloads: Vec::new(),
                reason: "displayd unavailable".into(),
            }),
            ..Default::default()
        };

        let (generation, surfaces, reason) = super::pending_replay_commit(&scene).unwrap();

        assert_eq!(generation, 4);
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0].id, "client-7-surface-3");
        assert_eq!(reason, "displayd unavailable");
        assert!(std::mem::size_of::<super::PendingCanonicalCommit>() < 128);
    }

    #[test]
    fn pending_replay_retains_surface_damage_metadata() {
        let handle = waybroker_common::PixelTransportHandle {
            client_id: 7,
            surface_id: "client-7-surface-3".into(),
            buffer_generation: 3,
            scene_generation: 4,
        };
        let damage = waybroker_common::Rect { x: 1, y: 2, width: 3, height: 4 };
        let scene = super::CanonicalSceneState {
            generation: 4,
            clients: Default::default(),
            pending: Some(super::PendingCanonicalCommit {
                generation: 4,
                surfaces: vec![SurfaceSnapshot {
                    id: handle.surface_id.clone(),
                    pixel_transport: Some(handle),
                    damage_rects: vec![damage],
                    ..Default::default()
                }],
                #[cfg(test)]
                pixel_payloads: Vec::new(),
                reason: "displayd unavailable".into(),
            }),
            ..Default::default()
        };

        let (_, surfaces, _) = super::pending_replay_commit(&scene).unwrap();

        assert_eq!(surfaces[0].damage_rects, vec![damage]);
    }

    #[test]
    fn completion_waylandd_10k_scene_storm_coalesces_to_latest_metadata_only() {
        let mut scene = super::CanonicalSceneState::default();
        for generation in 1..=10_000 {
            super::coalesce_pending_commit(
                &mut scene,
                super::PendingCanonicalCommit {
                    generation,
                    surfaces: vec![SurfaceSnapshot {
                        id: format!("surface-{generation}"),
                        ..Default::default()
                    }],
                    #[cfg(test)]
                    pixel_payloads: Vec::new(),
                    reason: format!("deferred-{generation}"),
                },
            );
        }

        let pending = scene.pending.as_ref().expect("latest pending scene");
        assert_eq!(pending.generation, 10_000);
        assert_eq!(pending.surfaces.len(), 1);
        assert_eq!(pending.surfaces[0].id, "surface-10000");
        assert_eq!(pending.reason, "deferred-10000");
        assert!(std::mem::size_of::<super::PendingCanonicalCommit>() < 128);
    }

    #[test]
    fn stale_lock_without_socket_is_treated_as_stale() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let base = std::env::temp_dir().join(format!("tuff-xwin-waylandd-test-{unique}"));
        let path = base.join("wayland-1");
        let lock_path = base.join("wayland-1.lock");
        fs::create_dir_all(&base).unwrap();
        fs::write(&lock_path, b"123\n").unwrap();

        assert!(socket_lock_is_stale(&path, &lock_path));

        let _ = fs::remove_file(&lock_path);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn test_handle_wayland_capture_request_rejection() {
        // Since we can't easily mock displayd socket here without more boilerplate,
        // we at least test that it fails gracefully when displayd is not running.
        let config = super::Config::default();
        let (event, _) = super::handle_wayland_capture_request("eDP-1", &config, None).await;

        if let WaylandEvent::Rejected { reason } = event {
            assert!(
                reason.contains("No such file or directory")
                    || reason.contains("connection refused")
                    || reason.contains("failed to connect")
            );
        } else {
            panic!("Expected rejection when displayd is missing, got {:?}", event);
        }
    }

    #[tokio::test]
    async fn test_ime_state_transitions() {
        use waybroker_common::{ImeBridgeMode, ImeCommand, ImeEvent};
        let mut state = super::ImeRuntimeState::default();
        let mut backend = super::FakeImeBackend;
        assert_eq!(state.bridge_mode, ImeBridgeMode::Disabled);

        // Test mode change
        let event = super::handle_ime_command(
            ImeCommand::SetImeBridgeMode { mode: ImeBridgeMode::ProtocolStub },
            &mut state,
            &mut backend,
        );
        assert_eq!(event, ImeEvent::BridgeModeChanged { mode: ImeBridgeMode::ProtocolStub });
        assert_eq!(state.bridge_mode, ImeBridgeMode::ProtocolStub);

        // Test focus change
        let event = super::handle_ime_command(
            ImeCommand::FocusTextSurface { surface_id: "editor-1".into() },
            &mut state,
            &mut backend,
        );
        assert_eq!(event, ImeEvent::TextFocusChanged { surface_id: Some("editor-1".into()) });
        assert_eq!(state.focused_surface_id.as_deref(), Some("editor-1"));

        // Test status query
        let event = super::handle_ime_command(ImeCommand::GetImeStatus, &mut state, &mut backend);
        if let ImeEvent::Status { status } = event {
            assert_eq!(status.bridge_mode, ImeBridgeMode::ProtocolStub);
            assert_eq!(status.focused_surface_id.as_deref(), Some("editor-1"));
        } else {
            panic!("expected status event");
        }

        // Test clear focus
        let event = super::handle_ime_command(ImeCommand::ClearTextFocus, &mut state, &mut backend);
        assert_eq!(event, ImeEvent::TextFocusChanged { surface_id: None });
        assert_eq!(state.focused_surface_id, None);

        // Test preedit
        let event = super::handle_ime_command(
            ImeCommand::PreeditString { text: "hello".into(), cursor_begin: 5, cursor_end: 5 },
            &mut state,
            &mut backend,
        );
        assert_eq!(
            event,
            ImeEvent::PreeditUpdated { text: "hello".into(), cursor_begin: 5, cursor_end: 5 }
        );
        assert!(state.preedit_active);

        // Test cursor rect
        let event = super::handle_ime_command(
            ImeCommand::SetCursorRect { x: 10, y: 20, width: 0, height: 16 },
            &mut state,
            &mut backend,
        );
        assert_eq!(
            event,
            ImeEvent::CursorRectChanged {
                rect: waybroker_common::Rect { x: 10, y: 20, width: 0, height: 16 }
            }
        );
        assert_eq!(state.cursor_rect.unwrap().y, 20);

        // Test commit
        let event = super::handle_ime_command(
            ImeCommand::CommitString { text: "hello".into() },
            &mut state,
            &mut backend,
        );
        assert_eq!(event, ImeEvent::StringCommitted { text: "hello".into() });
        assert!(!state.preedit_active);
        assert_eq!(state.commit_count, 1);

        // Test surrounding text and content type
        let event = super::handle_ime_command(
            ImeCommand::SetSurroundingText { text: "world".into(), cursor: 5, anchor: 5 },
            &mut state,
            &mut backend,
        );
        assert_eq!(
            event,
            ImeEvent::SurroundingTextChanged { text: "world".into(), cursor: 5, anchor: 5 }
        );
        assert_eq!(state.surrounding_text.as_deref(), Some("world"));

        let event = super::handle_ime_command(
            ImeCommand::SetContentType { hint: 1, purpose: 2 },
            &mut state,
            &mut backend,
        );
        assert_eq!(event, ImeEvent::ContentTypeChanged { hint: 1, purpose: 2 });
        assert_eq!(state.content_purpose, 2);
    }

    #[tokio::test]
    async fn test_dnd_and_data_transfer_lifecycle() {
        use waybroker_common::{WaylandCommand, WaylandEvent};
        let mut registry = mock_surface_registry();
        let mut data_payloads = super::DataPayloadRegistry::default();
        let config = super::Config::default();

        // Start Drag
        let (event, _) = super::handle_wayland_command(
            WaylandCommand::StartDrag {
                source_id: "src-1".into(),
                surface_id: "konsole-1".into(),
                mime_types: vec!["text/plain".into()],
            },
            &mut registry,
            &mut data_payloads,
            None,
            &config,
        )
        .await;
        assert_eq!(event, WaylandEvent::DragStarted { source_id: "src-1".into() });
        assert_eq!(data_payloads.dnd.status, super::DnDStatus::Dragging);
        assert_eq!(data_payloads.dnd.source_id.as_deref(), Some("src-1"));

        // Drag Enter
        let (event, _) = super::handle_wayland_command(
            WaylandCommand::DragEnter {
                surface_id: "target-1".into(),
                x: 100.0,
                y: 200.0,
                mime_types: vec!["text/plain".into()],
            },
            &mut registry,
            &mut data_payloads,
            None,
            &config,
        )
        .await;
        assert_eq!(event, WaylandEvent::DragEntered { surface_id: "target-1".into() });
        assert_eq!(data_payloads.dnd.target_surface_id.as_deref(), Some("target-1"));

        // Write Data
        let _ = super::handle_wayland_command(
            WaylandCommand::WriteData {
                source_id: "src-1".into(),
                mime_type: "text/plain".into(),
                data: b"hello drop".to_vec(),
            },
            &mut registry,
            &mut data_payloads,
            None,
            &config,
        )
        .await;

        // Drop
        let (event, _) = super::handle_wayland_command(
            WaylandCommand::DragDrop,
            &mut registry,
            &mut data_payloads,
            None,
            &config,
        )
        .await;
        assert_eq!(event, WaylandEvent::DragDropped);
        assert_eq!(data_payloads.dnd.status, super::DnDStatus::Dropped);

        // Read Data
        let (event, _) = super::handle_wayland_command(
            WaylandCommand::ReadData { source_id: "src-1".into(), mime_type: "text/plain".into() },
            &mut registry,
            &mut data_payloads,
            None,
            &config,
        )
        .await;
        if let WaylandEvent::DataRead { source_id, mime_type, data } = event {
            assert_eq!(source_id, "src-1");
            assert_eq!(mime_type, "text/plain");
            assert_eq!(data.unwrap(), b"hello drop");
        } else {
            panic!("Expected DataRead");
        }
    }

    #[tokio::test]
    async fn test_relative_pointer_motion() {
        use waybroker_common::{WaylandCommand, WaylandEvent};
        let mut registry = mock_surface_registry();
        let mut data_payloads = super::DataPayloadRegistry::default();
        let config = super::Config::default();

        let (event, _) = super::handle_wayland_command(
            WaylandCommand::InjectRelativePointerMotion {
                surface_id: "game-1".into(),
                dx: 1.5,
                dy: -2.0,
                dx_unaccel: 1.0,
                dy_unaccel: -2.0,
                timestamp: 1000,
            },
            &mut registry,
            &mut data_payloads,
            None,
            &config,
        )
        .await;

        if let WaylandEvent::RelativePointerMotion {
            surface_id,
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            timestamp,
        } = event
        {
            assert_eq!(surface_id, "game-1");
            assert_eq!(dx, 1.5);
            assert_eq!(dy, -2.0);
            assert_eq!(dx_unaccel, 1.0);
            assert_eq!(dy_unaccel, -2.0);
            assert_eq!(timestamp, 1000);
        } else {
            panic!("Expected RelativePointerMotion");
        }
    }

    #[test]
    fn test_wire_test_socket_path_validation() {
        use super::Config;
        let args = vec![
            "waylandd".to_string(),
            "--wire-test-socket".to_string(),
            "/run/user/1000/test.sock".to_string(),
        ];
        assert!(Config::from_args(args.into_iter().skip(1)).is_err());

        let args2 = vec![
            "waylandd".to_string(),
            "--wire-test-socket".to_string(),
            "/tmp/test.sock".to_string(),
        ];
        assert!(Config::from_args(args2.into_iter().skip(1)).is_ok());
    }

    #[test]
    fn canonical_scene_order_is_deterministic_and_assigns_z_order() {
        let make_surface = |id: &str, creation_sequence: u64| SurfaceSnapshot {
            id: id.into(),
            placement: SurfacePlacement { z: 0, visible: true, ..Default::default() },
            creation_sequence,
            ..Default::default()
        };
        let ordered = super::order_scene_surfaces(vec![
            make_surface("client-2-surface-4", 2),
            make_surface("client-1-surface-7", 1),
        ]);
        assert_eq!(
            ordered.iter().map(|surface| surface.id.as_str()).collect::<Vec<_>>(),
            vec!["client-1-surface-7", "client-2-surface-4"]
        );
        assert_eq!(ordered[0].placement.z, 0);
        assert_eq!(ordered[1].placement.z, 1);

        let reversed = super::order_scene_surfaces(vec![
            make_surface("client-1-surface-7", 1),
            make_surface("client-2-surface-4", 2),
        ]);
        assert_eq!(
            reversed.iter().map(|surface| surface.id.as_str()).collect::<Vec<_>>(),
            ordered.iter().map(|surface| surface.id.as_str()).collect::<Vec<_>>()
        );
    }
}

#[cfg(test)]
mod topology_fanout_tests {
    use super::*;

    fn registry_with(
        capacity: usize,
    ) -> (TopologyRegistry, Receiver<ClientCommand>, Arc<AtomicBool>) {
        let (sender, receiver) = sync_channel(capacity);
        let resync_requested = Arc::new(AtomicBool::new(false));
        let endpoint =
            TopologyClientEndpoint { sender, resync_requested: resync_requested.clone() };
        let mut clients = BTreeMap::new();
        clients.insert(1, endpoint);
        (
            TopologyRegistry { clients, epoch: 1, sequence: 1, projection: BTreeMap::new() },
            receiver,
            resync_requested,
        )
    }

    #[test]
    fn full_fanout_keeps_client_registered_and_requests_resync() {
        let (mut reg, receiver, resync_requested) = registry_with(1);
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 1 },
            &mut reg,
        );
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 2 },
            &mut reg,
        );
        assert!(reg.clients.contains_key(&1));
        assert!(resync_requested.load(Ordering::Acquire));
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn saturated_client_does_not_receive_more_diff_commands() {
        let (mut reg, _receiver, resync_requested) = registry_with(1);
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 1 },
            &mut reg,
        );
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 2 },
            &mut reg,
        );
        assert!(resync_requested.load(Ordering::Acquire));
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 3 },
            &mut reg,
        );
        assert_eq!(reg.clients.len(), 1);
    }

    #[test]
    fn disconnected_fanout_endpoint_is_removed_only_on_disconnect() {
        let (mut reg, receiver, _resync_requested) = registry_with(1);
        drop(receiver);
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 1 },
            &mut reg,
        );
        assert!(reg.clients.is_empty());
    }

    #[test]
    fn one_saturated_client_does_not_block_a_healthy_client() {
        let (full_sender, full_receiver) = sync_channel(1);
        let (healthy_sender, healthy_receiver) = sync_channel(1);
        let full_flag = Arc::new(AtomicBool::new(false));
        let healthy_flag = Arc::new(AtomicBool::new(false));
        let mut clients = BTreeMap::new();
        clients.insert(
            1,
            TopologyClientEndpoint { sender: full_sender, resync_requested: full_flag.clone() },
        );
        clients.insert(
            2,
            TopologyClientEndpoint { sender: healthy_sender, resync_requested: healthy_flag },
        );
        let mut reg =
            TopologyRegistry { clients, epoch: 1, sequence: 1, projection: BTreeMap::new() };
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 1 },
            &mut reg,
        );
        broadcast_client_command(
            ClientCommand::RecalculateMembership { epoch: 1, sequence: 2 },
            &mut reg,
        );
        assert!(full_flag.load(Ordering::Acquire));
        assert!(full_receiver.try_recv().is_ok());
        assert!(healthy_receiver.try_recv().is_ok());
        assert_eq!(reg.clients.len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn flush_delivers_a_queued_wayland_event_once_over_the_socket() {
        let mut core = wayland_wire::core::HeadlessWireCore::default();
        core.dispatch(wayland_wire::WaylandMessage::new(
            wayland_wire::WaylandObjectId::DISPLAY,
            wayland_wire::WaylandOpcode(0),
            7u32.to_le_bytes().to_vec(),
        ))
        .unwrap();
        let (server, mut client) = UnixStream::pair().unwrap();
        flush_pending_client_events(&server, &mut core).unwrap();
        let mut header = [0u8; 8];
        client.read_exact(&mut header).unwrap();
        let object_id = u32::from_le_bytes(header[..4].try_into().unwrap());
        let word = u32::from_le_bytes(header[4..].try_into().unwrap());
        assert_eq!(object_id, 7);
        assert_eq!(word & 0xffff, 0);
        assert_eq!(word >> 16, 12);
        let mut payload = [0u8; 4];
        client.read_exact(&mut payload).unwrap();
        assert_eq!(u32::from_le_bytes(payload), 0);
        let mut delete_header = [0u8; 8];
        client.read_exact(&mut delete_header).unwrap();
        assert_eq!(u32::from_le_bytes(delete_header[..4].try_into().unwrap()), 1);
        let delete_word = u32::from_le_bytes(delete_header[4..].try_into().unwrap());
        assert_eq!(delete_word & 0xffff, 1);
        assert_eq!(delete_word >> 16, 12);
        let mut delete_payload = [0u8; 4];
        client.read_exact(&mut delete_payload).unwrap();
        assert_eq!(u32::from_le_bytes(delete_payload), 7);
        assert!(core.drain_events().is_empty());
        client.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let mut duplicate = [0u8; 1];
        assert!(client.read(&mut duplicate).is_err());
    }

    #[test]
    fn xwin_sec_denies_hostile_x11bridge_wayland_commands() {
        let cases = [
            (
                WaylandCommand::WriteData {
                    source_id: "src-1".into(),
                    mime_type: "text/plain".into(),
                    data: vec![1, 2, 3],
                },
                "XSB-0005:",
            ),
            (
                WaylandCommand::ReadData {
                    source_id: "src-1".into(),
                    mime_type: "text/plain".into(),
                },
                "XSB-0005:",
            ),
            (
                WaylandCommand::StartDrag {
                    source_id: "src-1".into(),
                    surface_id: "surf-1".into(),
                    mime_types: vec!["text/plain".into()],
                },
                "XSB-0007:",
            ),
            (WaylandCommand::CaptureOutput { output: "eDP-1".into() }, "XSB-0008:"),
            (WaylandCommand::StartRecord { output: "eDP-1".into(), fps: 30 }, "XSB-0008:"),
            (WaylandCommand::StopRecord { output: "eDP-1".into() }, "XSB-0008:"),
            (WaylandCommand::DragDrop, "XSB-0007:"),
            (WaylandCommand::GetSurfaceRegistry, "XSB-0003:"),
        ];
        for (cmd, expected_code) in cases {
            let rejected = super::authorize_wayland_command(ServiceRole::X11Bridge, &cmd)
                .expect("X11Bridge must be denied");
            match rejected {
                WaylandEvent::Rejected { reason } => {
                    assert!(
                        reason.starts_with(expected_code),
                        "expected {expected_code}, got {reason}"
                    );
                }
                other => panic!("expected Rejected, got {other:?}"),
            }
            assert!(
                super::authorize_wayland_command(ServiceRole::Waylandd, &cmd).is_none(),
                "Waylandd authority should pass"
            );
        }
        assert!(
            super::authorize_wayland_command(
                ServiceRole::Compd,
                &WaylandCommand::CaptureOutput { output: "eDP-1".into() },
            )
            .is_some(),
            "Compd must not capture outputs without grant"
        );
        assert!(
            super::authorize_wayland_command(
                ServiceRole::X11Bridge,
                &WaylandCommand::InjectRelativePointerMotion {
                    surface_id: "surf-1".into(),
                    dx: 1.0,
                    dy: 2.0,
                    dx_unaccel: 1.0,
                    dy_unaccel: 2.0,
                    timestamp: 1,
                },
            )
            .is_some(),
            "X11Bridge must not inject relative pointer motion"
        );
        assert!(
            super::authorize_ime_command(
                ServiceRole::X11Bridge,
                &ImeCommand::CommitString { text: "spoof".into() },
            )
            .is_some(),
            "X11Bridge must not commit IME text"
        );
        assert!(
            super::authorize_ime_command(
                ServiceRole::Lockd,
                &ImeCommand::SetImeBridgeMode { mode: ImeBridgeMode::Disabled },
            )
            .is_some(),
            "Lockd must not mutate IME bridge mode"
        );
        assert!(
            super::authorize_ime_command(
                ServiceRole::Waylandd,
                &ImeCommand::CommitString { text: "ok".into() },
            )
            .is_none(),
            "Waylandd authority should pass IME command"
        );
        assert!(
            super::authorize_ime_command(ServiceRole::X11Bridge, &ImeCommand::GetImeStatus)
                .is_none(),
            "GetImeStatus stays readable"
        );
    }

    #[test]
    fn presentation_skipped_advances_accepted_generation_without_presentation_cache() {
        let mut scene = super::CanonicalSceneState::default();
        let skipped = DisplayEvent::PresentationSkipped {
            commit_id: 10,
            reason: "no presentation obligation".into(),
        };
        super::record_scene_commit_outcome(&mut scene, 5, &skipped);
        assert_eq!(scene.last_accepted_generation, 5);
        assert_eq!(scene.last_presented_generation, 0);
        assert!(scene.last_presentation.is_none());

        let presented = DisplayEvent::FramePresented {
            commit_id: 11,
            timestamp: 100,
            refresh_ns: 16_666_667,
            seq: 1,
            flags: 0,
        };
        super::record_scene_commit_outcome(&mut scene, 6, &presented);
        assert_eq!(scene.last_accepted_generation, 6);
        assert_eq!(scene.last_presented_generation, 6);
        assert_eq!(scene.last_presentation, Some(presented));

        // Later skipped generation must not overwrite last_presented_generation/last_presentation.
        super::record_scene_commit_outcome(&mut scene, 7, &skipped);
        assert_eq!(scene.last_accepted_generation, 7);
        assert_eq!(scene.last_presented_generation, 6);
        assert!(matches!(scene.last_presentation, Some(DisplayEvent::FramePresented { commit_id: 11, .. })));

        assert!(matches!(
            super::classify_presentation_rejection("presentation is still pending for commit_id 3".into()),
            super::CommitProductionSceneError::Recoverable(_)
        ));
        assert!(matches!(
            super::classify_presentation_rejection("unknown presentation commit_id 99".into()),
            super::CommitProductionSceneError::Fatal(_)
        ));
    }
}

#[cfg(test)]
mod completion_tests {
    use super::*;
    include!("new_tests.rs");
}
