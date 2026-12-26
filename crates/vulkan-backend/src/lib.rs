use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ash::{vk, Device, Entry, Instance};
use parking_lot::Mutex;
use tokio::time::sleep;
use waybroker_common::accel::global_accel_policy;
use zeroize::Zeroize;

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::*;

const DEFAULT_PACKET_MIN_BATCH_BYTES: usize = 32 * 1024;
const DEFAULT_TIMEOUT_MS: u64 = 250;
const MAX_TIMEOUT_MS: u64 = 5_000;
const MIN_PENDING_POLL_MS: u64 = 1;
const MAX_PENDING_GPU_SUBMISSIONS: usize = 64;
const MAX_TERMINAL_RESULTS: usize = MAX_PENDING_GPU_SUBMISSIONS * 2;
const MAX_GPU_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_SURFACE_WORDS: usize = 1_048_576;
const MAX_TOTAL_GPU_ALLOCATION_BYTES: u64 = 256 * 1024 * 1024;
const MAX_IMPORTED_DMABUF_IMAGES: usize = 256;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const DMABUF_FENCE_TIMEOUT_NS: u64 = 2_000_000_000;
static NEXT_BACKEND_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

// SPIR-V for the matching shader.comp probe/assist shader. The shader increments
// each u32 in the supplied metadata buffer. Caller-visible rendering and filtering
// semantics remain CPU/SIMD authoritative; this backend does not claim to be a
// pixel compositor or screenshot transform implementation.
const COMPUTE_SHADER_BYTES: &[u8] = include_bytes!("shader.spv");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VulkanBackendState {
    Uninitialized,
    Ready,
    Disabled,
    Faulted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VulkanExecutionPath {
    Vulkan,
    CpuFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanQueueRoutingMode {
    ComputeOnly,
    SplitTransferCompute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanMemoryPath {
    HostVisibleDirect,
    DeviceLocalStaged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VulkanWorkloadClass {
    MaintenanceHashing,
    AuditScan,
    PacketPreclassification,
    BulkPrefilter,
    ScreenshotRefine,
    SceneComposition,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanQueueClass {
    Any,
    ComputeOnly,
    TransferPreferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanPollStatus {
    Pending,
    Completed,
    TimedOut,
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VulkanFallbackReason {
    NotInitialized,
    DisabledByPolicy,
    CapabilityUnavailable,
    BelowBatchThreshold,
    Timeout,
    SubmissionRejected,
    DriverUnavailable,
    ProbeStageStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanProbeStage {
    InitOnly,
    AfterResourceAlloc,
    AfterDescriptorUpdate,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZeroizeScope {
    DeviceBuffers,
    HostStagingBuffers,
    AllTransientBuffers,
}

#[derive(Debug, Clone)]
pub struct VulkanBackendConfig {
    pub enable_vulkan: bool,
    pub packet_preclassification_min_batch_bytes: usize,
    pub submit_timeout: Duration,
}

impl Default for VulkanBackendConfig {
    fn default() -> Self {
        let accel_policy = global_accel_policy();
        Self {
            enable_vulkan: cfg!(feature = "accel-vulkan") && accel_policy.prefers_vulkan(),
            packet_preclassification_min_batch_bytes: DEFAULT_PACKET_MIN_BATCH_BYTES,
            submit_timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VulkanDmabufCapabilities {
    pub external_memory_fd: bool,
    pub external_memory_dma_buf: bool,
    pub image_drm_format_modifier: bool,
    pub image_format_list: bool,
    /// `(drm_fourcc, drm_modifier)` pairs reported directly by the physical device.
    pub supported_modifiers: Vec<(u32, u64)>,
}

impl VulkanDmabufCapabilities {
    pub fn has_required_extensions(&self) -> bool {
        self.external_memory_fd
            && self.external_memory_dma_buf
            && self.image_drm_format_modifier
    }

    pub fn is_import_ready(&self) -> bool {
        self.has_required_extensions() && !self.supported_modifiers.is_empty()
    }
}

#[derive(Debug)]
pub struct DmabufImportRequest {
    pub fd: std::os::unix::io::OwnedFd,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub offset: u32,
    pub drm_fourcc: u32,
    pub modifier: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmabufImportSummary {
    pub width: u32,
    pub height: u32,
    pub drm_fourcc: u32,
    pub modifier: u64,
    pub memory_size: u64,
    pub memory_type_index: u32,
    pub dedicated_allocation: bool,
    pub fd_memory_type_bits: u32,
    pub image_memory_type_bits: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmabufImageHandle {
    pub backend_instance_id: u64,
    pub generation: u64,
    pub id: u64,
    pub summary: DmabufImportSummary,
}

struct ImportedDmabufRecord {
    image: vk::Image,
    memory: vk::DeviceMemory,
    memory_size: u64,
    width: u32,
    height: u32,
    current_layout: vk::ImageLayout,
    external_ownership_acquired: bool,
    in_flight_fence: vk::Fence,
}

struct QuarantinedDmabufReadback {
    fence: vk::Fence,
    command_buffer: vk::CommandBuffer,
    staging_buffer: vk::Buffer,
    staging_memory: vk::DeviceMemory,
    staging_size: u64,
    /// Imported DMA-BUF image referenced by `command_buffer`; moved out of
    /// `imported_dmabuf_images` so `release_dmabuf_image` / `HandleGuard`
    /// cannot destroy it while the GPU submission is still in flight.
    /// Its `in_flight_fence` is always null here because `self.fence` owns it.
    image_record: Option<ImportedDmabufRecord>,
}

#[derive(Debug, Clone)]
pub struct VulkanBackendCapabilities {
    pub compute_available: bool,
    pub transfer_available: bool,
    pub dmabuf_import_enabled: bool,
    pub driver_name: String,
    pub device_name: String,
}

impl Default for VulkanBackendCapabilities {
    fn default() -> Self {
        Self {
            compute_available: false,
            transfer_available: false,
            dmabuf_import_enabled: false,
            driver_name: "cpu-fallback-contract".to_string(),
            device_name: "unbound".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct VulkanBatchSubmission {
    pub workload: VulkanWorkloadClass,
    pub payload_len: usize,
    pub surface_words: Option<Vec<u32>>,
    pub timeout: Duration,
    pub requires_zeroize: bool,
    pub allows_gpu: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VulkanBatchHandle {
    pub id: u64,
    generation: u64,
    workload: VulkanWorkloadClass,
    path: VulkanExecutionPath,
    fallback_reason: Option<VulkanFallbackReason>,
}

#[derive(Debug, Clone)]
pub struct VulkanBatchResult {
    pub handle: VulkanBatchHandle,
    pub path: VulkanExecutionPath,
    pub workload: VulkanWorkloadClass,
    pub fallback_reason: Option<VulkanFallbackReason>,
    pub completed_at: Instant,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VulkanBackendMetrics {
    pub total_submissions: u64,
    pub vulkan_submissions: u64,
    pub cpu_fallback_submissions: u64,
    pub completed_vulkan_submissions: u64,
    pub timed_out_submissions: u64,
    pub driver_faults: u64,
    pub current_gpu_allocation_bytes: u64,
    pub peak_gpu_allocation_bytes: u64,
    pub zeroized_host_bytes: u64,
    pub zeroized_device_bytes: u64,
    pub pending_gpu_submissions: usize,
    pub quarantined_gpu_submissions: usize,
}

pub struct VulkanBackend {
    config: VulkanBackendConfig,
    inner: Mutex<VulkanBackendInner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SubmissionKey {
    generation: u64,
    id: u64,
}

struct VulkanBackendInner {
    state: VulkanBackendState,
    capabilities: VulkanBackendCapabilities,

    _entry: Option<Entry>,
    instance: Option<Instance>,
    device: Option<Device>,
    physical_device: vk::PhysicalDevice,
    compute_queue: vk::Queue,
    compute_queue_family_index: u32,
    backend_instance_id: u64,
    dmabuf_import_enabled: bool,
    dmabuf_generation: u64,
    next_dmabuf_image_id: u64,
    imported_dmabuf_images: HashMap<u64, ImportedDmabufRecord>,
    quarantined_dmabuf_images: Vec<ImportedDmabufRecord>,
    quarantined_dmabuf_readbacks: Vec<QuarantinedDmabufReadback>,

    compute_pipeline: vk::Pipeline,
    pipeline_layout: vk::PipelineLayout,
    descriptor_set_layout: vk::DescriptorSetLayout,
    command_pool: vk::CommandPool,

    next_submission_id: u64,
    submission_generation: u64,
    handle_space_exhausted: bool,
    submissions: HashMap<SubmissionKey, VulkanStoredSubmission>,
    quarantined: HashMap<SubmissionKey, VulkanStoredSubmission>,
    terminal_results: HashMap<SubmissionKey, VulkanTerminalRecord>,
    terminal_order: VecDeque<SubmissionKey>,
    metrics: VulkanBackendMetrics,
}

struct VulkanStoredSubmission {
    workload: VulkanWorkloadClass,
    fence: vk::Fence,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    descriptor_pool: vk::DescriptorPool,
    command_buffer: vk::CommandBuffer,
    allocation_size: vk::DeviceSize,
    deadline: Instant,
    completed_at: Option<Instant>,
    requires_zeroize: bool,
}

#[derive(Debug, Clone, Copy)]
struct VulkanTerminalRecord {
    status: VulkanPollStatus,
    fallback_reason: VulkanFallbackReason,
    completed_at: Instant,
}

#[derive(Debug)]
enum SubmitError {
    Vulkan(vk::Result),
    Contract(&'static str),
}

impl From<vk::Result> for SubmitError {
    fn from(value: vk::Result) -> Self {
        Self::Vulkan(value)
    }
}

impl SubmitError {
    fn is_device_lost(&self) -> bool {
        matches!(self, Self::Vulkan(vk::Result::ERROR_DEVICE_LOST))
    }
}

impl std::fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Vulkan(error) => write!(formatter, "Vulkan error: {error:?}"),
            Self::Contract(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for SubmitError {}

struct VulkanInitGuard {
    entry: Option<Entry>,
    instance: Option<Instance>,
    device: Option<Device>,
    descriptor_set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    shader_module: vk::ShaderModule,
    compute_pipeline: vk::Pipeline,
    command_pool: vk::CommandPool,
}

impl VulkanInitGuard {
    fn new(entry: Entry) -> Self {
        Self {
            entry: Some(entry),
            instance: None,
            device: None,
            descriptor_set_layout: vk::DescriptorSetLayout::null(),
            pipeline_layout: vk::PipelineLayout::null(),
            shader_module: vk::ShaderModule::null(),
            compute_pipeline: vk::Pipeline::null(),
            command_pool: vk::CommandPool::null(),
        }
    }

    fn commit(
        mut self,
        inner: &mut VulkanBackendInner,
        physical_device: vk::PhysicalDevice,
        compute_queue: vk::Queue,
    ) {
        inner._entry = self.entry.take();
        inner.instance = self.instance.take();
        inner.device = self.device.take();
        inner.physical_device = physical_device;
        inner.compute_queue = compute_queue;
        inner.compute_pipeline =
            std::mem::replace(&mut self.compute_pipeline, vk::Pipeline::null());
        inner.pipeline_layout =
            std::mem::replace(&mut self.pipeline_layout, vk::PipelineLayout::null());
        inner.descriptor_set_layout =
            std::mem::replace(&mut self.descriptor_set_layout, vk::DescriptorSetLayout::null());
        inner.command_pool = std::mem::replace(&mut self.command_pool, vk::CommandPool::null());
    }
}

impl Drop for VulkanInitGuard {
    fn drop(&mut self) {
        if let Some(device) = self.device.as_ref() {
            unsafe {
                if self.command_pool != vk::CommandPool::null() {
                    device.destroy_command_pool(self.command_pool, None);
                }
                if self.compute_pipeline != vk::Pipeline::null() {
                    device.destroy_pipeline(self.compute_pipeline, None);
                }
                if self.shader_module != vk::ShaderModule::null() {
                    device.destroy_shader_module(self.shader_module, None);
                }
                if self.pipeline_layout != vk::PipelineLayout::null() {
                    device.destroy_pipeline_layout(self.pipeline_layout, None);
                }
                if self.descriptor_set_layout != vk::DescriptorSetLayout::null() {
                    device.destroy_descriptor_set_layout(self.descriptor_set_layout, None);
                }
                device.destroy_device(None);
            }
        }
        if let Some(instance) = self.instance.as_ref() {
            unsafe {
                instance.destroy_instance(None);
            }
        }
    }
}

struct PendingGpuResources<'a> {
    device: &'a Device,
    command_pool: vk::CommandPool,
    fence: vk::Fence,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    descriptor_pool: vk::DescriptorPool,
    command_buffer: vk::CommandBuffer,
    allocation_size: vk::DeviceSize,
    requires_zeroize: bool,
    armed: bool,
}

impl<'a> PendingGpuResources<'a> {
    fn new(device: &'a Device, command_pool: vk::CommandPool, requires_zeroize: bool) -> Self {
        Self {
            device,
            command_pool,
            fence: vk::Fence::null(),
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            allocation_size: 0,
            requires_zeroize,
            armed: true,
        }
    }

    fn into_stored(
        mut self,
        workload: VulkanWorkloadClass,
        deadline: Instant,
    ) -> VulkanStoredSubmission {
        let stored = VulkanStoredSubmission {
            workload,
            fence: self.fence,
            buffer: self.buffer,
            memory: self.memory,
            descriptor_pool: self.descriptor_pool,
            command_buffer: self.command_buffer,
            allocation_size: self.allocation_size,
            deadline,
            completed_at: None,
            requires_zeroize: self.requires_zeroize,
        };
        self.armed = false;
        stored
    }
}

impl Drop for PendingGpuResources<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        unsafe {
            if self.requires_zeroize
                && self.memory != vk::DeviceMemory::null()
                && self.allocation_size != 0
            {
                let _ = zeroize_device_memory(self.device, self.memory, self.allocation_size);
            }
            if self.fence != vk::Fence::null() {
                self.device.destroy_fence(self.fence, None);
            }
            if self.command_buffer != vk::CommandBuffer::null()
                && self.command_pool != vk::CommandPool::null()
            {
                self.device.free_command_buffers(self.command_pool, &[self.command_buffer]);
            }
            if self.descriptor_pool != vk::DescriptorPool::null() {
                self.device.destroy_descriptor_pool(self.descriptor_pool, None);
            }
            if self.buffer != vk::Buffer::null() {
                self.device.destroy_buffer(self.buffer, None);
            }
            if self.memory != vk::DeviceMemory::null() {
                self.device.free_memory(self.memory, None);
            }
        }
    }
}

impl VulkanBackend {
    pub fn new(config: VulkanBackendConfig) -> Self {
        Self {
            config,
            inner: Mutex::new(VulkanBackendInner {
                state: VulkanBackendState::Uninitialized,
                capabilities: VulkanBackendCapabilities::default(),
                _entry: None,
                instance: None,
                device: None,
                physical_device: vk::PhysicalDevice::null(),
                compute_queue: vk::Queue::null(),
                compute_queue_family_index: 0,
                backend_instance_id: NEXT_BACKEND_INSTANCE_ID.fetch_add(1, Ordering::Relaxed),
                dmabuf_import_enabled: false,
                dmabuf_generation: 1,
                next_dmabuf_image_id: 1,
                imported_dmabuf_images: HashMap::new(),
                quarantined_dmabuf_images: Vec::new(),
                quarantined_dmabuf_readbacks: Vec::new(),
                compute_pipeline: vk::Pipeline::null(),
                pipeline_layout: vk::PipelineLayout::null(),
                descriptor_set_layout: vk::DescriptorSetLayout::null(),
                command_pool: vk::CommandPool::null(),
                next_submission_id: 1,
                submission_generation: 1,
                handle_space_exhausted: false,
                submissions: HashMap::new(),
                quarantined: HashMap::new(),
                terminal_results: HashMap::new(),
                terminal_order: VecDeque::new(),
                metrics: VulkanBackendMetrics::default(),
            }),
        }
    }

    pub fn query_dmabuf_capabilities(&self) -> VulkanDmabufCapabilities {
        const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
        const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;

        let inner = self.inner.lock();
        let (Some(instance), physical_device) = (inner.instance.as_ref(), inner.physical_device)
        else {
            return VulkanDmabufCapabilities::default();
        };
        if physical_device == vk::PhysicalDevice::null() {
            return VulkanDmabufCapabilities::default();
        }
        let Ok(extensions) =
            (unsafe { instance.enumerate_device_extension_properties(physical_device) })
        else {
            return VulkanDmabufCapabilities::default();
        };

        let mut caps = VulkanDmabufCapabilities::default();
        for ext in extensions {
            let name = unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) }.to_string_lossy();
            match name.as_ref() {
                "VK_KHR_external_memory_fd" => caps.external_memory_fd = true,
                "VK_EXT_external_memory_dma_buf" => caps.external_memory_dma_buf = true,
                "VK_EXT_image_drm_format_modifier" => caps.image_drm_format_modifier = true,
                "VK_KHR_image_format_list" => caps.image_format_list = true,
                _ => {}
            }
        }
        if !caps.has_required_extensions() {
            return caps;
        }

        let mut modifier_list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut format_props = vk::FormatProperties2::builder().push_next(&mut modifier_list);
        unsafe {
            instance.get_physical_device_format_properties2(
                physical_device,
                vk::Format::B8G8R8A8_UNORM,
                &mut format_props,
            );
        }
        let count = modifier_list.drm_format_modifier_count as usize;
        if count > 0 {
            let mut modifiers = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
            let mut modifier_list = vk::DrmFormatModifierPropertiesListEXT::builder()
                .drm_format_modifier_properties(&mut modifiers);
            let mut format_props = vk::FormatProperties2::builder().push_next(&mut modifier_list);
            unsafe {
                instance.get_physical_device_format_properties2(
                    physical_device,
                    vk::Format::B8G8R8A8_UNORM,
                    &mut format_props,
                );
            }
            for entry in &modifiers {
                if entry
                    .drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::SAMPLED_IMAGE)
                {
                    caps.supported_modifiers.push((DRM_FORMAT_ARGB8888, entry.drm_format_modifier));
                    caps.supported_modifiers.push((DRM_FORMAT_XRGB8888, entry.drm_format_modifier));
                }
            }
        }
        caps
    }

    /// Imports a DMA-BUF backed `VkImage` with full `vkGetMemoryFdPropertiesKHR`
    /// memory-type intersection and `VkMemoryDedicatedRequirements` handling.
    /// Ownership stays in the backend until `release_dmabuf_image` or `Drop`.
    pub fn import_dmabuf_image(
        &self,
        request: DmabufImportRequest,
    ) -> Result<DmabufImageHandle, &'static str> {
        use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};

        const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
        const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
        const MAX_DIM: u32 = 16_384;

        if request.width == 0
            || request.height == 0
            || request.stride == 0
            || request.width > MAX_DIM
            || request.height > MAX_DIM
        {
            return Err("invalid dmabuf dimensions or stride");
        }
        if request.modifier == DRM_FORMAT_MOD_INVALID {
            return Err("invalid DRM format modifier");
        }
        let min_stride = request.width.checked_mul(4).ok_or("dmabuf row stride overflow")?;
        if request.stride < min_stride {
            return Err("dmabuf stride smaller than width*4");
        }
        let plane_size = u64::from(request.stride)
            .checked_mul(u64::from(request.height))
            .ok_or("dmabuf plane byte size overflow")?;
        u64::from(request.offset)
            .checked_add(plane_size)
            .ok_or("dmabuf plane offset+size overflow")?;

        let vk_format = match request.drm_fourcc {
            DRM_FORMAT_ARGB8888 | DRM_FORMAT_XRGB8888 => vk::Format::B8G8R8A8_UNORM,
            _ => return Err("unsupported dmabuf DRM format"),
        };

        let mut inner = self.inner.lock();
        Self::reap_quarantined_dmabuf_locked(&mut inner);
        if !inner.dmabuf_import_enabled {
            return Err("vulkan device does not have DMA-BUF extensions enabled");
        }
        if inner.imported_dmabuf_images.len() >= MAX_IMPORTED_DMABUF_IMAGES {
            return Err("imported dmabuf image limit exceeded");
        }
        let (Some(instance), Some(device)) = (inner.instance.clone(), inner.device.clone()) else {
            return Err("vulkan backend not initialized");
        };

        // Intersect FD-compatible memory types before creating VkImage/VkDeviceMemory.
        let ext_mem_fd = ash::extensions::khr::ExternalMemoryFd::new(&instance, &device);
        let fd_props = unsafe {
            ext_mem_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                request.fd.as_raw_fd(),
            )
        }
        .map_err(|_| "fd is not importable as DMA-BUF Vulkan memory")?;
        if fd_props.memory_type_bits == 0 {
            return Err("fd is not importable as DMA-BUF Vulkan memory");
        }

        let plane_layout = [vk::SubresourceLayout {
            offset: u64::from(request.offset),
            size: plane_size,
            row_pitch: u64::from(request.stride),
            array_pitch: 0,
            depth_pitch: 0,
        }];
        let mut modifier_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::builder()
            .drm_format_modifier(request.modifier)
            .plane_layouts(&plane_layout);
        let mut external_info = vk::ExternalMemoryImageCreateInfo::builder()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let image_info = vk::ImageCreateInfo::builder()
            .push_next(&mut modifier_info)
            .push_next(&mut external_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk_format)
            .extent(vk::Extent3D { width: request.width, height: request.height, depth: 1 })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let image = unsafe { device.create_image(&image_info, None) }
            .map_err(|_| "failed to create dmabuf VkImage")?;

        let mut dedicated_reqs = vk::MemoryDedicatedRequirements::default();
        let mut mem_reqs2 = vk::MemoryRequirements2::builder().push_next(&mut dedicated_reqs);
        let reqs_info = vk::ImageMemoryRequirementsInfo2::builder().image(image);
        unsafe { device.get_image_memory_requirements2(&reqs_info, &mut mem_reqs2) };
        let mem_reqs = mem_reqs2.memory_requirements;
        let use_dedicated = dedicated_reqs.requires_dedicated_allocation == vk::TRUE
            || dedicated_reqs.prefers_dedicated_allocation == vk::TRUE;

        let common_bits = mem_reqs.memory_type_bits & fd_props.memory_type_bits;
        let mem_props =
            unsafe { instance.get_physical_device_memory_properties(inner.physical_device) };
        let Some(memory_type_index) =
            (0..mem_props.memory_type_count).find(|&idx| (common_bits & (1u32 << idx)) != 0)
        else {
            unsafe { device.destroy_image(image, None) };
            return Err("no compatible intersected memory type for dmabuf fd and VkImage");
        };

        let next_allocation = inner
            .metrics
            .current_gpu_allocation_bytes
            .checked_add(mem_reqs.size)
            .ok_or_else(|| {
                unsafe { device.destroy_image(image, None) };
                "gpu allocation accounting overflow"
            })?;
        if next_allocation > MAX_TOTAL_GPU_ALLOCATION_BYTES {
            unsafe { device.destroy_image(image, None) };
            return Err("gpu allocation budget exceeded for dmabuf import");
        }

        let raw_fd = request.fd.into_raw_fd();
        let mut import_fd = vk::ImportMemoryFdInfoKHR::builder()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let mut dedicated_alloc = vk::MemoryDedicatedAllocateInfo::builder().image(image);
        let mut alloc_info = vk::MemoryAllocateInfo::builder()
            .push_next(&mut import_fd)
            .allocation_size(mem_reqs.size)
            .memory_type_index(memory_type_index);
        if use_dedicated {
            alloc_info = alloc_info.push_next(&mut dedicated_alloc);
        }

        let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(_) => {
                // On failed vkAllocateMemory import, caller retains fd ownership.
                unsafe {
                    drop(std::os::unix::io::OwnedFd::from_raw_fd(raw_fd));
                    device.destroy_image(image, None);
                }
                return Err("failed to import dmabuf fd into Vulkan memory");
            }
        };

        if unsafe { device.bind_image_memory(image, memory, 0) }.is_err() {
            unsafe {
                device.destroy_image(image, None);
                device.free_memory(memory, None);
            }
            return Err("failed to bind imported dmabuf memory to VkImage");
        }

        let id = inner.next_dmabuf_image_id;
        inner.next_dmabuf_image_id = inner.next_dmabuf_image_id.saturating_add(1);
        inner.imported_dmabuf_images.insert(
            id,
            ImportedDmabufRecord {
                image,
                memory,
                memory_size: mem_reqs.size,
                width: request.width,
                height: request.height,
                current_layout: vk::ImageLayout::GENERAL,
                external_ownership_acquired: false,
                in_flight_fence: vk::Fence::null(),
            },
        );
        inner.metrics.current_gpu_allocation_bytes = next_allocation;
        inner.metrics.peak_gpu_allocation_bytes =
            inner.metrics.peak_gpu_allocation_bytes.max(next_allocation);

        Ok(DmabufImageHandle {
            backend_instance_id: inner.backend_instance_id,
            generation: inner.dmabuf_generation,
            id,
            summary: DmabufImportSummary {
                width: request.width,
                height: request.height,
                drm_fourcc: request.drm_fourcc,
                modifier: request.modifier,
                memory_size: mem_reqs.size,
                memory_type_index,
                dedicated_allocation: use_dedicated,
                fd_memory_type_bits: fd_props.memory_type_bits,
                image_memory_type_bits: mem_reqs.memory_type_bits,
            },
        })
    }

    /// Copies pixels from an imported DMA-BUF `VkImage` into host-visible memory
    /// using an image-scoped command buffer and fence.
    pub fn readback_dmabuf_image_rgba(
        &self,
        handle: &DmabufImageHandle,
    ) -> Result<Vec<u32>, &'static str> {
        let mut inner = self.inner.lock();
        Self::reap_quarantined_dmabuf_locked(&mut inner);
        if handle.backend_instance_id != inner.backend_instance_id
            || handle.generation != inner.dmabuf_generation
        {
            return Err("dmabuf image handle backend identity or generation mismatch");
        }
        let (Some(instance), Some(device)) = (inner.instance.clone(), inner.device.clone()) else {
            return Err("vulkan backend not initialized");
        };
        let command_pool = inner.command_pool;
        let compute_queue = inner.compute_queue;
        let compute_queue_family_index = inner.compute_queue_family_index;
        let physical_device = inner.physical_device;
        if command_pool == vk::CommandPool::null() || compute_queue == vk::Queue::null() {
            return Err("vulkan compute queue or command pool unavailable");
        }
        let Some(record) = inner.imported_dmabuf_images.get(&handle.id) else {
            return Err("unknown or already released dmabuf image handle");
        };
        let (image, width, height, old_layout, external_acquired, existing_fence) = (
            record.image,
            record.width,
            record.height,
            record.current_layout,
            record.external_ownership_acquired,
            record.in_flight_fence,
        );
        if existing_fence != vk::Fence::null() {
            let waited =
                unsafe { device.wait_for_fences(&[existing_fence], true, DMABUF_FENCE_TIMEOUT_NS) };
            if waited.is_err() {
                return Err("previous dmabuf image fence timed out; preserving resources");
            }
            unsafe { device.destroy_fence(existing_fence, None) };
            if let Some(rec) = inner.imported_dmabuf_images.get_mut(&handle.id) {
                rec.in_flight_fence = vk::Fence::null();
            }
        }

        let byte_len = u64::from(width)
            .checked_mul(u64::from(height))
            .and_then(|px| px.checked_mul(4))
            .ok_or("dmabuf readback size overflow")?;
        if byte_len > MAX_GPU_PAYLOAD_BYTES as u64 {
            return Err("dmabuf readback exceeds GPU payload limit");
        }

        let buffer_info = vk::BufferCreateInfo::builder()
            .size(byte_len)
            .usage(vk::BufferUsageFlags::TRANSFER_DST)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let staging_buf = unsafe { device.create_buffer(&buffer_info, None) }
            .map_err(|_| "failed to create readback staging buffer")?;
        let mem_reqs = unsafe { device.get_buffer_memory_requirements(staging_buf) };
        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical_device) };
        let required_flags =
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let Some(mem_type_idx) = (0..mem_props.memory_type_count).find(|&idx| {
            (mem_reqs.memory_type_bits & (1u32 << idx)) != 0
                && mem_props.memory_types[idx as usize]
                    .property_flags
                    .contains(required_flags)
        }) else {
            unsafe { device.destroy_buffer(staging_buf, None) };
            return Err("no host-visible coherent memory type for dmabuf readback");
        };
        let alloc_info = vk::MemoryAllocateInfo::builder()
            .allocation_size(mem_reqs.size)
            .memory_type_index(mem_type_idx);
        let next_staging_alloc = inner
            .metrics
            .current_gpu_allocation_bytes
            .checked_add(mem_reqs.size)
            .ok_or_else(|| {
                unsafe { device.destroy_buffer(staging_buf, None) };
                "gpu allocation accounting overflow for dmabuf readback"
            })?;
        if next_staging_alloc > MAX_TOTAL_GPU_ALLOCATION_BYTES {
            unsafe { device.destroy_buffer(staging_buf, None) };
            return Err("gpu allocation budget exceeded for dmabuf readback staging");
        }
        let staging_mem = match unsafe { device.allocate_memory(&alloc_info, None) } {
            Ok(mem) => mem,
            Err(_) => {
                unsafe { device.destroy_buffer(staging_buf, None) };
                return Err("failed to allocate dmabuf readback memory");
            }
        };
        inner.metrics.current_gpu_allocation_bytes = next_staging_alloc;
        inner.metrics.peak_gpu_allocation_bytes =
            inner.metrics.peak_gpu_allocation_bytes.max(next_staging_alloc);
        if unsafe { device.bind_buffer_memory(staging_buf, staging_mem, 0) }.is_err() {
            inner.metrics.current_gpu_allocation_bytes =
                inner.metrics.current_gpu_allocation_bytes.saturating_sub(mem_reqs.size);
            unsafe {
                device.destroy_buffer(staging_buf, None);
                device.free_memory(staging_mem, None);
            }
            return Err("failed to bind dmabuf readback buffer memory");
        }

        let cmd_alloc = vk::CommandBufferAllocateInfo::builder()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cmd_buf = match unsafe { device.allocate_command_buffers(&cmd_alloc) } {
            Ok(bufs) => bufs[0],
            Err(_) => {
                inner.metrics.current_gpu_allocation_bytes =
                    inner.metrics.current_gpu_allocation_bytes.saturating_sub(mem_reqs.size);
                unsafe {
                    device.destroy_buffer(staging_buf, None);
                    device.free_memory(staging_mem, None);
                }
                return Err("failed to allocate dmabuf readback command buffer");
            }
        };
        let fence = match unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) } {
            Ok(f) => f,
            Err(_) => {
                inner.metrics.current_gpu_allocation_bytes =
                    inner.metrics.current_gpu_allocation_bytes.saturating_sub(mem_reqs.size);
                unsafe {
                    device.free_command_buffers(command_pool, &[cmd_buf]);
                    device.destroy_buffer(staging_buf, None);
                    device.free_memory(staging_mem, None);
                }
                return Err("failed to create dmabuf readback fence");
            }
        };

        let begin_info = vk::CommandBufferBeginInfo::builder()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        let mut submitted = false;
        let record_res = (|| -> Result<(), vk::Result> {
            unsafe {
                device.begin_command_buffer(cmd_buf, &begin_info)?;
                let (src_qfi, dst_qfi, src_access) = if !external_acquired {
                    // First readback acquires queue-family ownership from the external producer.
                    // Per Vulkan QFOT rules, srcAccessMask is ignored on the acquire side.
                    (
                        vk::QUEUE_FAMILY_EXTERNAL,
                        compute_queue_family_index,
                        vk::AccessFlags::empty(),
                    )
                } else {
                    (
                        vk::QUEUE_FAMILY_IGNORED,
                        vk::QUEUE_FAMILY_IGNORED,
                        vk::AccessFlags::TRANSFER_READ,
                    )
                };
                let barrier = vk::ImageMemoryBarrier::builder()
                    .old_layout(old_layout)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(src_qfi)
                    .dst_queue_family_index(dst_qfi)
                    .image(image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_access_mask(src_access)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ);
                device.cmd_pipeline_barrier(
                    cmd_buf,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier.build()],
                );
                let copy_region = vk::BufferImageCopy::builder()
                    .buffer_offset(0)
                    .buffer_row_length(0)
                    .buffer_image_height(0)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                    .image_extent(vk::Extent3D { width, height, depth: 1 });
                device.cmd_copy_image_to_buffer(
                    cmd_buf,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    staging_buf,
                    &[copy_region.build()],
                );
                device.end_command_buffer(cmd_buf)?;
                let cmd_bufs = [cmd_buf];
                let submit = vk::SubmitInfo::builder().command_buffers(&cmd_bufs);
                device.queue_submit(compute_queue, &[submit.build()], fence)?;
                submitted = true;
                device.wait_for_fences(&[fence], true, DMABUF_FENCE_TIMEOUT_NS)?;
            }
            Ok(())
        })();

        // If submission succeeded but waiting failed/timed out (including DEVICE_LOST),
        // move the referenced imported image out of `imported_dmabuf_images` into
        // `QuarantinedDmabufReadback` so `release_dmabuf_image` / `HandleGuard` cannot
        // free it while in flight. `fence` is owned solely by `QuarantinedDmabufReadback`.
        if submitted && record_res.is_err() {
            inner.metrics.timed_out_submissions =
                inner.metrics.timed_out_submissions.saturating_add(1);
            let image_record = inner.imported_dmabuf_images.remove(&handle.id);
            if let Some(ref rec) = image_record {
                // `self.inner` was held continuously since `existing_fence` was waited on,
                // destroyed, and cleared to null above, so `fence` is the sole owner here.
                debug_assert_eq!(rec.in_flight_fence, vk::Fence::null());
            }
            inner.quarantined_dmabuf_readbacks.push(QuarantinedDmabufReadback {
                fence,
                command_buffer: cmd_buf,
                staging_buffer: staging_buf,
                staging_memory: staging_mem,
                staging_size: mem_reqs.size,
                image_record,
            });
            return Err(
                "dmabuf readback fence timed out or failed; image and staging resources quarantined",
            );
        }

        let pixels = if record_res.is_ok() {
            let mut out = vec![0u32; (byte_len / 4) as usize];
            let mapped = unsafe {
                device.map_memory(staging_mem, 0, byte_len, vk::MemoryMapFlags::empty())
            };
            let copy_ok = if let Ok(ptr) = mapped {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        ptr as *const u8,
                        out.as_mut_ptr() as *mut u8,
                        byte_len as usize,
                    );
                    device.unmap_memory(staging_mem);
                }
                true
            } else {
                false
            };
            if copy_ok { Some(out) } else { None }
        } else {
            None
        };

        inner.metrics.current_gpu_allocation_bytes =
            inner.metrics.current_gpu_allocation_bytes.saturating_sub(mem_reqs.size);
        unsafe {
            device.destroy_fence(fence, None);
            device.free_command_buffers(command_pool, &[cmd_buf]);
            device.destroy_buffer(staging_buf, None);
            device.free_memory(staging_mem, None);
        }

        if record_res.is_ok() {
            if let Some(rec) = inner.imported_dmabuf_images.get_mut(&handle.id) {
                rec.current_layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
                rec.external_ownership_acquired = true;
            }
            pixels.ok_or("failed to map dmabuf readback staging memory")
        } else {
            Err("failed to execute GPU dmabuf readback command")
        }
    }

    /// Releases queue-family ownership of an imported DMA-BUF image back to
    /// `VK_QUEUE_FAMILY_EXTERNAL` (`TRANSFER_SRC_OPTIMAL -> GENERAL`) so an
    /// external producer can safely reuse the buffer.
    ///
    /// Idempotent when ownership is already external. If waiting on the release
    /// fence times out or fails (including `DEVICE_LOST`), the image, command
    /// buffer, and fence are quarantined together until safe reclamation.
    pub fn release_dmabuf_to_external(&self, handle: &DmabufImageHandle) -> Result<(), &'static str> {
        let mut inner = self.inner.lock();
        Self::reap_quarantined_dmabuf_locked(&mut inner);
        if handle.backend_instance_id != inner.backend_instance_id
            || handle.generation != inner.dmabuf_generation
        {
            return Err("dmabuf image handle backend identity or generation mismatch");
        }
        let Some(device) = inner.device.clone() else {
            return Err("vulkan backend not initialized");
        };
        let command_pool = inner.command_pool;
        let compute_queue = inner.compute_queue;
        let compute_queue_family_index = inner.compute_queue_family_index;
        if command_pool == vk::CommandPool::null() || compute_queue == vk::Queue::null() {
            return Err("vulkan compute queue or command pool unavailable");
        }
        let Some(record) = inner.imported_dmabuf_images.get(&handle.id) else {
            return Err("unknown or already released dmabuf image handle");
        };
        let (image, old_layout, external_acquired, existing_fence) = (
            record.image,
            record.current_layout,
            record.external_ownership_acquired,
            record.in_flight_fence,
        );
        if existing_fence != vk::Fence::null() {
            let waited =
                unsafe { device.wait_for_fences(&[existing_fence], true, DMABUF_FENCE_TIMEOUT_NS) };
            if waited.is_err() {
                return Err("previous dmabuf image fence timed out; preserving resources");
            }
            unsafe { device.destroy_fence(existing_fence, None) };
            if let Some(rec) = inner.imported_dmabuf_images.get_mut(&handle.id) {
                rec.in_flight_fence = vk::Fence::null();
            }
        }
        if !external_acquired {
            return Ok(());
        }

        let cmd_alloc = vk::CommandBufferAllocateInfo::builder()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cmd_buf = match unsafe { device.allocate_command_buffers(&cmd_alloc) } {
            Ok(bufs) => bufs[0],
            Err(_) => return Err("failed to allocate dmabuf release command buffer"),
        };
        let fence = match unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) } {
            Ok(f) => f,
            Err(_) => {
                unsafe {
                    device.free_command_buffers(command_pool, &[cmd_buf]);
                }
                return Err("failed to create dmabuf release fence");
            }
        };

        let begin_info = vk::CommandBufferBeginInfo::builder()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        let mut submitted = false;
        let record_res = (|| -> Result<(), vk::Result> {
            unsafe {
                device.begin_command_buffer(cmd_buf, &begin_info)?;
                // Per Vulkan QFOT rules, dstAccessMask is ignored on the release side.
                // Readback only performed TRANSFER_READ, so no writes need making available.
                let barrier = vk::ImageMemoryBarrier::builder()
                    .old_layout(old_layout)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(compute_queue_family_index)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                    .image(image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::empty());
                device.cmd_pipeline_barrier(
                    cmd_buf,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier.build()],
                );
                device.end_command_buffer(cmd_buf)?;
                let cmd_bufs = [cmd_buf];
                let submit = vk::SubmitInfo::builder().command_buffers(&cmd_bufs);
                device.queue_submit(compute_queue, &[submit.build()], fence)?;
                submitted = true;
                device.wait_for_fences(&[fence], true, DMABUF_FENCE_TIMEOUT_NS)?;
            }
            Ok(())
        })();

        if submitted && record_res.is_err() {
            inner.metrics.timed_out_submissions =
                inner.metrics.timed_out_submissions.saturating_add(1);
            let image_record = inner.imported_dmabuf_images.remove(&handle.id);
            if let Some(ref rec) = image_record {
                debug_assert_eq!(rec.in_flight_fence, vk::Fence::null());
            }
            inner.quarantined_dmabuf_readbacks.push(QuarantinedDmabufReadback {
                fence,
                command_buffer: cmd_buf,
                staging_buffer: vk::Buffer::null(),
                staging_memory: vk::DeviceMemory::null(),
                staging_size: 0,
                image_record,
            });
            return Err("dmabuf external release fence timed out or failed; resources quarantined");
        }

        unsafe {
            device.destroy_fence(fence, None);
            device.free_command_buffers(command_pool, &[cmd_buf]);
        }
        if record_res.is_ok() {
            if let Some(rec) = inner.imported_dmabuf_images.get_mut(&handle.id) {
                rec.current_layout = vk::ImageLayout::GENERAL;
                rec.external_ownership_acquired = false;
            }
            Ok(())
        } else {
            Err("failed to execute GPU dmabuf external release barrier")
        }
    }

    /// Synchronizes image-scoped fence work and releases a persistently imported DMA-BUF image once.
    pub fn release_dmabuf_image(&self, handle: DmabufImageHandle) -> Result<(), &'static str> {
        let mut inner = self.inner.lock();
        Self::reap_quarantined_dmabuf_locked(&mut inner);
        if handle.backend_instance_id != inner.backend_instance_id
            || handle.generation != inner.dmabuf_generation
        {
            return Err("dmabuf image handle backend identity or generation mismatch");
        }
        let Some(record) = inner.imported_dmabuf_images.remove(&handle.id) else {
            return Err("unknown or already released dmabuf image handle");
        };
        if let Some(device) = inner.device.clone() {
            if record.in_flight_fence != vk::Fence::null() {
                let waited = unsafe {
                    device.wait_for_fences(&[record.in_flight_fence], true, DMABUF_FENCE_TIMEOUT_NS)
                };
                if waited.is_err() {
                    inner.metrics.timed_out_submissions =
                        inner.metrics.timed_out_submissions.saturating_add(1);
                    inner.quarantined_dmabuf_images.push(record);
                    return Err("dmabuf image fence timed out on release; image quarantined");
                }
                unsafe { device.destroy_fence(record.in_flight_fence, None) };
            }
            inner.metrics.current_gpu_allocation_bytes =
                inner.metrics.current_gpu_allocation_bytes.saturating_sub(record.memory_size);
            unsafe {
                device.destroy_image(record.image, None);
                device.free_memory(record.memory, None);
            }
        } else {
            inner.metrics.current_gpu_allocation_bytes =
                inner.metrics.current_gpu_allocation_bytes.saturating_sub(record.memory_size);
        }
        Ok(())
    }

    pub fn imported_dmabuf_count(&self) -> usize {
        self.inner.lock().imported_dmabuf_images.len()
    }

    /// Returns `true` if `handle` still refers to an active (non-released,
    /// non-quarantined) imported DMA-BUF image on this backend instance/generation.
    pub fn is_dmabuf_image_active(&self, handle: &DmabufImageHandle) -> bool {
        let inner = self.inner.lock();
        handle.backend_instance_id == inner.backend_instance_id
            && handle.generation == inner.dmabuf_generation
            && inner.imported_dmabuf_images.contains_key(&handle.id)
    }

    /// Returns `(quarantined_images, quarantined_readbacks)`.
    pub fn quarantined_dmabuf_count(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        (inner.quarantined_dmabuf_images.len(), inner.quarantined_dmabuf_readbacks.len())
    }

    /// Non-blockingly polls quarantined DMA-BUF images and readbacks, reclaiming
    /// only those whose fences have signaled (`Ok(true)`) or are null.
    /// Any fence error (including `DEVICE_LOST`) keeps the resource quarantined.
    pub fn reap_quarantined_dmabuf(&self) -> usize {
        let mut inner = self.inner.lock();
        Self::reap_quarantined_dmabuf_locked(&mut inner)
    }

    fn reap_quarantined_dmabuf_locked(inner: &mut VulkanBackendInner) -> usize {
        if inner.quarantined_dmabuf_images.is_empty()
            && inner.quarantined_dmabuf_readbacks.is_empty()
        {
            return 0;
        }
        let Some(device) = inner.device.clone() else {
            return 0;
        };
        let command_pool = inner.command_pool;
        let mut reclaimed = 0usize;

        let images = std::mem::take(&mut inner.quarantined_dmabuf_images);
        let mut remaining_images = Vec::with_capacity(images.len());
        for record in images {
            let signaled = record.in_flight_fence == vk::Fence::null()
                || matches!(unsafe { device.get_fence_status(record.in_flight_fence) }, Ok(true));
            if signaled {
                let freed = Self::destroy_imported_dmabuf_record(&device, record);
                inner.metrics.current_gpu_allocation_bytes =
                    inner.metrics.current_gpu_allocation_bytes.saturating_sub(freed);
                reclaimed = reclaimed.saturating_add(1);
            } else {
                remaining_images.push(record);
            }
        }
        inner.quarantined_dmabuf_images = remaining_images;

        let readbacks = std::mem::take(&mut inner.quarantined_dmabuf_readbacks);
        let mut remaining_readbacks = Vec::with_capacity(readbacks.len());
        for rb in readbacks {
            let signaled = rb.fence == vk::Fence::null()
                || matches!(unsafe { device.get_fence_status(rb.fence) }, Ok(true));
            if signaled {
                let freed = Self::destroy_quarantined_readback(&device, command_pool, rb);
                inner.metrics.current_gpu_allocation_bytes =
                    inner.metrics.current_gpu_allocation_bytes.saturating_sub(freed);
                reclaimed = reclaimed.saturating_add(1);
            } else {
                remaining_readbacks.push(rb);
            }
        }
        inner.quarantined_dmabuf_readbacks = remaining_readbacks;
        reclaimed
    }

    fn destroy_imported_dmabuf_record(device: &Device, record: ImportedDmabufRecord) -> u64 {
        unsafe {
            if record.in_flight_fence != vk::Fence::null() {
                device.destroy_fence(record.in_flight_fence, None);
            }
            if record.image != vk::Image::null() {
                device.destroy_image(record.image, None);
            }
            if record.memory != vk::DeviceMemory::null() {
                device.free_memory(record.memory, None);
            }
        }
        record.memory_size
    }

    fn destroy_quarantined_readback(
        device: &Device,
        command_pool: vk::CommandPool,
        rb: QuarantinedDmabufReadback,
    ) -> u64 {
        let mut freed = rb.staging_size;
        unsafe {
            if rb.fence != vk::Fence::null() {
                device.destroy_fence(rb.fence, None);
            }
            if command_pool != vk::CommandPool::null()
                && rb.command_buffer != vk::CommandBuffer::null()
            {
                device.free_command_buffers(command_pool, &[rb.command_buffer]);
            }
            if rb.staging_buffer != vk::Buffer::null() {
                device.destroy_buffer(rb.staging_buffer, None);
            }
            if rb.staging_memory != vk::DeviceMemory::null() {
                device.free_memory(rb.staging_memory, None);
            }
        }
        if let Some(image_record) = rb.image_record {
            freed = freed.saturating_add(Self::destroy_imported_dmabuf_record(device, image_record));
        }
        freed
    }

    pub fn validate_and_import_dmabuf(
        &self,
        request: DmabufImportRequest,
    ) -> Result<DmabufImportSummary, &'static str> {
        let handle = self.import_dmabuf_image(request)?;
        let summary = handle.summary.clone();
        self.release_dmabuf_image(handle)?;
        Ok(summary)
    }

    pub fn initialize(&self) -> VulkanBackendCapabilities {
        let mut inner = self.inner.lock();
        match inner.state {
            VulkanBackendState::Ready
            | VulkanBackendState::Disabled
            | VulkanBackendState::Faulted => return inner.capabilities.clone(),
            VulkanBackendState::Uninitialized => {}
        }

        if !self.config.enable_vulkan {
            inner.state = VulkanBackendState::Disabled;
            return inner.capabilities.clone();
        }

        match self.try_init(&mut inner) {
            Ok(capabilities) => {
                inner.capabilities = capabilities;
                inner.state = VulkanBackendState::Ready;
                log::info!(
                    "vulkan-backend: initialized on device={}",
                    inner.capabilities.device_name
                );
            }
            Err(error) => {
                mark_faulted(&mut inner);
                eprintln!("vulkan-backend: initialization failed: {error:?}");
                log::error!("vulkan-backend: initialization failed: {:?}", error);
            }
        }

        inner.capabilities.clone()
    }

    pub fn state(&self) -> VulkanBackendState {
        self.inner.lock().state
    }

    pub fn metrics(&self) -> VulkanBackendMetrics {
        let mut inner = self.inner.lock();
        reap_quarantined(&mut inner);
        metrics_snapshot(&inner)
    }

    fn try_init(
        &self,
        inner: &mut VulkanBackendInner,
    ) -> Result<VulkanBackendCapabilities, Box<dyn std::error::Error>> {
        let entry = unsafe { Entry::load()? };
        let mut pending = VulkanInitGuard::new(entry);
        let app_name = CString::new("Waybroker")?;
        let engine_name = CString::new("TUFF-Xwin")?;

        let app_info = vk::ApplicationInfo::builder()
            .application_name(&app_name)
            .engine_name(&engine_name)
            .api_version(vk::API_VERSION_1_1);
        let create_info = vk::InstanceCreateInfo::builder().application_info(&app_info);

        let instance = unsafe {
            pending
                .entry
                .as_ref()
                .expect("entry retained during initialization")
                .create_instance(&create_info, None)?
        };
        pending.instance = Some(instance);
        let instance = pending.instance.as_ref().expect("instance retained during initialization");

        let physical_devices = unsafe { instance.enumerate_physical_devices()? };
        let (physical_device, queue_family_index, queue_flags) = physical_devices
            .iter()
            .find_map(|&physical_device| {
                let properties = unsafe {
                    instance.get_physical_device_queue_family_properties(physical_device)
                };
                properties.iter().enumerate().find_map(|(index, queue)| {
                    queue.queue_flags.contains(vk::QueueFlags::COMPUTE).then_some((
                        physical_device,
                        index as u32,
                        queue.queue_flags,
                    ))
                })
            })
            .ok_or("No compute-capable GPU found")?;

        let device_properties = unsafe { instance.get_physical_device_properties(physical_device) };
        let device_name = unsafe {
            CStr::from_ptr(device_properties.device_name.as_ptr()).to_string_lossy().into_owned()
        };

        let priorities = [1.0f32];
        let queue_info = [vk::DeviceQueueCreateInfo::builder()
            .queue_family_index(queue_family_index)
            .queue_priorities(&priorities)
            .build()];

        // Dynamically enable DMA-BUF extensions only when the physical device advertises them.
        // Never assume fixed hardware or fail device creation on devices without DMA-BUF support.
        let mut has_ext_mem_fd = false;
        let mut has_ext_dmabuf = false;
        let mut has_ext_modifier = false;
        let mut has_ext_fmt_list = false;
        if let Ok(available_exts) =
            unsafe { instance.enumerate_device_extension_properties(physical_device) }
        {
            for ext in available_exts {
                let name = unsafe { CStr::from_ptr(ext.extension_name.as_ptr()) }.to_string_lossy();
                match name.as_ref() {
                    "VK_KHR_external_memory_fd" => has_ext_mem_fd = true,
                    "VK_EXT_external_memory_dma_buf" => has_ext_dmabuf = true,
                    "VK_EXT_image_drm_format_modifier" => has_ext_modifier = true,
                    "VK_KHR_image_format_list" => has_ext_fmt_list = true,
                    _ => {}
                }
            }
        }
        let dmabuf_import_enabled = has_ext_mem_fd && has_ext_dmabuf && has_ext_modifier;
        let mut enabled_ext_names: Vec<*const std::os::raw::c_char> = Vec::new();
        if dmabuf_import_enabled {
            enabled_ext_names.push(ash::extensions::khr::ExternalMemoryFd::name().as_ptr());
            enabled_ext_names.push(c"VK_EXT_external_memory_dma_buf".as_ptr());
            enabled_ext_names.push(c"VK_EXT_image_drm_format_modifier".as_ptr());
            if has_ext_fmt_list {
                enabled_ext_names.push(c"VK_KHR_image_format_list".as_ptr());
            }
        }
        let device_create_info = vk::DeviceCreateInfo::builder()
            .queue_create_infos(&queue_info)
            .enabled_extension_names(&enabled_ext_names);
        let device = unsafe { instance.create_device(physical_device, &device_create_info, None)? };
        pending.device = Some(device);
        let device = pending.device.as_ref().expect("device retained during initialization");
        let compute_queue = unsafe { device.get_device_queue(queue_family_index, 0) };

        let descriptor_bindings = [vk::DescriptorSetLayoutBinding::builder()
            .binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)
            .build()];
        let descriptor_layout_info =
            vk::DescriptorSetLayoutCreateInfo::builder().bindings(&descriptor_bindings);
        pending.descriptor_set_layout =
            unsafe { device.create_descriptor_set_layout(&descriptor_layout_info, None)? };

        let layouts = [pending.descriptor_set_layout];
        let pipeline_layout_info = vk::PipelineLayoutCreateInfo::builder().set_layouts(&layouts);
        pending.pipeline_layout =
            unsafe { device.create_pipeline_layout(&pipeline_layout_info, None)? };

        let shader_code = ash::util::read_spv(&mut Cursor::new(COMPUTE_SHADER_BYTES))?;
        let shader_module_info = vk::ShaderModuleCreateInfo::builder().code(&shader_code);
        pending.shader_module = unsafe { device.create_shader_module(&shader_module_info, None)? };

        let main_cstr = CString::new("main")?;
        let shader_stage = vk::PipelineShaderStageCreateInfo::builder()
            .stage(vk::ShaderStageFlags::COMPUTE)
            .module(pending.shader_module)
            .name(&main_cstr);
        let pipeline_info = vk::ComputePipelineCreateInfo::builder()
            .stage(shader_stage.build())
            .layout(pending.pipeline_layout);
        let compute_pipelines = unsafe {
            device.create_compute_pipelines(
                vk::PipelineCache::null(),
                &[pipeline_info.build()],
                None,
            )
        }
        .map_err(|(pipelines, error)| {
            for pipeline in pipelines {
                unsafe { device.destroy_pipeline(pipeline, None) };
            }
            error
        })?;
        pending.compute_pipeline =
            *compute_pipelines.first().ok_or("Vulkan returned no compute pipeline")?;

        unsafe {
            device.destroy_shader_module(pending.shader_module, None);
        }
        pending.shader_module = vk::ShaderModule::null();

        let command_pool_info = vk::CommandPoolCreateInfo::builder()
            .queue_family_index(queue_family_index)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        pending.command_pool = unsafe { device.create_command_pool(&command_pool_info, None)? };

        let capabilities = VulkanBackendCapabilities {
            compute_available: true,
            transfer_available: queue_flags.contains(vk::QueueFlags::TRANSFER)
                || queue_flags.contains(vk::QueueFlags::COMPUTE),
            dmabuf_import_enabled,
            driver_name: "vulkan-ash-v1".to_string(),
            device_name,
        };
        inner.dmabuf_import_enabled = dmabuf_import_enabled;
        inner.compute_queue_family_index = queue_family_index;
        pending.commit(inner, physical_device, compute_queue);
        Ok(capabilities)
    }

    pub fn submit_batch(&self, mut submission: VulkanBatchSubmission) -> VulkanBatchHandle {
        let requires_zeroize = submission.requires_zeroize;
        let host_word_bytes = submission
            .surface_words
            .as_ref()
            .and_then(|words| words.len().checked_mul(std::mem::size_of::<u32>()))
            .unwrap_or(0);

        let handle = {
            let mut inner = self.inner.lock();
            reap_quarantined(&mut inner);
            inner.metrics.total_submissions = inner.metrics.total_submissions.saturating_add(1);

            if let Some(reason) = self.admission_fallback_reason(&inner, &submission) {
                inner.metrics.cpu_fallback_submissions =
                    inner.metrics.cpu_fallback_submissions.saturating_add(1);
                allocate_handle(
                    &mut inner,
                    submission.workload,
                    VulkanExecutionPath::CpuFallback,
                    Some(reason),
                )
            } else {
                let mut handle = allocate_handle(
                    &mut inner,
                    submission.workload,
                    VulkanExecutionPath::Vulkan,
                    None,
                );
                if handle.id == 0 {
                    handle.path = VulkanExecutionPath::CpuFallback;
                    handle.fallback_reason = Some(VulkanFallbackReason::SubmissionRejected);
                    inner.metrics.cpu_fallback_submissions =
                        inner.metrics.cpu_fallback_submissions.saturating_add(1);
                    handle
                } else {
                    let timeout = effective_timeout(submission.timeout, self.config.submit_timeout);
                    match self.try_submit(&inner, &submission, timeout) {
                        Ok(stored) => {
                            let allocation_size = stored.allocation_size;
                            let key = handle_key(handle);
                            inner.submissions.insert(key, stored);
                            inner.metrics.vulkan_submissions =
                                inner.metrics.vulkan_submissions.saturating_add(1);
                            inner.metrics.current_gpu_allocation_bytes = inner
                                .metrics
                                .current_gpu_allocation_bytes
                                .saturating_add(allocation_size);
                            inner.metrics.peak_gpu_allocation_bytes = inner
                                .metrics
                                .peak_gpu_allocation_bytes
                                .max(inner.metrics.current_gpu_allocation_bytes);
                            handle
                        }
                        Err(error) => {
                            if error.is_device_lost() {
                                mark_faulted(&mut inner);
                            }
                            log::error!("vulkan-backend: submission failed: {}", error);
                            handle.path = VulkanExecutionPath::CpuFallback;
                            handle.fallback_reason = Some(if error.is_device_lost() {
                                VulkanFallbackReason::DriverUnavailable
                            } else {
                                VulkanFallbackReason::SubmissionRejected
                            });
                            inner.metrics.cpu_fallback_submissions =
                                inner.metrics.cpu_fallback_submissions.saturating_add(1);
                            handle
                        }
                    }
                }
            }
        };

        if requires_zeroize {
            zeroize_surface_words(&mut submission.surface_words);
            if host_word_bytes != 0 {
                let mut inner = self.inner.lock();
                inner.metrics.zeroized_host_bytes =
                    inner.metrics.zeroized_host_bytes.saturating_add(host_word_bytes as u64);
            }
        }

        handle
    }

    fn admission_fallback_reason(
        &self,
        inner: &VulkanBackendInner,
        submission: &VulkanBatchSubmission,
    ) -> Option<VulkanFallbackReason> {
        if submission.payload_len == 0 || submission.payload_len > MAX_GPU_PAYLOAD_BYTES {
            return Some(VulkanFallbackReason::SubmissionRejected);
        }

        if let Some(words) = submission.surface_words.as_ref() {
            let Some(word_bytes) = words.len().checked_mul(std::mem::size_of::<u32>()) else {
                return Some(VulkanFallbackReason::SubmissionRejected);
            };
            if words.is_empty()
                || words.len() > MAX_SURFACE_WORDS
                || word_bytes != submission.payload_len
            {
                return Some(VulkanFallbackReason::SubmissionRejected);
            }
        }

        if submission.workload == VulkanWorkloadClass::PacketPreclassification
            && submission.payload_len < self.config.packet_preclassification_min_batch_bytes
        {
            return Some(VulkanFallbackReason::BelowBatchThreshold);
        }
        if !submission.allows_gpu {
            return Some(VulkanFallbackReason::DisabledByPolicy);
        }
        match inner.state {
            VulkanBackendState::Uninitialized => {
                return Some(VulkanFallbackReason::NotInitialized);
            }
            VulkanBackendState::Disabled => {
                return Some(VulkanFallbackReason::DisabledByPolicy);
            }
            VulkanBackendState::Faulted => {
                return Some(VulkanFallbackReason::DriverUnavailable);
            }
            VulkanBackendState::Ready => {}
        }
        if active_gpu_resource_count(inner) >= MAX_PENDING_GPU_SUBMISSIONS {
            return Some(VulkanFallbackReason::SubmissionRejected);
        }
        if !inner.capabilities.compute_available || inner.device.is_none() {
            return Some(VulkanFallbackReason::CapabilityUnavailable);
        }

        // The current shader consumes only explicit u32 metadata. Callers that do not
        // provide such metadata already execute their authoritative CPU/SIMD path, so
        // they remain on that fallback instead of dispatching uninitialized GPU memory.
        if submission.surface_words.is_none() {
            return Some(VulkanFallbackReason::CapabilityUnavailable);
        }

        None
    }

    fn try_submit(
        &self,
        inner: &VulkanBackendInner,
        submission: &VulkanBatchSubmission,
        timeout: Duration,
    ) -> Result<VulkanStoredSubmission, SubmitError> {
        let device = inner.device.as_ref().ok_or(SubmitError::Contract("device missing"))?;
        let words = submission
            .surface_words
            .as_ref()
            .ok_or(SubmitError::Contract("metadata words missing"))?;
        let payload_size = vk::DeviceSize::try_from(submission.payload_len)
            .map_err(|_| SubmitError::Contract("payload length does not fit DeviceSize"))?;
        let mut pending =
            PendingGpuResources::new(device, inner.command_pool, submission.requires_zeroize);

        let buffer_info = vk::BufferCreateInfo::builder()
            .size(payload_size)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        pending.buffer = unsafe { device.create_buffer(&buffer_info, None)? };
        let memory_requirements = unsafe { device.get_buffer_memory_requirements(pending.buffer) };
        if inner
            .metrics
            .current_gpu_allocation_bytes
            .checked_add(memory_requirements.size)
            .is_none_or(|total| total > MAX_TOTAL_GPU_ALLOCATION_BYTES)
        {
            return Err(SubmitError::Contract("aggregate GPU allocation budget exceeded"));
        }

        let instance = inner.instance.as_ref().ok_or(SubmitError::Contract("instance missing"))?;
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(inner.physical_device) };
        let memory_type_index = (0..memory_properties.memory_type_count)
            .find(|&index| {
                (memory_requirements.memory_type_bits & (1 << index)) != 0
                    && memory_properties.memory_types[index as usize].property_flags.contains(
                        vk::MemoryPropertyFlags::HOST_VISIBLE
                            | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
            })
            .ok_or(SubmitError::Contract("no host-visible coherent memory type"))?;
        let allocation_info = vk::MemoryAllocateInfo::builder()
            .allocation_size(memory_requirements.size)
            .memory_type_index(memory_type_index);
        pending.memory = unsafe { device.allocate_memory(&allocation_info, None)? };
        pending.allocation_size = memory_requirements.size;
        unsafe { device.bind_buffer_memory(pending.buffer, pending.memory, 0)? };

        let mapped = unsafe {
            device.map_memory(pending.memory, 0, payload_size, vk::MemoryMapFlags::empty())?
        };
        let bytes = words
            .len()
            .checked_mul(std::mem::size_of::<u32>())
            .ok_or(SubmitError::Contract("metadata byte length overflow"))?;
        unsafe {
            std::ptr::copy_nonoverlapping(words.as_ptr().cast::<u8>(), mapped.cast::<u8>(), bytes);
            device.unmap_memory(pending.memory);
        }

        let command_buffer_info = vk::CommandBufferAllocateInfo::builder()
            .command_pool(inner.command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let command_buffers = unsafe { device.allocate_command_buffers(&command_buffer_info)? };
        pending.command_buffer = *command_buffers
            .first()
            .ok_or(SubmitError::Contract("Vulkan returned no command buffer"))?;

        let begin_info = vk::CommandBufferBeginInfo::builder()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        unsafe {
            device.begin_command_buffer(pending.command_buffer, &begin_info)?;
            device.cmd_bind_pipeline(
                pending.command_buffer,
                vk::PipelineBindPoint::COMPUTE,
                inner.compute_pipeline,
            );
        }

        let descriptor_pool_sizes = [vk::DescriptorPoolSize::builder()
            .ty(vk::DescriptorType::STORAGE_BUFFER)
            .descriptor_count(1)
            .build()];
        let descriptor_pool_info =
            vk::DescriptorPoolCreateInfo::builder().max_sets(1).pool_sizes(&descriptor_pool_sizes);
        pending.descriptor_pool =
            unsafe { device.create_descriptor_pool(&descriptor_pool_info, None)? };
        let layouts = [inner.descriptor_set_layout];
        let descriptor_set_info = vk::DescriptorSetAllocateInfo::builder()
            .descriptor_pool(pending.descriptor_pool)
            .set_layouts(&layouts);
        let descriptor_sets = unsafe { device.allocate_descriptor_sets(&descriptor_set_info)? };
        let descriptor_set = *descriptor_sets
            .first()
            .ok_or(SubmitError::Contract("Vulkan returned no descriptor set"))?;
        let descriptor_buffer_info = [vk::DescriptorBufferInfo::builder()
            .buffer(pending.buffer)
            .offset(0)
            .range(payload_size)
            .build()];
        let descriptor_writes = [vk::WriteDescriptorSet::builder()
            .dst_set(descriptor_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&descriptor_buffer_info)
            .build()];
        unsafe {
            device.update_descriptor_sets(&descriptor_writes, &[]);
            device.cmd_bind_descriptor_sets(
                pending.command_buffer,
                vk::PipelineBindPoint::COMPUTE,
                inner.pipeline_layout,
                0,
                &[descriptor_set],
                &[],
            );
        }

        let element_count = submission.payload_len / std::mem::size_of::<u32>();
        let group_count = element_count
            .checked_add(63)
            .ok_or(SubmitError::Contract("dispatch group count overflow"))?
            / 64;
        let group_count = u32::try_from(group_count)
            .map_err(|_| SubmitError::Contract("dispatch group count exceeds u32"))?;
        unsafe {
            device.cmd_dispatch(pending.command_buffer, group_count, 1, 1);
            device.end_command_buffer(pending.command_buffer)?;
        }

        let fence_info = vk::FenceCreateInfo::builder();
        pending.fence = unsafe { device.create_fence(&fence_info, None)? };
        let command_buffers = [pending.command_buffer];
        let submit_info = [vk::SubmitInfo::builder().command_buffers(&command_buffers).build()];
        unsafe {
            device.queue_submit(inner.compute_queue, &submit_info, pending.fence)?;
        }

        let now = Instant::now();
        let deadline = now.checked_add(timeout).unwrap_or(now);
        Ok(pending.into_stored(submission.workload, deadline))
    }

    pub fn poll_completion(&self, handle: VulkanBatchHandle) -> VulkanPollStatus {
        if handle.path == VulkanExecutionPath::CpuFallback {
            return VulkanPollStatus::Completed;
        }
        let key = handle_key(handle);
        let mut inner = self.inner.lock();
        reap_quarantined(&mut inner);
        if let Some(record) = inner.terminal_results.get(&key) {
            return record.status;
        }

        let Some(submission) = inner.submissions.get(&key) else {
            return VulkanPollStatus::Missing;
        };
        if submission.completed_at.is_some() {
            return VulkanPollStatus::Completed;
        }
        let fence = submission.fence;
        let deadline = submission.deadline;
        let Some(device) = inner.device.clone() else {
            terminalize_submission(
                &mut inner,
                key,
                VulkanPollStatus::Missing,
                VulkanFallbackReason::DriverUnavailable,
                Instant::now(),
            );
            mark_faulted(&mut inner);
            return VulkanPollStatus::Missing;
        };

        let now = Instant::now();
        match unsafe { device.get_fence_status(fence) } {
            Ok(true) => {
                if let Some(submission) = inner.submissions.get_mut(&key) {
                    submission.completed_at = Some(now);
                }
                VulkanPollStatus::Completed
            }
            Ok(false) if now >= deadline => {
                terminalize_submission(
                    &mut inner,
                    key,
                    VulkanPollStatus::TimedOut,
                    VulkanFallbackReason::Timeout,
                    now,
                );
                inner.metrics.timed_out_submissions =
                    inner.metrics.timed_out_submissions.saturating_add(1);
                mark_faulted(&mut inner);
                VulkanPollStatus::TimedOut
            }
            Ok(false) => VulkanPollStatus::Pending,
            Err(error) => {
                log::error!(
                    "vulkan-backend: fence status failed for id={} generation={}: {:?}",
                    handle.id,
                    handle.generation,
                    error
                );
                terminalize_submission(
                    &mut inner,
                    key,
                    VulkanPollStatus::Missing,
                    VulkanFallbackReason::DriverUnavailable,
                    now,
                );
                mark_faulted(&mut inner);
                VulkanPollStatus::Missing
            }
        }
    }

    pub async fn wait_for_completion(&self, handle: VulkanBatchHandle) -> VulkanBatchResult {
        if handle.path == VulkanExecutionPath::CpuFallback {
            return fallback_result(handle, handle.fallback_reason, Instant::now());
        }

        loop {
            match self.poll_completion(handle) {
                VulkanPollStatus::Completed => {
                    let mut inner = self.inner.lock();
                    if let Some(record) = take_terminal_result(&mut inner, handle_key(handle)) {
                        return fallback_result(
                            handle,
                            Some(record.fallback_reason),
                            record.completed_at,
                        );
                    }
                    let key = handle_key(handle);
                    let Some(submission) = inner.submissions.remove(&key) else {
                        return fallback_result(
                            handle,
                            Some(VulkanFallbackReason::SubmissionRejected),
                            Instant::now(),
                        );
                    };
                    let workload = submission.workload;
                    let completed_at = submission.completed_at.unwrap_or_else(Instant::now);
                    match release_gpu_submission(&mut inner, submission) {
                        Ok(()) => {}
                        Err(submission) => {
                            inner.quarantined.insert(key, submission);
                            mark_faulted(&mut inner);
                        }
                    }
                    inner.metrics.completed_vulkan_submissions =
                        inner.metrics.completed_vulkan_submissions.saturating_add(1);
                    return VulkanBatchResult {
                        handle,
                        path: VulkanExecutionPath::Vulkan,
                        workload,
                        fallback_reason: None,
                        completed_at,
                    };
                }
                VulkanPollStatus::TimedOut | VulkanPollStatus::Missing => {
                    let mut inner = self.inner.lock();
                    if let Some(record) = take_terminal_result(&mut inner, handle_key(handle)) {
                        return fallback_result(
                            handle,
                            Some(record.fallback_reason),
                            record.completed_at,
                        );
                    }
                    return fallback_result(
                        handle,
                        Some(VulkanFallbackReason::SubmissionRejected),
                        Instant::now(),
                    );
                }
                VulkanPollStatus::Pending => {
                    sleep(Duration::from_millis(MIN_PENDING_POLL_MS)).await;
                }
            }
        }
    }

    pub fn retire_submission(&self, handle: VulkanBatchHandle) {
        if handle.path == VulkanExecutionPath::CpuFallback {
            return;
        }
        let key = handle_key(handle);
        let mut inner = self.inner.lock();
        reap_quarantined(&mut inner);
        if let Some(submission) = inner.submissions.remove(&key) {
            let signaled = match inner.device.clone() {
                Some(device) => match unsafe { device.get_fence_status(submission.fence) } {
                    Ok(signaled) => signaled,
                    Err(_) => {
                        mark_faulted(&mut inner);
                        false
                    }
                },
                None => {
                    mark_faulted(&mut inner);
                    false
                }
            };
            if signaled {
                if let Err(submission) = release_gpu_submission(&mut inner, submission) {
                    inner.quarantined.insert(key, submission);
                    mark_faulted(&mut inner);
                }
            } else {
                inner.quarantined.insert(key, submission);
            }
        }
        let _ = take_terminal_result(&mut inner, key);
    }

    /// Refines screenshot pixels using the process-wide acceleration policy.
    /// Swaps R and B channels (BGRA <-> RGBA) with exact scalar semantics.
    pub fn refine_screenshot_pixels(&self, pixels: &mut [u32]) {
        #[cfg(target_arch = "x86_64")]
        {
            if global_accel_policy().avx2_available {
                unsafe {
                    self.refine_pixels_avx2(pixels);
                }
                return;
            }
        }
        refine_pixels_portable(pixels);
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn refine_pixels_avx2(&self, pixels: &mut [u32]) {
        let mask = _mm256_setr_epi8(
            2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15, 2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8,
            11, 14, 13, 12, 15,
        );
        for chunk in pixels.chunks_mut(8) {
            if chunk.len() < 8 {
                refine_pixels_portable(chunk);
                break;
            }
            let ptr = chunk.as_mut_ptr().cast::<__m256i>();
            let data = _mm256_loadu_si256(ptr);
            let shuffled = _mm256_shuffle_epi8(data, mask);
            _mm256_storeu_si256(ptr, shuffled);
        }
    }
}

fn zeroize_surface_words(words: &mut Option<Vec<u32>>) {
    if let Some(words) = words.as_mut() {
        words.zeroize();
    }
}

fn refine_pixels_portable(pixels: &mut [u32]) {
    for pixel in pixels {
        let high = (*pixel >> 16) & 0xFF;
        let low = *pixel & 0xFF;
        *pixel = (*pixel & 0xFF00_FF00) | (low << 16) | high;
    }
}

fn effective_timeout(requested: Duration, configured: Duration) -> Duration {
    let hard_max = Duration::from_millis(MAX_TIMEOUT_MS);
    let configured = if configured.is_zero() {
        Duration::from_millis(DEFAULT_TIMEOUT_MS)
    } else {
        configured.min(hard_max)
    };
    if requested.is_zero() {
        configured
    } else {
        requested.min(configured).min(hard_max)
    }
}

fn handle_key(handle: VulkanBatchHandle) -> SubmissionKey {
    SubmissionKey { generation: handle.generation, id: handle.id }
}

fn allocate_handle(
    inner: &mut VulkanBackendInner,
    workload: VulkanWorkloadClass,
    path: VulkanExecutionPath,
    fallback_reason: Option<VulkanFallbackReason>,
) -> VulkanBatchHandle {
    if inner.handle_space_exhausted {
        return VulkanBatchHandle { id: 0, generation: 0, workload, path, fallback_reason };
    }
    let id = inner.next_submission_id;
    let generation = inner.submission_generation;
    if inner.next_submission_id == u64::MAX {
        if inner.submission_generation == u64::MAX {
            inner.handle_space_exhausted = true;
        } else {
            inner.next_submission_id = 1;
            inner.submission_generation += 1;
        }
    } else {
        inner.next_submission_id += 1;
    }
    VulkanBatchHandle { id, generation, workload, path, fallback_reason }
}

fn active_gpu_resource_count(inner: &VulkanBackendInner) -> usize {
    inner.submissions.len().saturating_add(inner.quarantined.len())
}

fn metrics_snapshot(inner: &VulkanBackendInner) -> VulkanBackendMetrics {
    let mut metrics = inner.metrics;
    metrics.pending_gpu_submissions = inner.submissions.len();
    metrics.quarantined_gpu_submissions = inner.quarantined.len();
    metrics
}

fn mark_faulted(inner: &mut VulkanBackendInner) {
    if inner.state != VulkanBackendState::Faulted {
        inner.metrics.driver_faults = inner.metrics.driver_faults.saturating_add(1);
    }
    inner.state = VulkanBackendState::Faulted;
    inner.capabilities.compute_available = false;
    inner.capabilities.transfer_available = false;
}

fn terminalize_submission(
    inner: &mut VulkanBackendInner,
    key: SubmissionKey,
    status: VulkanPollStatus,
    fallback_reason: VulkanFallbackReason,
    completed_at: Instant,
) {
    if let Some(submission) = inner.submissions.remove(&key) {
        inner.quarantined.insert(key, submission);
        inner.metrics.cpu_fallback_submissions =
            inner.metrics.cpu_fallback_submissions.saturating_add(1);
    }
    insert_terminal_result(
        inner,
        key,
        VulkanTerminalRecord { status, fallback_reason, completed_at },
    );
}

fn insert_terminal_result(
    inner: &mut VulkanBackendInner,
    key: SubmissionKey,
    record: VulkanTerminalRecord,
) {
    if !inner.terminal_results.contains_key(&key) {
        while inner.terminal_results.len() >= MAX_TERMINAL_RESULTS {
            let Some(oldest) = inner.terminal_order.pop_front() else {
                break;
            };
            inner.terminal_results.remove(&oldest);
        }
        inner.terminal_order.push_back(key);
    }
    inner.terminal_results.insert(key, record);
}

fn take_terminal_result(
    inner: &mut VulkanBackendInner,
    key: SubmissionKey,
) -> Option<VulkanTerminalRecord> {
    let record = inner.terminal_results.remove(&key)?;
    inner.terminal_order.retain(|candidate| *candidate != key);
    Some(record)
}

fn fallback_result(
    handle: VulkanBatchHandle,
    reason: Option<VulkanFallbackReason>,
    completed_at: Instant,
) -> VulkanBatchResult {
    VulkanBatchResult {
        handle,
        path: VulkanExecutionPath::CpuFallback,
        workload: handle.workload,
        fallback_reason: reason.or(handle.fallback_reason),
        completed_at,
    }
}

fn reap_quarantined(inner: &mut VulkanBackendInner) {
    let Some(device) = inner.device.clone() else {
        return;
    };
    let keys: Vec<SubmissionKey> = inner.quarantined.keys().copied().collect();
    for key in keys {
        let Some(fence) = inner.quarantined.get(&key).map(|submission| submission.fence) else {
            continue;
        };
        match unsafe { device.get_fence_status(fence) } {
            Ok(true) => {
                let Some(submission) = inner.quarantined.remove(&key) else {
                    continue;
                };
                if let Err(submission) = release_gpu_submission(inner, submission) {
                    inner.quarantined.insert(key, submission);
                    mark_faulted(inner);
                }
            }
            Ok(false) => {}
            Err(_) => mark_faulted(inner),
        }
    }
}

fn release_gpu_submission(
    inner: &mut VulkanBackendInner,
    submission: VulkanStoredSubmission,
) -> Result<(), VulkanStoredSubmission> {
    let Some(device) = inner.device.clone() else {
        return Err(submission);
    };
    if submission.requires_zeroize
        && zeroize_device_memory(&device, submission.memory, submission.allocation_size).is_err()
    {
        return Err(submission);
    }

    unsafe {
        if submission.fence != vk::Fence::null() {
            device.destroy_fence(submission.fence, None);
        }
        if submission.command_buffer != vk::CommandBuffer::null()
            && inner.command_pool != vk::CommandPool::null()
        {
            device.free_command_buffers(inner.command_pool, &[submission.command_buffer]);
        }
        if submission.descriptor_pool != vk::DescriptorPool::null() {
            device.destroy_descriptor_pool(submission.descriptor_pool, None);
        }
        if submission.buffer != vk::Buffer::null() {
            device.destroy_buffer(submission.buffer, None);
        }
        if submission.memory != vk::DeviceMemory::null() {
            device.free_memory(submission.memory, None);
        }
    }

    inner.metrics.current_gpu_allocation_bytes =
        inner.metrics.current_gpu_allocation_bytes.saturating_sub(submission.allocation_size);
    if submission.requires_zeroize {
        inner.metrics.zeroized_device_bytes =
            inner.metrics.zeroized_device_bytes.saturating_add(submission.allocation_size);
    }
    Ok(())
}

fn zeroize_device_memory(
    device: &Device,
    memory: vk::DeviceMemory,
    allocation_size: vk::DeviceSize,
) -> Result<(), vk::Result> {
    if memory == vk::DeviceMemory::null() || allocation_size == 0 {
        return Ok(());
    }
    let length =
        usize::try_from(allocation_size).map_err(|_| vk::Result::ERROR_OUT_OF_HOST_MEMORY)?;
    let pointer =
        unsafe { device.map_memory(memory, 0, allocation_size, vk::MemoryMapFlags::empty())? };
    unsafe {
        std::ptr::write_bytes(pointer.cast::<u8>(), 0, length);
        device.unmap_memory(memory);
    }
    Ok(())
}

impl Drop for VulkanBackendInner {
    fn drop(&mut self) {
        if let Some(device) = self.device.clone() {
            unsafe {
                let _ = device.device_wait_idle();
            }

            let imported = std::mem::take(&mut self.imported_dmabuf_images);
            let quarantined_imgs = std::mem::take(&mut self.quarantined_dmabuf_images);
            for record in imported.into_values().chain(quarantined_imgs) {
                let freed = VulkanBackend::destroy_imported_dmabuf_record(&device, record);
                self.metrics.current_gpu_allocation_bytes =
                    self.metrics.current_gpu_allocation_bytes.saturating_sub(freed);
            }
            let quarantined_readbacks = std::mem::take(&mut self.quarantined_dmabuf_readbacks);
            for rb in quarantined_readbacks {
                let freed =
                    VulkanBackend::destroy_quarantined_readback(&device, self.command_pool, rb);
                self.metrics.current_gpu_allocation_bytes =
                    self.metrics.current_gpu_allocation_bytes.saturating_sub(freed);
            }

            let submissions = std::mem::take(&mut self.submissions);
            let quarantined = std::mem::take(&mut self.quarantined);
            for submission in submissions.into_values().chain(quarantined.into_values()) {
                if submission.requires_zeroize {
                    let _ = zeroize_device_memory(
                        &device,
                        submission.memory,
                        submission.allocation_size,
                    );
                }
                unsafe {
                    if submission.fence != vk::Fence::null() {
                        device.destroy_fence(submission.fence, None);
                    }
                    if submission.command_buffer != vk::CommandBuffer::null()
                        && self.command_pool != vk::CommandPool::null()
                    {
                        device
                            .free_command_buffers(self.command_pool, &[submission.command_buffer]);
                    }
                    if submission.descriptor_pool != vk::DescriptorPool::null() {
                        device.destroy_descriptor_pool(submission.descriptor_pool, None);
                    }
                    if submission.buffer != vk::Buffer::null() {
                        device.destroy_buffer(submission.buffer, None);
                    }
                    if submission.memory != vk::DeviceMemory::null() {
                        device.free_memory(submission.memory, None);
                    }
                }
            }

            unsafe {
                if self.command_pool != vk::CommandPool::null() {
                    device.destroy_command_pool(self.command_pool, None);
                }
                if self.compute_pipeline != vk::Pipeline::null() {
                    device.destroy_pipeline(self.compute_pipeline, None);
                }
                if self.pipeline_layout != vk::PipelineLayout::null() {
                    device.destroy_pipeline_layout(self.pipeline_layout, None);
                }
                if self.descriptor_set_layout != vk::DescriptorSetLayout::null() {
                    device.destroy_descriptor_set_layout(self.descriptor_set_layout, None);
                }
                device.destroy_device(None);
            }
        }
        if let Some(instance) = self.instance.as_ref() {
            unsafe {
                instance.destroy_instance(None);
            }
        }
    }
}

unsafe impl Send for VulkanBackend {}
unsafe impl Sync for VulkanBackend {}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> VulkanBackendConfig {
        VulkanBackendConfig {
            enable_vulkan: false,
            packet_preclassification_min_batch_bytes: DEFAULT_PACKET_MIN_BATCH_BYTES,
            submit_timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
        }
    }

    fn submission(
        workload: VulkanWorkloadClass,
        payload_len: usize,
        surface_words: Option<Vec<u32>>,
    ) -> VulkanBatchSubmission {
        VulkanBatchSubmission {
            workload,
            payload_len,
            surface_words,
            timeout: Duration::from_millis(50),
            requires_zeroize: false,
            allows_gpu: true,
        }
    }

    fn fake_stored_submission(workload: VulkanWorkloadClass) -> VulkanStoredSubmission {
        VulkanStoredSubmission {
            workload,
            fence: vk::Fence::null(),
            buffer: vk::Buffer::null(),
            memory: vk::DeviceMemory::null(),
            descriptor_pool: vk::DescriptorPool::null(),
            command_buffer: vk::CommandBuffer::null(),
            allocation_size: 0,
            deadline: Instant::now(),
            completed_at: None,
            requires_zeroize: false,
        }
    }

    #[test]
    fn completion_refine_screenshot_pixels_matches_portable_semantics() {
        let backend = VulkanBackend::new(test_config());
        let mut expected = vec![0xFF33_2211u32; 101];
        let mut actual = expected.clone();
        refine_pixels_portable(&mut expected);
        backend.refine_screenshot_pixels(&mut actual);
        assert_eq!(actual, expected);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn completion_avx2_refine_matches_portable_when_available() {
        if !std::arch::is_x86_feature_detected!("avx2") {
            return;
        }
        let backend = VulkanBackend::new(test_config());
        let mut expected: Vec<u32> =
            (0..257).map(|value| 0xFF00_0000 | ((value * 17) & 0x00FF_FFFF)).collect();
        let mut actual = expected.clone();
        refine_pixels_portable(&mut expected);
        unsafe { backend.refine_pixels_avx2(&mut actual) };
        assert_eq!(actual, expected);
    }

    #[test]
    fn completion_initialize_is_idempotent_when_disabled() {
        let backend = VulkanBackend::new(test_config());
        assert!(!backend.initialize().compute_available);
        assert_eq!(backend.state(), VulkanBackendState::Disabled);
        assert!(!backend.initialize().compute_available);
        assert_eq!(backend.state(), VulkanBackendState::Disabled);
    }

    #[tokio::test]
    async fn completion_disabled_backend_preserves_workload_and_reason() {
        let backend = VulkanBackend::new(test_config());
        backend.initialize();
        let handle = backend.submit_batch(submission(
            VulkanWorkloadClass::SceneComposition,
            4,
            Some(vec![1]),
        ));
        let result = backend.wait_for_completion(handle).await;
        assert_eq!(result.path, VulkanExecutionPath::CpuFallback);
        assert_eq!(result.workload, VulkanWorkloadClass::SceneComposition);
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::DisabledByPolicy));
        assert_eq!(backend.metrics().pending_gpu_submissions, 0);
    }

    #[tokio::test]
    async fn completion_submit_before_initialize_reports_not_initialized() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        let handle =
            backend.submit_batch(submission(VulkanWorkloadClass::BulkPrefilter, 4, Some(vec![1])));
        let result = backend.wait_for_completion(handle).await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::NotInitialized));
    }

    #[tokio::test]
    async fn completion_allows_gpu_false_never_enters_gpu_state() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        let mut request = submission(VulkanWorkloadClass::BulkPrefilter, 4, Some(vec![1]));
        request.allows_gpu = false;
        let result = backend.wait_for_completion(backend.submit_batch(request)).await;
        assert_eq!(result.path, VulkanExecutionPath::CpuFallback);
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::DisabledByPolicy));
        assert_eq!(backend.metrics().pending_gpu_submissions, 0);
    }

    #[tokio::test]
    async fn completion_oversized_payload_is_rejected_before_gpu_allocation() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        let request =
            submission(VulkanWorkloadClass::BulkPrefilter, MAX_GPU_PAYLOAD_BYTES + 1, None);
        let result = backend.wait_for_completion(backend.submit_batch(request)).await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::SubmissionRejected));
        assert_eq!(backend.metrics().current_gpu_allocation_bytes, 0);
    }

    #[tokio::test]
    async fn completion_surface_word_payload_mismatch_is_rejected() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        let result = backend
            .wait_for_completion(backend.submit_batch(submission(
                VulkanWorkloadClass::SceneComposition,
                8,
                Some(vec![1]),
            )))
            .await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::SubmissionRejected));
    }

    #[tokio::test]
    async fn completion_surface_word_count_is_bounded() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        let words = vec![0u32; MAX_SURFACE_WORDS + 1];
        let bytes = words.len() * std::mem::size_of::<u32>();
        let result = backend
            .wait_for_completion(backend.submit_batch(submission(
                VulkanWorkloadClass::SceneComposition,
                bytes,
                Some(words),
            )))
            .await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::SubmissionRejected));
    }

    #[tokio::test]
    async fn completion_packet_preclassification_honors_batch_threshold() {
        let backend = VulkanBackend::new(VulkanBackendConfig {
            enable_vulkan: true,
            packet_preclassification_min_batch_bytes: 1024,
            submit_timeout: Duration::from_millis(250),
        });
        let result = backend
            .wait_for_completion(backend.submit_batch(submission(
                VulkanWorkloadClass::PacketPreclassification,
                4,
                Some(vec![1]),
            )))
            .await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::BelowBatchThreshold));
    }

    #[tokio::test]
    async fn completion_ready_backend_without_metadata_uses_cpu_fallback() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        {
            let mut inner = backend.inner.lock();
            inner.state = VulkanBackendState::Ready;
            inner.capabilities.compute_available = true;
        }
        let result = backend
            .wait_for_completion(backend.submit_batch(submission(
                VulkanWorkloadClass::ScreenshotRefine,
                4096,
                None,
            )))
            .await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::CapabilityUnavailable));
        assert_eq!(backend.metrics().pending_gpu_submissions, 0);
    }

    #[tokio::test]
    async fn completion_faulted_backend_fails_soft_without_gpu_state() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        {
            let mut inner = backend.inner.lock();
            inner.state = VulkanBackendState::Faulted;
        }
        let result = backend
            .wait_for_completion(backend.submit_batch(submission(
                VulkanWorkloadClass::BulkPrefilter,
                4,
                Some(vec![1]),
            )))
            .await;
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::DriverUnavailable));
        assert_eq!(backend.metrics().pending_gpu_submissions, 0);
    }

    #[test]
    fn completion_pending_gpu_resource_budget_backpressures() {
        let backend =
            VulkanBackend::new(VulkanBackendConfig { enable_vulkan: true, ..test_config() });
        {
            let mut inner = backend.inner.lock();
            inner.state = VulkanBackendState::Ready;
            inner.capabilities.compute_available = true;
            for id in 1..=MAX_PENDING_GPU_SUBMISSIONS as u64 {
                inner.submissions.insert(
                    SubmissionKey { generation: 99, id },
                    fake_stored_submission(VulkanWorkloadClass::SceneComposition),
                );
            }
        }
        let handle = backend.submit_batch(submission(
            VulkanWorkloadClass::SceneComposition,
            4,
            Some(vec![1]),
        ));
        assert_eq!(handle.path, VulkanExecutionPath::CpuFallback);
        assert_eq!(handle.fallback_reason, Some(VulkanFallbackReason::SubmissionRejected));
        assert_eq!(backend.inner.lock().submissions.len(), MAX_PENDING_GPU_SUBMISSIONS);
    }

    #[test]
    fn completion_handle_wrap_changes_generation_and_never_aliases() {
        let backend = VulkanBackend::new(test_config());
        let mut inner = backend.inner.lock();
        inner.next_submission_id = u64::MAX;
        inner.submission_generation = 7;
        let first = allocate_handle(
            &mut inner,
            VulkanWorkloadClass::AuditScan,
            VulkanExecutionPath::CpuFallback,
            None,
        );
        let second = allocate_handle(
            &mut inner,
            VulkanWorkloadClass::AuditScan,
            VulkanExecutionPath::CpuFallback,
            None,
        );
        assert_eq!(first.id, u64::MAX);
        assert_eq!(first.generation, 7);
        assert_eq!(second.id, 1);
        assert_eq!(second.generation, 8);
        assert_ne!(handle_key(first), handle_key(second));
    }

    #[test]
    fn completion_handle_space_exhaustion_never_reuses_last_identity() {
        let backend = VulkanBackend::new(test_config());
        let mut inner = backend.inner.lock();
        inner.next_submission_id = u64::MAX;
        inner.submission_generation = u64::MAX;
        let last = allocate_handle(
            &mut inner,
            VulkanWorkloadClass::AuditScan,
            VulkanExecutionPath::CpuFallback,
            None,
        );
        let exhausted = allocate_handle(
            &mut inner,
            VulkanWorkloadClass::AuditScan,
            VulkanExecutionPath::CpuFallback,
            Some(VulkanFallbackReason::SubmissionRejected),
        );
        assert_eq!(last.id, u64::MAX);
        assert_eq!(last.generation, u64::MAX);
        assert_eq!(exhausted.id, 0);
        assert_eq!(exhausted.generation, 0);
    }

    #[test]
    fn completion_terminal_result_history_is_bounded() {
        let backend = VulkanBackend::new(test_config());
        let mut inner = backend.inner.lock();
        for id in 1..=(MAX_TERMINAL_RESULTS as u64 + 17) {
            insert_terminal_result(
                &mut inner,
                SubmissionKey { generation: 1, id },
                VulkanTerminalRecord {
                    status: VulkanPollStatus::TimedOut,
                    fallback_reason: VulkanFallbackReason::Timeout,
                    completed_at: Instant::now(),
                },
            );
        }
        assert_eq!(inner.terminal_results.len(), MAX_TERMINAL_RESULTS);
        assert_eq!(inner.terminal_order.len(), MAX_TERMINAL_RESULTS);
    }

    #[test]
    fn completion_effective_timeout_is_bounded() {
        assert_eq!(
            effective_timeout(Duration::ZERO, Duration::from_millis(250)),
            Duration::from_millis(250)
        );
        assert_eq!(
            effective_timeout(Duration::from_secs(60), Duration::from_secs(60)),
            Duration::from_millis(MAX_TIMEOUT_MS)
        );
        assert_eq!(
            effective_timeout(Duration::from_millis(50), Duration::from_millis(250)),
            Duration::from_millis(50)
        );
    }

    #[test]
    fn completion_requires_zeroize_clears_host_surface_words() {
        let mut words = Some(vec![0xDEAD_BEEFu32, 0xA5A5_5A5A]);
        let byte_len = words.as_ref().unwrap().len() * std::mem::size_of::<u32>();
        zeroize_surface_words(&mut words);
        assert_eq!(byte_len, 8);
        assert!(words.unwrap().iter().all(|word| *word == 0));
    }

    #[test]
    fn completion_timeout_terminalization_quarantines_resources_without_destroying_them() {
        let backend = VulkanBackend::new(test_config());
        let mut inner = backend.inner.lock();
        let handle = allocate_handle(
            &mut inner,
            VulkanWorkloadClass::SceneComposition,
            VulkanExecutionPath::Vulkan,
            None,
        );
        let key = handle_key(handle);
        inner
            .submissions
            .insert(key, fake_stored_submission(VulkanWorkloadClass::SceneComposition));
        terminalize_submission(
            &mut inner,
            key,
            VulkanPollStatus::TimedOut,
            VulkanFallbackReason::Timeout,
            Instant::now(),
        );
        assert!(!inner.submissions.contains_key(&key));
        assert!(inner.quarantined.contains_key(&key));
        assert_eq!(
            inner.terminal_results.get(&key).map(|record| record.status),
            Some(VulkanPollStatus::TimedOut)
        );
    }

    #[test]
    fn completion_retire_of_unverifiable_gpu_submission_quarantines_it() {
        let backend = VulkanBackend::new(test_config());
        let handle = {
            let mut inner = backend.inner.lock();
            let handle = allocate_handle(
                &mut inner,
                VulkanWorkloadClass::BulkPrefilter,
                VulkanExecutionPath::Vulkan,
                None,
            );
            inner.submissions.insert(handle_key(handle), fake_stored_submission(handle.workload));
            handle
        };
        backend.retire_submission(handle);
        let inner = backend.inner.lock();
        assert!(!inner.submissions.contains_key(&handle_key(handle)));
        assert!(inner.quarantined.contains_key(&handle_key(handle)));
        assert_eq!(inner.state, VulkanBackendState::Faulted);
    }

    #[tokio::test]
    async fn completion_missing_gpu_handle_preserves_original_workload() {
        let backend = VulkanBackend::new(test_config());
        let handle = {
            let mut inner = backend.inner.lock();
            allocate_handle(
                &mut inner,
                VulkanWorkloadClass::MaintenanceHashing,
                VulkanExecutionPath::Vulkan,
                None,
            )
        };
        let result = backend.wait_for_completion(handle).await;
        assert_eq!(result.path, VulkanExecutionPath::CpuFallback);
        assert_eq!(result.workload, VulkanWorkloadClass::MaintenanceHashing);
        assert_eq!(result.fallback_reason, Some(VulkanFallbackReason::SubmissionRejected));
    }

    #[test]
    fn completion_metrics_report_active_and_quarantined_resources_separately() {
        let backend = VulkanBackend::new(test_config());
        {
            let mut inner = backend.inner.lock();
            inner.submissions.insert(
                SubmissionKey { generation: 1, id: 1 },
                fake_stored_submission(VulkanWorkloadClass::SceneComposition),
            );
            inner.quarantined.insert(
                SubmissionKey { generation: 1, id: 2 },
                fake_stored_submission(VulkanWorkloadClass::BulkPrefilter),
            );
        }
        let metrics = backend.metrics();
        assert_eq!(metrics.pending_gpu_submissions, 1);
        assert_eq!(metrics.quarantined_gpu_submissions, 1);
    }

    #[test]
    fn completion_terminal_result_preserves_timeout_reason() {
        let backend = VulkanBackend::new(test_config());
        let handle = {
            let mut inner = backend.inner.lock();
            let handle = allocate_handle(
                &mut inner,
                VulkanWorkloadClass::SceneComposition,
                VulkanExecutionPath::Vulkan,
                None,
            );
            insert_terminal_result(
                &mut inner,
                handle_key(handle),
                VulkanTerminalRecord {
                    status: VulkanPollStatus::TimedOut,
                    fallback_reason: VulkanFallbackReason::Timeout,
                    completed_at: Instant::now(),
                },
            );
            handle
        };
        assert_eq!(backend.poll_completion(handle), VulkanPollStatus::TimedOut);
    }

    #[tokio::test]
    async fn completion_requires_zeroize_counts_cleared_host_metadata_on_fallback() {
        let backend = VulkanBackend::new(test_config());
        backend.initialize();
        let mut request =
            submission(VulkanWorkloadClass::AuditScan, 8, Some(vec![0xDEAD_BEEF, 0xA5A5_5A5A]));
        request.requires_zeroize = true;
        let result = backend.wait_for_completion(backend.submit_batch(request)).await;
        assert_eq!(result.path, VulkanExecutionPath::CpuFallback);
        assert_eq!(backend.metrics().zeroized_host_bytes, 8);
    }

    #[tokio::test]
    async fn completion_cpu_fallbacks_do_not_accumulate_submission_state() {
        let backend = VulkanBackend::new(test_config());
        backend.initialize();
        for _ in 0..(MAX_PENDING_GPU_SUBMISSIONS * 4) {
            let handle =
                backend.submit_batch(submission(VulkanWorkloadClass::AuditScan, 4, Some(vec![1])));
            let result = backend.wait_for_completion(handle).await;
            assert_eq!(result.path, VulkanExecutionPath::CpuFallback);
        }
        let metrics = backend.metrics();
        assert_eq!(metrics.pending_gpu_submissions, 0);
        assert_eq!(metrics.quarantined_gpu_submissions, 0);
    }

    #[test]
    fn dmabuf_capabilities_are_empty_when_uninitialized() {
        let backend = VulkanBackend::new(test_config());
        let caps = backend.query_dmabuf_capabilities();
        assert!(!caps.has_required_extensions());
        assert!(!caps.is_import_ready());
        assert!(caps.supported_modifiers.is_empty());
    }

    #[test]
    fn real_gpu_dmabuf_capability_probe() {
        let backend = VulkanBackend::new(VulkanBackendConfig {
            enable_vulkan: true,
            ..test_config()
        });
        let info = backend.initialize();
        if !info.compute_available {
            return;
        }
        let caps = backend.query_dmabuf_capabilities();
        println!(
            "dmabuf_probe device={} ext_mem_fd={} ext_dmabuf={} ext_modifier={} ext_fmt_list={} modifier_pairs={}",
            info.device_name,
            caps.external_memory_fd,
            caps.external_memory_dma_buf,
            caps.image_drm_format_modifier,
            caps.image_format_list,
            caps.supported_modifiers.len()
        );
        assert!(caps.external_memory_fd);
        assert!(caps.external_memory_dma_buf);
        assert!(caps.image_drm_format_modifier);
        assert!(caps.is_import_ready());
        assert!(info.dmabuf_import_enabled);

        // Invalid dimensions / invalid modifier / non-dmabuf fd must fail closed without leaking.
        let file = std::fs::File::open("/dev/null").unwrap();
        let owned = std::os::unix::io::OwnedFd::from(file);
        assert!(backend
            .validate_and_import_dmabuf(DmabufImportRequest {
                fd: owned,
                width: 0,
                height: 16,
                stride: 64,
                offset: 0,
                drm_fourcc: 0x3432_5258,
                modifier: 0,
            })
            .is_err());

        let file2 = std::fs::File::open("/dev/null").unwrap();
        assert!(backend
            .import_dmabuf_image(DmabufImportRequest {
                fd: std::os::unix::io::OwnedFd::from(file2),
                width: 16,
                height: 16,
                stride: 64,
                offset: 0,
                drm_fourcc: 0x3432_5258,
                modifier: DRM_FORMAT_MOD_INVALID,
            })
            .is_err());

        let file3 = std::fs::File::open("/dev/null").unwrap();
        let non_dmabuf_err = backend
            .import_dmabuf_image(DmabufImportRequest {
                fd: std::os::unix::io::OwnedFd::from(file3),
                width: 16,
                height: 16,
                stride: 64,
                offset: 0,
                drm_fourcc: 0x3432_5258,
                modifier: 0,
            })
            .expect_err("non-dmabuf /dev/null must be rejected by vkGetMemoryFdPropertiesKHR");
        assert!(non_dmabuf_err.contains("DMA-BUF"));
        assert_eq!(backend.imported_dmabuf_count(), 0);

        let fake_handle = DmabufImageHandle {
            backend_instance_id: 999_999,
            generation: 1,
            id: 999_999,
            summary: DmabufImportSummary {
                width: 16,
                height: 16,
                drm_fourcc: 0x3432_5258,
                modifier: 0,
                memory_size: 1024,
                memory_type_index: 0,
                dedicated_allocation: false,
                fd_memory_type_bits: 1,
                image_memory_type_bits: 1,
            },
        };
        assert!(backend.release_dmabuf_image(fake_handle).is_err());
    }

    #[test]
    fn real_gpu_exports_and_imports_real_dmabuf_fd() {
        use std::os::unix::io::FromRawFd;

        let backend = VulkanBackend::new(VulkanBackendConfig {
            enable_vulkan: true,
            ..test_config()
        });
        let info = backend.initialize();
        if !info.dmabuf_import_enabled {
            return;
        }

        // Export a real DMA-BUF-backed VkImage from the same GPU using modifier 0 (LINEAR).
        let (width, height, stride, modifier) = (64u32, 64u32, 256u32, 0u64);
        let plane_size = u64::from(stride) * u64::from(height);
        let (export_fd, export_image, export_mem) = {
            let inner = backend.inner.lock();
            let instance = inner.instance.as_ref().unwrap();
            let device = inner.device.as_ref().unwrap();
            let plane_layout = [vk::SubresourceLayout {
                offset: 0,
                size: plane_size,
                row_pitch: u64::from(stride),
                array_pitch: 0,
                depth_pitch: 0,
            }];
            let mut mod_info = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::builder()
                .drm_format_modifier(modifier)
                .plane_layouts(&plane_layout);
            let mut ext_info = vk::ExternalMemoryImageCreateInfo::builder()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let img_info = vk::ImageCreateInfo::builder()
                .push_next(&mut mod_info)
                .push_next(&mut ext_info)
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D { width, height, depth: 1 })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            let image = unsafe { device.create_image(&img_info, None) }.expect("export image");
            let reqs = unsafe { device.get_image_memory_requirements(image) };
            let mem_props =
                unsafe { instance.get_physical_device_memory_properties(inner.physical_device) };
            let required_flags =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let mem_type = (0..mem_props.memory_type_count)
                .find(|&i| {
                    (reqs.memory_type_bits & (1u32 << i)) != 0
                        && mem_props.memory_types[i as usize]
                            .property_flags
                            .contains(required_flags)
                })
                .expect("export host-visible mem type");
            let mut export_alloc = vk::ExportMemoryAllocateInfo::builder()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::builder().image(image);
            let alloc_info = vk::MemoryAllocateInfo::builder()
                .push_next(&mut export_alloc)
                .push_next(&mut dedicated)
                .allocation_size(reqs.size)
                .memory_type_index(mem_type);
            let mem = unsafe { device.allocate_memory(&alloc_info, None) }.expect("export mem");
            unsafe { device.bind_image_memory(image, mem, 0) }.expect("export bind");
            // Populate deterministic known pixel pattern into exported linear DMA-BUF.
            let expected: Vec<u32> = (0..(width * height))
                .map(|i| 0xff00_0000u32 | ((i.wrapping_mul(0x0101_0001)) & 0x00ff_ffff))
                .collect();
            let ptr = unsafe {
                device.map_memory(mem, 0, plane_size, vk::MemoryMapFlags::empty())
            }
            .expect("map export mem");
            unsafe {
                std::ptr::copy_nonoverlapping(
                    expected.as_ptr() as *const u8,
                    ptr as *mut u8,
                    plane_size as usize,
                );
                device.unmap_memory(mem);
            }
            let fd_info = vk::MemoryGetFdInfoKHR::builder()
                .memory(mem)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let raw_fd = unsafe {
                ash::extensions::khr::ExternalMemoryFd::new(instance, device)
                    .get_memory_fd(&fd_info)
            }
            .expect("get dmabuf fd");
            let owned = unsafe { std::os::unix::io::OwnedFd::from_raw_fd(raw_fd) };
            (owned, image, mem)
        };

        // Exercise real Linux DMA_BUF_IOCTL_SYNC (START|READ, END|READ) on exported RADV FD.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            extern "C" {
                fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
            }
            #[repr(C)]
            struct DmaBufSync {
                flags: u64,
            }
            const DMA_BUF_SYNC_READ: u64 = 1 << 0;
            const DMA_BUF_SYNC_START: u64 = 0 << 2;
            const DMA_BUF_SYNC_END: u64 = 1 << 2;
            const DMA_BUF_IOCTL_SYNC: std::ffi::c_ulong = 0x4008_6200;
            let start = DmaBufSync { flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ };
            let end = DmaBufSync { flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ };
            let rc_start = unsafe {
                ioctl(
                    export_fd.as_raw_fd(),
                    DMA_BUF_IOCTL_SYNC,
                    &start as *const DmaBufSync as *mut std::ffi::c_void,
                )
            };
            let rc_end = unsafe {
                ioctl(
                    export_fd.as_raw_fd(),
                    DMA_BUF_IOCTL_SYNC,
                    &end as *const DmaBufSync as *mut std::ffi::c_void,
                )
            };
            println!(
                "dmabuf_real_ioctl_sync device={} rc_start={} rc_end={}",
                info.device_name, rc_start, rc_end
            );
            assert_eq!(rc_start, 0, "DMA_BUF_IOCTL_SYNC START|READ failed");
            assert_eq!(rc_end, 0, "DMA_BUF_IOCTL_SYNC END|READ failed");

            // Also verify real kernel DMA_BUF_IOCTL_EXPORT_SYNC_FILE on the exported RADV FD.
            #[repr(C)]
            struct DmaBufExportSyncFile {
                flags: u32,
                fd: i32,
            }
            const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: std::ffi::c_ulong = 0xC008_6202;
            let mut exp = DmaBufExportSyncFile { flags: DMA_BUF_SYNC_READ as u32, fd: -1 };
            let rc_exp = unsafe {
                ioctl(
                    export_fd.as_raw_fd(),
                    DMA_BUF_IOCTL_EXPORT_SYNC_FILE,
                    &mut exp as *mut DmaBufExportSyncFile as *mut std::ffi::c_void,
                )
            };
            println!(
                "dmabuf_real_export_sync_file device={} rc={} sync_fd_valid={}",
                info.device_name,
                rc_exp,
                exp.fd >= 0
            );
            assert_eq!(rc_exp, 0, "DMA_BUF_IOCTL_EXPORT_SYNC_FILE failed");
            assert!(exp.fd >= 0, "exported sync_file fd must be valid");
            let _sync_fd = unsafe { std::os::unix::io::OwnedFd::from_raw_fd(exp.fd) };
        }

        let before_bytes = backend.metrics().current_gpu_allocation_bytes;
        let handle = backend
            .import_dmabuf_image(DmabufImportRequest {
                fd: export_fd,
                width,
                height,
                stride,
                offset: 0,
                drm_fourcc: 0x3432_5258,
                modifier,
            })
            .expect("real DMA-BUF FD import must succeed");
        let after_import_bytes = backend.metrics().current_gpu_allocation_bytes;
        assert_eq!(backend.imported_dmabuf_count(), 1);
        assert!(after_import_bytes > before_bytes);
        assert_ne!(handle.summary.fd_memory_type_bits & handle.summary.image_memory_type_bits, 0);
        println!(
            "dmabuf_real_e2e device={} id={} gen={} bytes={} dedicated={} fd_bits=0x{:x} img_bits=0x{:x}",
            info.device_name,
            handle.id,
            handle.generation,
            handle.summary.memory_size,
            handle.summary.dedicated_allocation,
            handle.summary.fd_memory_type_bits,
            handle.summary.image_memory_type_bits
        );

        // Real GPU copy from imported DMA-BUF VkImage -> staging buffer -> CPU readback.
        let expected: Vec<u32> = (0..(width * height))
            .map(|i| 0xff00_0000u32 | ((i.wrapping_mul(0x0101_0001)) & 0x00ff_ffff))
            .collect();
        let pixels = backend
            .readback_dmabuf_image_rgba(&handle)
            .expect("real GPU DMA-BUF readback must succeed");
        assert_eq!(pixels.len(), (width * height) as usize);
        assert_eq!(pixels, expected, "all imported DMA-BUF pixels must match producer pattern");
        // Verify QFOT release back to VK_QUEUE_FAMILY_EXTERNAL and idempotent re-release.
        backend
            .release_dmabuf_to_external(&handle)
            .expect("release dmabuf ownership back to external queue");
        backend
            .release_dmabuf_to_external(&handle)
            .expect("repeated external release must be idempotent");
        // Re-acquire and read back again to verify buffer reuse after ownership return.
        let pixels_reuse = backend
            .readback_dmabuf_image_rgba(&handle)
            .expect("re-acquire and readback after external release must succeed");
        assert_eq!(pixels_reuse, expected, "reused DMA-BUF pixels must match exactly");
        backend
            .release_dmabuf_to_external(&handle)
            .expect("second release back to external queue");

        // Write a second distinct pattern while external owns the buffer, then re-acquire.
        let expected_v2: Vec<u32> = (0..(width * height))
            .map(|i| 0xff00_0000u32 | ((i.wrapping_mul(0x0003_0701) ^ 0x005a_a55a) & 0x00ff_ffff))
            .collect();
        assert_ne!(expected_v2, expected);
        {
            let inner = backend.inner.lock();
            let device = inner.device.as_ref().unwrap();
            let ptr = unsafe {
                device.map_memory(export_mem, 0, plane_size, vk::MemoryMapFlags::empty())
            }
            .expect("map export mem for second pattern");
            unsafe {
                std::ptr::copy_nonoverlapping(
                    expected_v2.as_ptr() as *const u8,
                    ptr as *mut u8,
                    plane_size as usize,
                );
                device.unmap_memory(export_mem);
            }
        }
        let pixels_v2 = backend
            .readback_dmabuf_image_rgba(&handle)
            .expect("re-acquire after second producer write must succeed");
        assert_eq!(
            pixels_v2, expected_v2,
            "all imported DMA-BUF pixels must match second producer pattern"
        );
        backend
            .release_dmabuf_to_external(&handle)
            .expect("final release back to external queue");
        println!(
            "dmabuf_real_readback device={} pixels={} first_pixel=0x{:08x} last_pixel=0x{:08x} exact_match=true reuse_match=true reuse_write_match=true",
            info.device_name,
            pixels.len(),
            pixels[0],
            pixels[pixels.len() - 1]
        );

        // Wrong generation / wrong backend identity must fail closed.
        let mut stale = handle.clone();
        stale.generation += 1;
        assert!(backend.release_dmabuf_image(stale).is_err());
        assert_eq!(backend.imported_dmabuf_count(), 1);

        backend.release_dmabuf_image(handle.clone()).expect("release imported dmabuf");
        assert!(backend.release_dmabuf_image(handle).is_err());
        assert_eq!(backend.imported_dmabuf_count(), 0);
        assert_eq!(backend.quarantined_dmabuf_count(), (0, 0));
        assert_eq!(backend.reap_quarantined_dmabuf(), 0);
        assert_eq!(backend.metrics().current_gpu_allocation_bytes, before_bytes);

        // Verify reap_quarantined_dmabuf keeps unsignaled resources and reclaims signaled ones.
        {
            let mut inner = backend.inner.lock();
            let device = inner.device.as_ref().unwrap();
            let unsignaled_fence = unsafe {
                device.create_fence(&vk::FenceCreateInfo::default(), None).expect("unsignaled fence")
            };
            let signaled_fence = unsafe {
                device
                    .create_fence(
                        &vk::FenceCreateInfo::builder().flags(vk::FenceCreateFlags::SIGNALED),
                        None,
                    )
                    .expect("signaled fence")
            };
            inner.metrics.current_gpu_allocation_bytes =
                inner.metrics.current_gpu_allocation_bytes.saturating_add(1024 + 2048 + 4096);
            inner.quarantined_dmabuf_readbacks.push(QuarantinedDmabufReadback {
                fence: unsignaled_fence,
                command_buffer: vk::CommandBuffer::null(),
                staging_buffer: vk::Buffer::null(),
                staging_memory: vk::DeviceMemory::null(),
                staging_size: 1024,
                image_record: None,
            });
            inner.quarantined_dmabuf_readbacks.push(QuarantinedDmabufReadback {
                fence: signaled_fence,
                command_buffer: vk::CommandBuffer::null(),
                staging_buffer: vk::Buffer::null(),
                staging_memory: vk::DeviceMemory::null(),
                staging_size: 2048,
                image_record: Some(ImportedDmabufRecord {
                    image: vk::Image::null(),
                    memory: vk::DeviceMemory::null(),
                    memory_size: 4096,
                    width: 64,
                    height: 64,
                    current_layout: vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    external_ownership_acquired: true,
                    in_flight_fence: vk::Fence::null(),
                }),
            });
        }
        assert_eq!(backend.quarantined_dmabuf_count(), (0, 2));
        assert_eq!(backend.reap_quarantined_dmabuf(), 1);
        assert_eq!(backend.quarantined_dmabuf_count(), (0, 1));
        assert_eq!(backend.metrics().current_gpu_allocation_bytes, before_bytes + 1024);

        let inner = backend.inner.lock();
        let device = inner.device.as_ref().unwrap();
        unsafe {
            device.destroy_image(export_image, None);
            device.free_memory(export_mem, None);
        }
    }
}
