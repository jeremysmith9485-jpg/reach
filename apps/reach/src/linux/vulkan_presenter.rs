//! Linux Vulkan swapchain presenter (`VK_KHR_wayland_surface` + `VK_KHR_swapchain`).
//!
//! Features:
//! - Loaded dynamically via `ash::Entry::load()` (`libvulkan.so.1`) with zero build-time GPU linking.
//! - Live switching between `LowestLatency` (`IMMEDIATE` > `MAILBOX` > `FIFO`) and `Smooth` (`MAILBOX` > `FIFO`).
//! - Hardware BT.709 limited-range NV12 -> RGB fragment shader (`y_tex` R8 + `uv_tex` R8G8), plus BGRA fallback.
//! - Optional `VK_KHR_external_memory_fd` (`OPAQUE_FD`) 2-slot buffer ring so CUDA/NVDEC writes NV12
//!   directly device-to-device without touching host RAM.
//! - GPU-composited translucent HUD stats overlay (`R8G8B8A8_UNORM`) updated only when metrics change.

use std::ffi::{c_void, CStr};
use std::os::fd::FromRawFd;
use std::sync::mpsc;

use anyhow::{bail, Context, Result};
use ash::vk::{self, Handle};
use reach_media::presenter_assets::{
    compile_presenter_spirv, compute_aspect_fit_rect, compute_content_crop_and_dims,
    compute_overlay_rect_norm, OverlaySurface, PresenterParamsGpu,
};
use reach_media::{DecodedFrame, ExternalNv12SlotDesc};
use reach_net::hosts::PresentationMode;
use reach_proto::control::ColorTransfer;

const FRAMES_IN_FLIGHT: usize = 2;
const EXT_RING_SLOTS: usize = 4;

struct GpuImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    width: u32,
    height: u32,
}

struct StagingBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: u64,
    mapped: *mut u8,
}

struct FrameSync {
    cmd: vk::CommandBuffer,
    image_available: vk::Semaphore,
    in_flight: vk::Fence,
    ubo_buffer: vk::Buffer,
    ubo_memory: vk::DeviceMemory,
    ubo_mapped: *mut u8,
    desc_set: vk::DescriptorSet,
    staging: Option<StagingBuffer>,
    pending_ext_slot: Option<(u64, usize)>,
}

struct ExtSlotMem {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}

struct ExternalNv12Ring {
    generation: u64,
    width: u32,
    height: u32,
    slots: Vec<ExtSlotMem>,
    free_tx: mpsc::Sender<usize>,
}

pub struct AllocatedExternalRing {
    pub generation: u64,
    pub slots: Vec<ExternalNv12SlotDesc>,
    pub free_rx: mpsc::Receiver<usize>,
}

pub struct VulkanPresenter {
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_loader: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    physical_device: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    gpu_name: String,
    device: ash::Device,
    queue: vk::Queue,
    swapchain_loader: ash::khr::swapchain::Device,
    ext_mem_fd_loader: Option<ash::khr::external_memory_fd::Device>,

    presentation_mode: PresentationMode,
    present_mode: vk::PresentModeKHR,
    swapchain: vk::SwapchainKHR,
    swapchain_format: vk::Format,
    swapchain_extent: vk::Extent2D,
    last_swapchain_recreate: std::time::Instant,
    swapchain_views: Vec<vk::ImageView>,
    render_finished: Vec<vk::Semaphore>,
    framebuffers: Vec<vk::Framebuffer>,

    render_pass: vk::RenderPass,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    vs_module: vk::ShaderModule,
    fs_module: vk::ShaderModule,

    desc_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    sampler: vk::Sampler,

    y_tex: GpuImage,
    uv_tex: GpuImage,
    bgra_tex: GpuImage,
    overlay_tex: GpuImage,
    overlay_dirty_frames: usize,

    cmd_pool: vk::CommandPool,
    frames: Vec<FrameSync>,
    frame_cursor: usize,

    ext_ring: Option<ExternalNv12Ring>,
    retired_ext_rings: Vec<ExternalNv12Ring>,
    ext_generation: u64,
    stream_transfer: ColorTransfer,
    stream_max_nits: f32,
    sharpness: f32,
    drop_zone_flags: u32,
    is_p010_tex: bool,
}

// VulkanPresenter is owned and driven exclusively from the single Wayland event-loop thread.
unsafe impl Send for VulkanPresenter {}

impl VulkanPresenter {
    /// Initialize Vulkan on the given Wayland `(wl_display, wl_surface)` with physical dimensions.
    pub fn new(
        display_ptr: *mut c_void,
        surface_ptr: *mut c_void,
        width: u32,
        height: u32,
        mode: PresentationMode,
    ) -> Result<Self> {
        let entry = unsafe { ash::Entry::load() }.context("load libvulkan.so.1")?;

        let app_name = c"Reach";
        let app_info = vk::ApplicationInfo::default()
            .application_name(app_name)
            .application_version(vk::make_api_version(0, 0, 1, 0))
            .engine_name(app_name)
            .api_version(vk::make_api_version(0, 1, 1, 0));

        let inst_exts = [
            ash::khr::surface::NAME.as_ptr(),
            ash::khr::wayland_surface::NAME.as_ptr(),
        ];
        let inst_info = vk::InstanceCreateInfo::default()
            .application_info(&app_info)
            .enabled_extension_names(&inst_exts);

        let instance =
            unsafe { entry.create_instance(&inst_info, None) }.context("vkCreateInstance")?;

        let surface_loader = ash::khr::surface::Instance::new(&entry, &instance);
        let wayland_surface_loader = ash::khr::wayland_surface::Instance::new(&entry, &instance);
        let surface_ci = vk::WaylandSurfaceCreateInfoKHR::default()
            .display(display_ptr as *mut vk::wl_display)
            .surface(surface_ptr as *mut vk::wl_surface);
        let surface =
            unsafe { wayland_surface_loader.create_wayland_surface(&surface_ci, None) }
                .context("vkCreateWaylandSurfaceKHR")?;

        let (physical_device, queue_family_index, gpu_name, has_ext_mem_fd) =
            match select_physical_device(
                &instance,
                &surface_loader,
                &wayland_surface_loader,
                surface,
                display_ptr,
            ) {
                Ok(v) => v,
                Err(e) => {
                    unsafe {
                        surface_loader.destroy_surface(surface, None);
                        instance.destroy_instance(None);
                    }
                    return Err(e);
                }
            };

        let mem_props = unsafe { instance.get_physical_device_memory_properties(physical_device) };

        let mut dev_exts = vec![ash::khr::swapchain::NAME.as_ptr()];
        if has_ext_mem_fd {
            dev_exts.push(ash::khr::external_memory_fd::NAME.as_ptr());
        }

        let prios = [1.0f32];
        let q_ci = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family_index)
            .queue_priorities(&prios)];
        let d_ci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_ci)
            .enabled_extension_names(&dev_exts);

        let device = match unsafe { instance.create_device(physical_device, &d_ci, None) } {
            Ok(d) => d,
            Err(e) => {
                unsafe {
                    surface_loader.destroy_surface(surface, None);
                    instance.destroy_instance(None);
                }
                return Err(anyhow::anyhow!("vkCreateDevice failed: {e}"));
            }
        };

        let queue = unsafe { device.get_device_queue(queue_family_index, 0) };
        let swapchain_loader = ash::khr::swapchain::Device::new(&instance, &device);
        let ext_mem_fd_loader = has_ext_mem_fd
            .then(|| ash::khr::external_memory_fd::Device::new(&instance, &device));

        let (vs_words, fs_words) = compile_presenter_spirv()?;
        let vs_module = create_shader_module(&device, &vs_words)?;
        let fs_module = create_shader_module(&device, &fs_words)?;

        let sampler = create_sampler(&device)?;
        let desc_layout = create_descriptor_layout(&device)?;
        let desc_pool = create_descriptor_pool(&device)?;
        let pipeline_layout = create_pipeline_layout(&device, desc_layout)?;

        let cmd_pool_ci = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(queue_family_index);
        let cmd_pool = unsafe { device.create_command_pool(&cmd_pool_ci, None) }?;

        // Initial 1x1 valid textures so descriptors are bound cleanly before the first video frame.
        let y_tex = create_image(&device, &mem_props, 1, 1, vk::Format::R8_UNORM)?;
        let uv_tex = create_image(&device, &mem_props, 1, 1, vk::Format::R8G8_UNORM)?;
        let bgra_tex = create_image(&device, &mem_props, 1, 1, vk::Format::B8G8R8A8_UNORM)?;
        let overlay_tex = create_image(&device, &mem_props, 1, 1, vk::Format::R8G8B8A8_UNORM)?;

        let desc_layouts = [desc_layout; FRAMES_IN_FLIGHT];
        let alloc_ci = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(desc_pool)
            .set_layouts(&desc_layouts);
        let desc_sets = unsafe { device.allocate_descriptor_sets(&alloc_ci) }?;

        let cmd_alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(FRAMES_IN_FLIGHT as u32);
        let cmds = unsafe { device.allocate_command_buffers(&cmd_alloc) }?;

        let mut frames = Vec::with_capacity(FRAMES_IN_FLIGHT);
        for i in 0..FRAMES_IN_FLIGHT {
            let sem_avail = unsafe {
                device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }?;
            let fence = unsafe {
                device.create_fence(
                    &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                    None,
                )
            }?;
            let (ubo_buffer, ubo_memory, ubo_mapped) = create_mapped_buffer(
                &device,
                &mem_props,
                std::mem::size_of::<PresenterParamsGpu>() as u64,
                vk::BufferUsageFlags::UNIFORM_BUFFER,
            )?;

            frames.push(FrameSync {
                cmd: cmds[i],
                image_available: sem_avail,
                in_flight: fence,
                ubo_buffer,
                ubo_memory,
                ubo_mapped,
                desc_set: desc_sets[i],
                staging: None,
                pending_ext_slot: None,
            });
        }

        let mut presenter = Self {
            _entry: entry,
            instance,
            surface_loader,
            surface,
            physical_device,
            mem_props,
            gpu_name,
            device,
            queue,
            swapchain_loader,
            ext_mem_fd_loader,
            presentation_mode: mode,
            present_mode: vk::PresentModeKHR::FIFO,
            swapchain: vk::SwapchainKHR::null(),
            swapchain_format: vk::Format::UNDEFINED,
            swapchain_extent: vk::Extent2D { width: 0, height: 0 },
            last_swapchain_recreate: std::time::Instant::now() - std::time::Duration::from_secs(1),
            swapchain_views: Vec::new(),
            render_finished: Vec::new(),
            framebuffers: Vec::new(),
            render_pass: vk::RenderPass::null(),
            pipeline_layout,
            pipeline: vk::Pipeline::null(),
            vs_module,
            fs_module,
            desc_layout,
            desc_pool,
            sampler,
            y_tex,
            uv_tex,
            bgra_tex,
            overlay_tex,
            overlay_dirty_frames: 0,
            cmd_pool,
            frames,
            frame_cursor: 0,
            ext_ring: None,
            retired_ext_rings: Vec::new(),
            ext_generation: 0,
            stream_transfer: ColorTransfer::SdrBt709,
            stream_max_nits: 1000.0,
            sharpness: 0.35,
            drop_zone_flags: 0,
            is_p010_tex: false,
        };

        presenter.transition_initial_textures()?;
        presenter.update_all_descriptors();
        presenter.recreate_swapchain(width.max(2), height.max(2), mode)?;
        Ok(presenter)
    }

    pub fn gpu_name(&self) -> &str {
        &self.gpu_name
    }

    pub fn supports_external_memory(&self) -> bool {
        self.ext_mem_fd_loader.is_some()
    }

    pub fn present_mode_label(&self) -> &'static str {
        match self.present_mode {
            vk::PresentModeKHR::IMMEDIATE => "IMMEDIATE",
            vk::PresentModeKHR::MAILBOX => "MAILBOX",
            vk::PresentModeKHR::FIFO => "FIFO",
            vk::PresentModeKHR::FIFO_RELAXED => "FIFO_RELAXED",
            _ => "VSYNC",
        }
    }

    pub fn set_presentation_mode(&mut self, mode: PresentationMode) -> Result<()> {
        if mode == self.presentation_mode {
            return Ok(());
        }
        let w = self.swapchain_extent.width.max(2);
        let h = self.swapchain_extent.height.max(2);
        self.recreate_swapchain(w, h, mode)
    }

    pub fn set_stream_color(&mut self, transfer: ColorTransfer, max_nits: f32) {
        self.stream_transfer = transfer;
        self.stream_max_nits = max_nits.max(200.0);
    }

    pub fn set_crisp_text(&mut self, enabled: bool) {
        self.sharpness = if enabled { 0.35 } else { 0.0 };
    }

    pub fn crisp_text(&self) -> bool {
        self.sharpness > 0.001
    }

    pub fn set_drop_zone_highlight(&mut self, state: Option<bool>) {
        self.drop_zone_flags = match state {
            Some(true) => 2,
            Some(false) => 4,
            None => 0,
        };
    }

    /// Allocate a 2-slot `DEVICE_LOCAL` NV12 export ring (`OPAQUE_FD`) so CUDA/NVDEC
    /// copies decoded surfaces directly to Vulkan GPU memory.
    ///
    /// Any prior ring is moved into `retired_ext_rings` rather than immediately freed so CUDA
    /// never touches unmapped Vulkan memory while still detaching the old generation.
    pub fn allocate_external_nv12_ring(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<Option<AllocatedExternalRing>> {
        if self.ext_mem_fd_loader.is_none() || width < 2 || height < 2 {
            return Ok(None);
        }

        unsafe { self.device.device_wait_idle() }?;
        // GPU is idle now; return any external NV12 slots held by in-flight frames so NVDEC never starves.
        for f in &mut self.frames {
            if let Some((gen_id, slot_idx)) = f.pending_ext_slot.take() {
                if let Some(ring) = &self.ext_ring {
                    if ring.generation == gen_id {
                        let _ = ring.free_tx.send(slot_idx);
                    }
                }
            }
        }
        if let Some(old) = self.ext_ring.take() {
            self.retired_ext_rings.push(old);
        }
        let ext_loader = self.ext_mem_fd_loader.as_ref().expect("ext_mem_fd");

        let y_stride = (width + 255) & !255;
        let uv_offset = (y_stride as u64) * (height as u64);
        let mem_size = uv_offset + (y_stride as u64) * ((height / 2) as u64);
        let generation = self.ext_generation.wrapping_add(1).max(1);
        self.ext_generation = generation;

        let (free_tx, free_rx) = mpsc::channel();
        let mut ring_slots = Vec::with_capacity(EXT_RING_SLOTS);
        let mut slot_descs = Vec::with_capacity(EXT_RING_SLOTS);

        for slot_idx in 0..EXT_RING_SLOTS {
            let mut ext_buf_ci = vk::ExternalMemoryBufferCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let buf_ci = vk::BufferCreateInfo::default()
                .push_next(&mut ext_buf_ci)
                .size(mem_size)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let buffer = unsafe { self.device.create_buffer(&buf_ci, None) }?;
            let req = unsafe { self.device.get_buffer_memory_requirements(buffer) };
            let mem_type = find_memory_type(
                &self.mem_props,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;

            let mut export_ai = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let alloc_ai = vk::MemoryAllocateInfo::default()
                .push_next(&mut export_ai)
                .allocation_size(req.size)
                .memory_type_index(mem_type);
            let memory = unsafe { self.device.allocate_memory(&alloc_ai, None) }.inspect_err(|_| {
                unsafe { self.device.destroy_buffer(buffer, None) };
            })?;
            unsafe { self.device.bind_buffer_memory(buffer, memory, 0) }?;

            let fd_info = vk::MemoryGetFdInfoKHR::default()
                .memory(memory)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let fd = unsafe { ext_loader.get_memory_fd(&fd_info) }.inspect_err(|_| {
                unsafe {
                    self.device.destroy_buffer(buffer, None);
                    self.device.free_memory(memory, None);
                }
            })?;

            let _ = free_tx.send(slot_idx);
            ring_slots.push(ExtSlotMem { buffer, memory });
            slot_descs.push(ExternalNv12SlotDesc {
                slot_index: slot_idx,
                fd,
                mem_size: req.size,
                width,
                height,
                y_stride,
                uv_offset,
                uv_stride: y_stride,
            });
        }

        self.ext_ring = Some(ExternalNv12Ring {
            generation,
            width,
            height,
            slots: ring_slots,
            free_tx,
        });

        Ok(Some(AllocatedExternalRing {
            generation,
            slots: slot_descs,
            free_rx,
        }))
    }

    pub fn drop_external_ring(&mut self) {
        if let Some(old) = self.ext_ring.take() {
            self.retired_ext_rings.push(old);
        }
    }

    /// Free previously retired external-memory rings once CUDA has finished using/detaching them.
    pub fn reclaim_retired_external_rings(&mut self, max_detached_gen: u64) {
        if !self
            .retired_ext_rings
            .iter()
            .any(|r| r.generation <= max_detached_gen)
        {
            return;
        }
        let _ = unsafe { self.device.device_wait_idle() };
        let mut i = 0;
        while i < self.retired_ext_rings.len() {
            if self.retired_ext_rings[i].generation <= max_detached_gen {
                let ring = self.retired_ext_rings.swap_remove(i);
                free_ring_slots(&self.device, ring);
            } else {
                i += 1;
            }
        }
    }

    /// Release an external slot directly if a decoded frame was superseded before presentation.
    pub fn release_external_slot(&self, generation: u64, slot_index: usize) {
        if let Some(ring) = &self.ext_ring {
            if ring.generation == generation {
                let _ = ring.free_tx.send(slot_index);
            }
        }
    }

    pub fn swapchain_matches(&self, surface_w: u32, surface_h: u32) -> bool {
        !self.swapchain.is_null()
            && self.swapchain_extent.width == surface_w.max(2)
            && self.swapchain_extent.height == surface_h.max(2)
    }

    pub fn present_blank_overlay(
        &mut self,
        surface_w: u32,
        surface_h: u32,
        allow_swapchain_resize: bool,
        overlay: Option<&OverlaySurface>,
        overlay_changed: bool,
    ) -> Result<()> {
        let target_w = surface_w.max(2);
        let target_h = surface_h.max(2);
        if self.swapchain.is_null()
            || ((target_w != self.swapchain_extent.width
                || target_h != self.swapchain_extent.height)
                && (allow_swapchain_resize
                    || self.last_swapchain_recreate.elapsed() >= std::time::Duration::from_millis(50)))
        {
            self.recreate_swapchain(target_w, target_h, self.presentation_mode)?;
        }

        let fi = self.frame_cursor;
        let fence = self.frames[fi].in_flight;
        if let Err(e) = unsafe { self.device.wait_for_fences(&[fence], true, 500_000_000) } {
            if e == vk::Result::TIMEOUT {
                tracing::warn!("Vulkan fence wait timed out (500ms); resetting idle");
                let _ = unsafe { self.device.device_wait_idle() };
                return Ok(());
            }
            return Err(anyhow::anyhow!("vkWaitForFences failed: {e}"));
        }

        if let Some((gen_id, slot_idx)) = self.frames[fi].pending_ext_slot.take() {
            if let Some(ring) = &self.ext_ring {
                if ring.generation == gen_id {
                    let _ = ring.free_tx.send(slot_idx);
                }
            }
        }

        let mut desc_dirty = false;
        if overlay_changed {
            self.overlay_dirty_frames = FRAMES_IN_FLIGHT;
        }
        let mut upload_overlay = false;
        if let Some(ov) = overlay {
            if ov.width > 0 && ov.height > 0 {
                if self.overlay_tex.width != ov.width || self.overlay_tex.height != ov.height {
                    self.replace_overlay_texture(ov.width, ov.height)?;
                    desc_dirty = true;
                    self.overlay_dirty_frames = FRAMES_IN_FLIGHT;
                }
                if self.overlay_dirty_frames > 0 {
                    upload_overlay = true;
                    self.overlay_dirty_frames -= 1;
                }
            }
        }
        if desc_dirty {
            self.update_all_descriptors();
        }

        let ov_bytes = if upload_overlay {
            overlay.map(|o| o.rgba.len()).unwrap_or(0)
        } else {
            0
        };
        self.ensure_staging(fi, (ov_bytes.max(64)) as u64)?;
        let staging_buf = self.frames[fi].staging.as_ref().expect("staging").buffer;
        let mapped = self.frames[fi].staging.as_ref().expect("staging").mapped;
        if upload_overlay {
            if let Some(ov) = overlay {
                unsafe {
                    std::ptr::copy_nonoverlapping(ov.rgba.as_ptr(), mapped, ov.rgba.len());
                }
            }
        }

        let acquire_res = unsafe {
            self.swapchain_loader.acquire_next_image(
                self.swapchain,
                100_000_000,
                self.frames[fi].image_available,
                vk::Fence::null(),
            )
        };
        let (img_idx, acquire_suboptimal) = match acquire_res {
            Ok((idx, suboptimal)) => (idx, suboptimal),
            Err(vk::Result::TIMEOUT) | Err(vk::Result::NOT_READY) => {
                return Ok(());
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain(target_w, target_h, self.presentation_mode)?;
                return Ok(());
            }
            Err(e) => bail!("vkAcquireNextImageKHR failed: {e}"),
        };

        let ext_w = self.swapchain_extent.width.max(1);
        let ext_h = self.swapchain_extent.height.max(1);
        let overlay_rect = if let Some(ov) = overlay {
            compute_overlay_rect_norm(ov.width, ov.height, ext_w, ext_h, ov.placement)
        } else {
            [0.0, 0.0, 0.0, 0.0]
        };
        let params = PresenterParamsGpu {
            video_rect: [0.0, 0.0, 1.0, 1.0],
            overlay_rect,
            mode: 2,
            overlay_enabled: u32::from(overlay.is_some()) | self.drop_zone_flags,
            color_space: 0,
            max_nits: self.stream_max_nits.max(200.0),
            uv_scale: [1.0, 1.0],
            sharpness: 0.0,
            _pad: 0.0,
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                params.as_bytes().as_ptr(),
                self.frames[fi].ubo_mapped,
                std::mem::size_of::<PresenterParamsGpu>(),
            );
        }

        let cmd = self.frames[fi].cmd;
        unsafe {
            self.device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            self.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }
        if upload_overlay {
            if let Some(ov) = overlay {
                self.record_overlay_upload(cmd, staging_buf, 0, ov.width, ov.height);
            }
        }

        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.04, 0.04, 0.05, 1.0],
            },
        }];
        let rp_begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(self.framebuffers[img_idx as usize])
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: self.swapchain_extent,
            })
            .clear_values(&clear);
        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.swapchain_extent.width as f32,
            height: self.swapchain_extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: self.swapchain_extent,
        };
        unsafe {
            self.device
                .cmd_begin_render_pass(cmd, &rp_begin, vk::SubpassContents::INLINE);
            self.device
                .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            self.device.cmd_set_viewport(cmd, 0, &[viewport]);
            self.device.cmd_set_scissor(cmd, 0, &[scissor]);
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.frames[fi].desc_set],
                &[],
            );
            self.device.cmd_draw(cmd, 3, 1, 0, 0);
            self.device.cmd_end_render_pass(cmd);
            self.device.end_command_buffer(cmd)?;
        }

        unsafe { self.device.reset_fences(&[fence]) }?;
        let wait_sems = [self.frames[fi].image_available];
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let sig_sems = [self.render_finished[img_idx as usize]];
        let cmds = [cmd];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&cmds)
            .signal_semaphores(&sig_sems);
        unsafe { self.device.queue_submit(self.queue, &[submit], fence) }?;

        let swapchains = [self.swapchain];
        let indices = [img_idx];
        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(&sig_sems)
            .swapchains(&swapchains)
            .image_indices(&indices);
        match unsafe { self.swapchain_loader.queue_present(self.queue, &present) } {
            Ok(false) if !acquire_suboptimal => {}
            Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain(target_w, target_h, self.presentation_mode)?;
            }
            Err(e) => bail!("vkQueuePresentKHR failed: {e}"),
        }

        self.frame_cursor = (self.frame_cursor + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    pub fn present_frame(
        &mut self,
        frame: &DecodedFrame,
        content_dims: (u32, u32),
        surface_w: u32,
        surface_h: u32,
        allow_swapchain_resize: bool,
        resize_frozen: bool,
        overlay: Option<&OverlaySurface>,
        overlay_changed: bool,
    ) -> Result<()> {
        let target_w = surface_w.max(2);
        let target_h = surface_h.max(2);
        if self.swapchain.is_null()
            || ((target_w != self.swapchain_extent.width
                || target_h != self.swapchain_extent.height)
                && (allow_swapchain_resize
                    || self.last_swapchain_recreate.elapsed() >= std::time::Duration::from_millis(50)))
        {
            self.recreate_swapchain(target_w, target_h, self.presentation_mode)?;
        }

        let fi = self.frame_cursor;
        let fence = self.frames[fi].in_flight;
        if let Err(e) = unsafe { self.device.wait_for_fences(&[fence], true, 500_000_000) } {
            if e == vk::Result::TIMEOUT {
                tracing::warn!("Vulkan fence wait timed out (500ms); resetting idle");
                let _ = unsafe { self.device.device_wait_idle() };
                return Ok(());
            }
            return Err(anyhow::anyhow!("vkWaitForFences failed: {e}"));
        }

        // Return any external GPU NV12 slot owned by this in-flight frame back to CUDA.
        if let Some((gen_id, slot_idx)) = self.frames[fi].pending_ext_slot.take() {
            if let Some(ring) = &self.ext_ring {
                if ring.generation == gen_id {
                    let _ = ring.free_tx.send(slot_idx);
                }
            }
        }

        let fw = frame.width().max(2);
        let fh = frame.height().max(2);
        let mut desc_dirty = false;
        let is_p010 = matches!(frame, DecodedFrame::P010(_));
        let is_planar_yuv = !matches!(frame, DecodedFrame::Bgra(_));

        if is_planar_yuv {
            if self.y_tex.width != fw || self.y_tex.height != fh || self.is_p010_tex != is_p010 {
                self.replace_video_yuv_textures(fw, fh, is_p010)?;
                self.is_p010_tex = is_p010;
                desc_dirty = true;
            }
        } else if self.bgra_tex.width != fw || self.bgra_tex.height != fh {
            self.replace_video_bgra_texture(fw, fh)?;
            desc_dirty = true;
        }

        if overlay_changed {
            self.overlay_dirty_frames = FRAMES_IN_FLIGHT;
        }
        let mut upload_overlay = false;
        if let Some(ov) = overlay {
            if ov.width > 0 && ov.height > 0 {
                if self.overlay_tex.width != ov.width || self.overlay_tex.height != ov.height {
                    self.replace_overlay_texture(ov.width, ov.height)?;
                    desc_dirty = true;
                    self.overlay_dirty_frames = FRAMES_IN_FLIGHT;
                }
                if self.overlay_dirty_frames > 0 {
                    upload_overlay = true;
                    self.overlay_dirty_frames -= 1;
                }
            }
        }
        if desc_dirty {
            self.update_all_descriptors();
        }

        // Compute staging requirements for host-resident data (video if not GpuNv12, plus overlay).
        let video_bytes = match frame {
            DecodedFrame::GpuNv12(_) => 0usize,
            DecodedFrame::Nv12(nv) => nv.y.len() + nv.uv.len(),
            DecodedFrame::P010(p) => p.y.len() + p.uv.len(),
            DecodedFrame::Bgra(b) => b.data.len(),
        };
        let ov_bytes = if upload_overlay {
            overlay.map(|o| o.rgba.len()).unwrap_or(0)
        } else {
            0
        };
        let total_staging = (video_bytes + ov_bytes).max(64) as u64;
        self.ensure_staging(fi, total_staging)?;

        let staging_buf = self.frames[fi].staging.as_ref().expect("staging").buffer;
        let mapped = self.frames[fi].staging.as_ref().expect("staging").mapped;

        let mut ov_offset = 0u64;
        unsafe {
            match frame {
                DecodedFrame::Nv12(nv) => {
                    std::ptr::copy_nonoverlapping(nv.y.as_ptr(), mapped, nv.y.len());
                    std::ptr::copy_nonoverlapping(
                        nv.uv.as_ptr(),
                        mapped.add(nv.y.len()),
                        nv.uv.len(),
                    );
                    ov_offset = (nv.y.len() + nv.uv.len()) as u64;
                }
                DecodedFrame::P010(p) => {
                    std::ptr::copy_nonoverlapping(p.y.as_ptr(), mapped, p.y.len());
                    std::ptr::copy_nonoverlapping(
                        p.uv.as_ptr(),
                        mapped.add(p.y.len()),
                        p.uv.len(),
                    );
                    ov_offset = (p.y.len() + p.uv.len()) as u64;
                }
                DecodedFrame::Bgra(b) => {
                    std::ptr::copy_nonoverlapping(b.data.as_ptr(), mapped, b.data.len());
                    ov_offset = b.data.len() as u64;
                }
                DecodedFrame::GpuNv12(_) => {}
            }
            if upload_overlay {
                if let Some(ov) = overlay {
                    std::ptr::copy_nonoverlapping(
                        ov.rgba.as_ptr(),
                        mapped.add(ov_offset as usize),
                        ov.rgba.len(),
                    );
                }
            }
        }

        let acquire_res = unsafe {
            self.swapchain_loader.acquire_next_image(
                self.swapchain,
                100_000_000,
                self.frames[fi].image_available,
                vk::Fence::null(),
            )
        };
        let (img_idx, acquire_suboptimal) = match acquire_res {
            Ok((idx, suboptimal)) => (idx, suboptimal),
            Err(vk::Result::TIMEOUT) | Err(vk::Result::NOT_READY) => {
                return Ok(());
            }
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain(target_w, target_h, self.presentation_mode)?;
                return Ok(());
            }
            Err(e) => bail!("vkAcquireNextImageKHR failed: {e}"),
        };

        // Update this frame's UBO parameters.
        let ext_w = self.swapchain_extent.width.max(1);
        let ext_h = self.swapchain_extent.height.max(1);
        let ((vis_w, vis_h), uv_scale) =
            compute_content_crop_and_dims(fw, fh, content_dims.0, content_dims.1);
        let video_rect = compute_aspect_fit_rect(vis_w, vis_h, ext_w, ext_h, resize_frozen);
        let overlay_rect = if let Some(ov) = overlay {
            compute_overlay_rect_norm(ov.width, ov.height, ext_w, ext_h, ov.placement)
        } else {
            [0.0, 0.0, 0.0, 0.0]
        };

        let frame_is_hdr = matches!(frame, DecodedFrame::P010(p) if p.is_hdr_pq);
        let hdr_tonemap = is_p010 && (frame_is_hdr || self.stream_transfer == ColorTransfer::Hdr10PqBt2020);
        let params = PresenterParamsGpu {
            video_rect,
            overlay_rect,
            mode: if is_p010 {
                3
            } else if is_planar_yuv {
                0
            } else {
                1
            },
            overlay_enabled: u32::from(overlay.is_some()) | self.drop_zone_flags,
            color_space: if hdr_tonemap { 1 } else { 0 },
            max_nits: self.stream_max_nits.max(200.0),
            uv_scale,
            sharpness: self.sharpness,
            _pad: 0.0,
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                params.as_bytes().as_ptr(),
                self.frames[fi].ubo_mapped,
                std::mem::size_of::<PresenterParamsGpu>(),
            );
        }

        // Record command buffer.
        let cmd = self.frames[fi].cmd;
        unsafe {
            self.device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            self.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }

        match frame {
            DecodedFrame::GpuNv12(slot) => {
                let valid_ring = self
                    .ext_ring
                    .as_ref()
                    .filter(|r| {
                        r.generation == slot.generation
                            && r.width == slot.width
                            && r.height == slot.height
                    })
                    .and_then(|r| r.slots.get(slot.slot_index))
                    .map(|s| s.buffer);
                if let Some(ext_buf) = valid_ring {
                    self.record_planar_upload(
                        cmd,
                        ext_buf,
                        0,
                        slot.y_stride,
                        slot.uv_offset,
                        (slot.uv_stride / 2).max(fw / 2),
                        fw,
                        fh,
                    );
                    self.frames[fi].pending_ext_slot = Some((slot.generation, slot.slot_index));
                } else {
                    self.release_external_slot(slot.generation, slot.slot_index);
                }
            }
            DecodedFrame::Nv12(nv) => {
                self.record_planar_upload(
                    cmd,
                    staging_buf,
                    0,
                    nv.y_stride,
                    nv.y.len() as u64,
                    (nv.uv_stride / 2).max(fw / 2),
                    fw,
                    fh,
                );
            }
            DecodedFrame::P010(p) => {
                self.record_planar_upload(
                    cmd,
                    staging_buf,
                    0,
                    (p.y_stride / 2).max(fw),
                    p.y.len() as u64,
                    (p.uv_stride / 4).max(fw / 2),
                    fw,
                    fh,
                );
            }
            DecodedFrame::Bgra(b) => {
                self.record_bgra_upload(cmd, staging_buf, (b.stride / 4) as u32, fw, fh);
            }
        }

        if upload_overlay {
            if let Some(ov) = overlay {
                self.record_overlay_upload(cmd, staging_buf, ov_offset, ov.width, ov.height);
            }
        }

        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.04, 0.04, 0.05, 1.0],
            },
        }];
        let rp_begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.render_pass)
            .framebuffer(self.framebuffers[img_idx as usize])
            .render_area(vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: self.swapchain_extent,
            })
            .clear_values(&clear);

        let viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: self.swapchain_extent.width as f32,
            height: self.swapchain_extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: self.swapchain_extent,
        };

        unsafe {
            self.device
                .cmd_begin_render_pass(cmd, &rp_begin, vk::SubpassContents::INLINE);
            self.device
                .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            self.device.cmd_set_viewport(cmd, 0, &[viewport]);
            self.device.cmd_set_scissor(cmd, 0, &[scissor]);
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.frames[fi].desc_set],
                &[],
            );
            self.device.cmd_draw(cmd, 3, 1, 0, 0);
            self.device.cmd_end_render_pass(cmd);
            self.device.end_command_buffer(cmd)?;
        }

        unsafe { self.device.reset_fences(&[fence]) }?;
        let wait_sems = [self.frames[fi].image_available];
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let sig_sems = [self.render_finished[img_idx as usize]];
        let cmds = [cmd];
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&cmds)
            .signal_semaphores(&sig_sems);
        unsafe { self.device.queue_submit(self.queue, &[submit], fence) }?;

        let swapchains = [self.swapchain];
        let indices = [img_idx];
        let present = vk::PresentInfoKHR::default()
            .wait_semaphores(&sig_sems)
            .swapchains(&swapchains)
            .image_indices(&indices);
        match unsafe { self.swapchain_loader.queue_present(self.queue, &present) } {
            Ok(false) if !acquire_suboptimal => {}
            Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                self.recreate_swapchain(target_w, target_h, self.presentation_mode)?;
            }
            Err(e) => bail!("vkQueuePresentKHR failed: {e}"),
        }

        self.frame_cursor = (self.frame_cursor + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    fn record_planar_upload(
        &self,
        cmd: vk::CommandBuffer,
        buf: vk::Buffer,
        y_offset: u64,
        y_row_texels: u32,
        uv_offset: u64,
        uv_row_texels: u32,
        fw: u32,
        fh: u32,
    ) {
        barrier_image(
            &self.device,
            cmd,
            self.y_tex.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        barrier_image(
            &self.device,
            cmd,
            self.uv_tex.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );

        let copy_y = vk::BufferImageCopy::default()
            .buffer_offset(y_offset)
            .buffer_row_length(y_row_texels)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: fw, height: fh, depth: 1 });
        let copy_uv = vk::BufferImageCopy::default()
            .buffer_offset(uv_offset)
            .buffer_row_length(uv_row_texels.max(fw / 2))
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: fw / 2, height: fh / 2, depth: 1 });

        unsafe {
            self.device.cmd_copy_buffer_to_image(
                cmd,
                buf,
                self.y_tex.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy_y],
            );
            self.device.cmd_copy_buffer_to_image(
                cmd,
                buf,
                self.uv_tex.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy_uv],
            );
        }

        barrier_image(
            &self.device,
            cmd,
            self.y_tex.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
        barrier_image(
            &self.device,
            cmd,
            self.uv_tex.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
    }

    fn record_bgra_upload(
        &self,
        cmd: vk::CommandBuffer,
        buf: vk::Buffer,
        row_texels: u32,
        fw: u32,
        fh: u32,
    ) {
        barrier_image(
            &self.device,
            cmd,
            self.bgra_tex.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let copy = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(row_texels.max(fw))
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: fw, height: fh, depth: 1 });
        unsafe {
            self.device.cmd_copy_buffer_to_image(
                cmd,
                buf,
                self.bgra_tex.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy],
            );
        }
        barrier_image(
            &self.device,
            cmd,
            self.bgra_tex.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
    }

    fn record_overlay_upload(
        &self,
        cmd: vk::CommandBuffer,
        buf: vk::Buffer,
        offset: u64,
        ow: u32,
        oh: u32,
    ) {
        barrier_image(
            &self.device,
            cmd,
            self.overlay_tex.image,
            vk::ImageLayout::UNDEFINED,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::TRANSFER,
            vk::AccessFlags::empty(),
            vk::AccessFlags::TRANSFER_WRITE,
        );
        let copy = vk::BufferImageCopy::default()
            .buffer_offset(offset)
            .buffer_row_length(ow)
            .image_subresource(vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: 0,
                base_array_layer: 0,
                layer_count: 1,
            })
            .image_extent(vk::Extent3D { width: ow, height: oh, depth: 1 });
        unsafe {
            self.device.cmd_copy_buffer_to_image(
                cmd,
                buf,
                self.overlay_tex.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[copy],
            );
        }
        barrier_image(
            &self.device,
            cmd,
            self.overlay_tex.image,
            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::AccessFlags::TRANSFER_WRITE,
            vk::AccessFlags::SHADER_READ,
        );
    }

    fn recreate_swapchain(
        &mut self,
        width: u32,
        height: u32,
        mode: PresentationMode,
    ) -> Result<()> {
        unsafe { self.device.device_wait_idle() }?;
        // GPU is idle now; return any external NV12 slots held by in-flight frames so NVDEC never starves.
        for f in &mut self.frames {
            if let Some((gen_id, slot_idx)) = f.pending_ext_slot.take() {
                if let Some(ring) = &self.ext_ring {
                    if ring.generation == gen_id {
                        let _ = ring.free_tx.send(slot_idx);
                    }
                }
            }
        }
        self.last_swapchain_recreate = std::time::Instant::now();

        let caps = unsafe {
            self.surface_loader
                .get_physical_device_surface_capabilities(self.physical_device, self.surface)
        }?;
        let formats = unsafe {
            self.surface_loader
                .get_physical_device_surface_formats(self.physical_device, self.surface)
        }?;
        let modes = unsafe {
            self.surface_loader
                .get_physical_device_surface_present_modes(self.physical_device, self.surface)
        }?;

        let surf_fmt = formats
            .iter()
            .copied()
            .find(|f| {
                f.format == vk::Format::B8G8R8A8_UNORM
                    && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
            })
            .or_else(|| {
                formats
                    .iter()
                    .copied()
                    .find(|f| f.format == vk::Format::R8G8B8A8_UNORM)
            })
            .unwrap_or(formats[0]);

        let present_mode = match mode {
            PresentationMode::LowestLatency => {
                if modes.contains(&vk::PresentModeKHR::IMMEDIATE) {
                    vk::PresentModeKHR::IMMEDIATE
                } else if modes.contains(&vk::PresentModeKHR::MAILBOX) {
                    vk::PresentModeKHR::MAILBOX
                } else {
                    vk::PresentModeKHR::FIFO
                }
            }
            PresentationMode::Smooth => {
                if modes.contains(&vk::PresentModeKHR::MAILBOX) {
                    vk::PresentModeKHR::MAILBOX
                } else {
                    vk::PresentModeKHR::FIFO
                }
            }
        };

        let max_w = caps.max_image_extent.width.max(caps.min_image_extent.width).max(1);
        let max_h = caps.max_image_extent.height.max(caps.min_image_extent.height).max(1);
        let extent = vk::Extent2D {
            width: width.clamp(caps.min_image_extent.width.max(1), max_w),
            height: height.clamp(caps.min_image_extent.height.max(1), max_h),
        };

        let mut image_count = (caps.min_image_count + 1).max(2);
        if caps.max_image_count > 0 {
            image_count = image_count.min(caps.max_image_count);
        }

        // Destroy old framebuffers/views before creating replacement swapchain.
        unsafe {
            for fb in self.framebuffers.drain(..) {
                self.device.destroy_framebuffer(fb, None);
            }
            for iv in self.swapchain_views.drain(..) {
                self.device.destroy_image_view(iv, None);
            }
            for sem in self.render_finished.drain(..) {
                self.device.destroy_semaphore(sem, None);
            }
        }

        let old_swapchain = self.swapchain;
        let sc_ci = vk::SwapchainCreateInfoKHR::default()
            .surface(self.surface)
            .min_image_count(image_count)
            .image_format(surf_fmt.format)
            .image_color_space(surf_fmt.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(caps.current_transform)
            .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
            .present_mode(present_mode)
            .clipped(true)
            .old_swapchain(old_swapchain);

        let new_swapchain = unsafe { self.swapchain_loader.create_swapchain(&sc_ci, None) }
            .context("vkCreateSwapchainKHR")?;
        if !old_swapchain.is_null() {
            unsafe { self.swapchain_loader.destroy_swapchain(old_swapchain, None) };
        }

        let format_changed = self.swapchain_format != surf_fmt.format || self.render_pass.is_null();
        self.swapchain = new_swapchain;
        self.swapchain_format = surf_fmt.format;
        self.swapchain_extent = extent;
        self.presentation_mode = mode;
        self.present_mode = present_mode;

        if format_changed {
            unsafe {
                if !self.pipeline.is_null() {
                    self.device.destroy_pipeline(self.pipeline, None);
                }
                if !self.render_pass.is_null() {
                    self.device.destroy_render_pass(self.render_pass, None);
                }
            }
            self.render_pass = create_render_pass(&self.device, surf_fmt.format)?;
            self.pipeline = create_graphics_pipeline(
                &self.device,
                self.render_pass,
                self.pipeline_layout,
                self.vs_module,
                self.fs_module,
            )?;
        }

        let images = unsafe { self.swapchain_loader.get_swapchain_images(new_swapchain) }?;
        for img in images {
            let view_ci = vk::ImageViewCreateInfo::default()
                .image(img)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(surf_fmt.format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let view = unsafe { self.device.create_image_view(&view_ci, None) }?;
            let fb_ci = vk::FramebufferCreateInfo::default()
                .render_pass(self.render_pass)
                .attachments(std::slice::from_ref(&view))
                .width(extent.width)
                .height(extent.height)
                .layers(1);
            let fb = unsafe { self.device.create_framebuffer(&fb_ci, None) }?;
            let sem = unsafe {
                self.device
                    .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            }?;
            self.swapchain_views.push(view);
            self.framebuffers.push(fb);
            self.render_finished.push(sem);
        }

        tracing::info!(
            "Vulkan swapchain ready: {}x{} {:?} (target {:?}, ext_mem_fd={})",
            extent.width,
            extent.height,
            present_mode,
            mode,
            self.ext_mem_fd_loader.is_some()
        );
        Ok(())
    }

    fn transition_initial_textures(&self) -> Result<()> {
        let cmd = self.frames[0].cmd;
        unsafe {
            self.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
        }
        for img in [&self.y_tex, &self.uv_tex, &self.bgra_tex, &self.overlay_tex] {
            barrier_image(
                &self.device,
                cmd,
                img.image,
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::AccessFlags::empty(),
                vk::AccessFlags::SHADER_READ,
            );
        }
        unsafe {
            self.device.end_command_buffer(cmd)?;
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cmd));
            self.device
                .queue_submit(self.queue, &[submit], vk::Fence::null())?;
            self.device.queue_wait_idle(self.queue)?;
        }
        Ok(())
    }

    fn replace_video_yuv_textures(&mut self, w: u32, h: u32, p010: bool) -> Result<()> {
        unsafe { self.device.device_wait_idle() }?;
        // GPU is idle now; return any external NV12 slots held by in-flight frames so NVDEC never starves.
        for f in &mut self.frames {
            if let Some((gen_id, slot_idx)) = f.pending_ext_slot.take() {
                if let Some(ring) = &self.ext_ring {
                    if ring.generation == gen_id {
                        let _ = ring.free_tx.send(slot_idx);
                    }
                }
            }
        }
        let y_fmt = if p010 { vk::Format::R16_UNORM } else { vk::Format::R8_UNORM };
        let uv_fmt = if p010 { vk::Format::R16G16_UNORM } else { vk::Format::R8G8_UNORM };
        let new_y = create_image(&self.device, &self.mem_props, w, h, y_fmt)?;
        let new_uv = create_image(&self.device, &self.mem_props, w / 2, h / 2, uv_fmt)?;
        let old_y = std::mem::replace(&mut self.y_tex, new_y);
        let old_uv = std::mem::replace(&mut self.uv_tex, new_uv);
        destroy_gpu_image(&self.device, old_y);
        destroy_gpu_image(&self.device, old_uv);
        Ok(())
    }

    fn replace_video_bgra_texture(&mut self, w: u32, h: u32) -> Result<()> {
        unsafe { self.device.device_wait_idle() }?;
        // GPU is idle now; return any external NV12 slots held by in-flight frames so NVDEC never starves.
        for f in &mut self.frames {
            if let Some((gen_id, slot_idx)) = f.pending_ext_slot.take() {
                if let Some(ring) = &self.ext_ring {
                    if ring.generation == gen_id {
                        let _ = ring.free_tx.send(slot_idx);
                    }
                }
            }
        }
        let new_b = create_image(
            &self.device,
            &self.mem_props,
            w,
            h,
            vk::Format::B8G8R8A8_UNORM,
        )?;
        let old_b = std::mem::replace(&mut self.bgra_tex, new_b);
        destroy_gpu_image(&self.device, old_b);
        Ok(())
    }

    fn replace_overlay_texture(&mut self, w: u32, h: u32) -> Result<()> {
        unsafe { self.device.device_wait_idle() }?;
        // GPU is idle now; return any external NV12 slots held by in-flight frames so NVDEC never starves.
        for f in &mut self.frames {
            if let Some((gen_id, slot_idx)) = f.pending_ext_slot.take() {
                if let Some(ring) = &self.ext_ring {
                    if ring.generation == gen_id {
                        let _ = ring.free_tx.send(slot_idx);
                    }
                }
            }
        }
        let new_ov = create_image(
            &self.device,
            &self.mem_props,
            w,
            h,
            vk::Format::R8G8B8A8_UNORM,
        )?;
        let old_ov = std::mem::replace(&mut self.overlay_tex, new_ov);
        destroy_gpu_image(&self.device, old_ov);
        Ok(())
    }

    fn ensure_staging(&mut self, fi: usize, needed: u64) -> Result<()> {
        let cur = self.frames[fi].staging.as_ref().map(|s| s.size).unwrap_or(0);
        if cur >= needed {
            return Ok(());
        }
        let alloc_size = needed.next_power_of_two().max(8 << 20);
        if let Some(old) = self.frames[fi].staging.take() {
            unsafe {
                self.device.unmap_memory(old.memory);
                self.device.destroy_buffer(old.buffer, None);
                self.device.free_memory(old.memory, None);
            }
        }
        let (buffer, memory, mapped) = create_mapped_buffer(
            &self.device,
            &self.mem_props,
            alloc_size,
            vk::BufferUsageFlags::TRANSFER_SRC,
        )?;
        self.frames[fi].staging = Some(StagingBuffer {
            buffer,
            memory,
            size: alloc_size,
            mapped,
        });
        Ok(())
    }

    fn update_all_descriptors(&self) {
        let samp_info = [vk::DescriptorImageInfo::default().sampler(self.sampler)];
        let y_info = [vk::DescriptorImageInfo::default()
            .image_view(self.y_tex.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let uv_info = [vk::DescriptorImageInfo::default()
            .image_view(self.uv_tex.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let bgra_info = [vk::DescriptorImageInfo::default()
            .image_view(self.bgra_tex.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
        let ov_info = [vk::DescriptorImageInfo::default()
            .image_view(self.overlay_tex.view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];

        for frame in &self.frames {
            let ubo_info = [vk::DescriptorBufferInfo::default()
                .buffer(frame.ubo_buffer)
                .offset(0)
                .range(std::mem::size_of::<PresenterParamsGpu>() as u64)];

            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(frame.desc_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLER)
                    .image_info(&samp_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(frame.desc_set)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&y_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(frame.desc_set)
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&uv_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(frame.desc_set)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&bgra_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(frame.desc_set)
                    .dst_binding(4)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .image_info(&ov_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(frame.desc_set)
                    .dst_binding(5)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .buffer_info(&ubo_info),
            ];
            unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        }
    }

    fn destroy_external_ring(&mut self) {
        if let Some(ring) = self.ext_ring.take() {
            free_ring_slots(&self.device, ring);
        }
        for ring in self.retired_ext_rings.drain(..) {
            free_ring_slots(&self.device, ring);
        }
    }
}

impl Drop for VulkanPresenter {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.destroy_external_ring();

            for f in self.frames.drain(..) {
                self.device.destroy_semaphore(f.image_available, None);
                self.device.destroy_fence(f.in_flight, None);
                self.device.unmap_memory(f.ubo_memory);
                self.device.destroy_buffer(f.ubo_buffer, None);
                self.device.free_memory(f.ubo_memory, None);
                if let Some(st) = f.staging {
                    self.device.unmap_memory(st.memory);
                    self.device.destroy_buffer(st.buffer, None);
                    self.device.free_memory(st.memory, None);
                }
            }
            for fb in self.framebuffers.drain(..) {
                self.device.destroy_framebuffer(fb, None);
            }
            for iv in self.swapchain_views.drain(..) {
                self.device.destroy_image_view(iv, None);
            }
            for sem in self.render_finished.drain(..) {
                self.device.destroy_semaphore(sem, None);
            }
            if !self.swapchain.is_null() {
                self.swapchain_loader.destroy_swapchain(self.swapchain, None);
            }
            if !self.pipeline.is_null() {
                self.device.destroy_pipeline(self.pipeline, None);
            }
            if !self.render_pass.is_null() {
                self.device.destroy_render_pass(self.render_pass, None);
            }
            self.device.destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_descriptor_set_layout(self.desc_layout, None);
            self.device.destroy_sampler(self.sampler, None);

            destroy_gpu_image(
                &self.device,
                std::mem::replace(&mut self.y_tex, empty_gpu_image()),
            );
            destroy_gpu_image(
                &self.device,
                std::mem::replace(&mut self.uv_tex, empty_gpu_image()),
            );
            destroy_gpu_image(
                &self.device,
                std::mem::replace(&mut self.bgra_tex, empty_gpu_image()),
            );
            destroy_gpu_image(
                &self.device,
                std::mem::replace(&mut self.overlay_tex, empty_gpu_image()),
            );

            self.device.destroy_shader_module(self.vs_module, None);
            self.device.destroy_shader_module(self.fs_module, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.surface_loader.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}

/// Close raw POSIX FDs owned by rejected `ExternalNv12SlotDesc` entries.
pub fn close_external_slot_fds(slots: Vec<ExternalNv12SlotDesc>) {
    for slot in slots {
        if slot.fd >= 0 {
            unsafe {
                drop(std::os::fd::OwnedFd::from_raw_fd(slot.fd));
            }
        }
    }
}

fn free_ring_slots(device: &ash::Device, ring: ExternalNv12Ring) {
    for slot in ring.slots {
        unsafe {
            device.destroy_buffer(slot.buffer, None);
            device.free_memory(slot.memory, None);
        }
    }
}

fn empty_gpu_image() -> GpuImage {
    GpuImage {
        image: vk::Image::null(),
        memory: vk::DeviceMemory::null(),
        view: vk::ImageView::null(),
        width: 0,
        height: 0,
    }
}

fn destroy_gpu_image(device: &ash::Device, img: GpuImage) {
    unsafe {
        if !img.view.is_null() {
            device.destroy_image_view(img.view, None);
        }
        if !img.image.is_null() {
            device.destroy_image(img.image, None);
        }
        if !img.memory.is_null() {
            device.free_memory(img.memory, None);
        }
    }
}

fn select_physical_device(
    instance: &ash::Instance,
    surface_loader: &ash::khr::surface::Instance,
    wayland_loader: &ash::khr::wayland_surface::Instance,
    surface: vk::SurfaceKHR,
    display_ptr: *mut c_void,
) -> Result<(vk::PhysicalDevice, u32, String, bool)> {
    let devs = unsafe { instance.enumerate_physical_devices() }?;
    let mut best: Option<(i32, vk::PhysicalDevice, u32, String, bool)> = None;

    for dev in devs {
        let props = unsafe { instance.get_physical_device_properties(dev) };
        let exts = unsafe { instance.enumerate_device_extension_properties(dev) }
            .unwrap_or_default();
        let has_ext = |name: &CStr| {
            exts.iter().any(|e| {
                let ext = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                ext == name
            })
        };
        if !has_ext(ash::khr::swapchain::NAME) {
            continue;
        }
        let has_ext_mem_fd = has_ext(ash::khr::external_memory_fd::NAME);

        let qf_props = unsafe { instance.get_physical_device_queue_family_properties(dev) };
        let mut chosen_qf = None;
        for (idx, qp) in qf_props.iter().enumerate() {
            let idx_u32 = idx as u32;
            if !qp.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                continue;
            }
            let surf_ok = unsafe {
                surface_loader.get_physical_device_surface_support(dev, idx_u32, surface)
            }
            .unwrap_or(false);
            let wl_ok = unsafe {
                wayland_loader.get_physical_device_wayland_presentation_support(
                    dev,
                    idx_u32,
                    &mut *(display_ptr as *mut vk::wl_display),
                )
            };
            if surf_ok && wl_ok {
                chosen_qf = Some(idx_u32);
                break;
            }
        }
        let Some(qf) = chosen_qf else { continue };

        let mut score = match props.device_type {
            vk::PhysicalDeviceType::DISCRETE_GPU => 300,
            vk::PhysicalDeviceType::INTEGRATED_GPU => 200,
            vk::PhysicalDeviceType::VIRTUAL_GPU => 100,
            vk::PhysicalDeviceType::CPU => 10,
            _ => 50,
        };
        if has_ext_mem_fd {
            score += 50;
        }
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();

        if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
            best = Some((score, dev, qf, name, has_ext_mem_fd));
        }
    }

    best.map(|(_, d, qf, name, ext)| (d, qf, name, ext))
        .context("no Vulkan GPU supporting VK_KHR_swapchain on Wayland surface")
}

fn find_memory_type(
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Result<u32> {
    for i in 0..mem_props.memory_type_count {
        if (type_bits & (1 << i)) != 0
            && mem_props.memory_types[i as usize]
                .property_flags
                .contains(required)
        {
            return Ok(i);
        }
    }
    bail!("no suitable Vulkan memory type for {:?}", required)
}

fn create_mapped_buffer(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    size: u64,
    usage: vk::BufferUsageFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8)> {
    let ci = vk::BufferCreateInfo::default()
        .size(size)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let buffer = unsafe { device.create_buffer(&ci, None) }?;
    let req = unsafe { device.get_buffer_memory_requirements(buffer) };
    let mem_type = find_memory_type(
        mem_props,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
    )?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    let memory = unsafe { device.allocate_memory(&alloc, None) }?;
    unsafe { device.bind_buffer_memory(buffer, memory, 0) }?;
    let ptr = unsafe { device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) }?;
    Ok((buffer, memory, ptr.cast()))
}

fn create_image(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    width: u32,
    height: u32,
    format: vk::Format,
) -> Result<GpuImage> {
    let width = width.max(1);
    let height = height.max(1);
    let ci = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width, height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let image = unsafe { device.create_image(&ci, None) }?;
    let req = unsafe { device.get_image_memory_requirements(image) };
    let mem_type = find_memory_type(
        mem_props,
        req.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    )?;
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(req.size)
        .memory_type_index(mem_type);
    let memory = unsafe { device.allocate_memory(&alloc, None) }?;
    unsafe { device.bind_image_memory(image, memory, 0) }?;
    let view_ci = vk::ImageViewCreateInfo::default()
        .image(image)
        .view_type(vk::ImageViewType::TYPE_2D)
        .format(format)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        });
    let view = unsafe { device.create_image_view(&view_ci, None) }?;
    Ok(GpuImage { image, memory, view, width, height })
}

#[allow(clippy::too_many_arguments)]
fn barrier_image(
    device: &ash::Device,
    cmd: vk::CommandBuffer,
    image: vk::Image,
    old_layout: vk::ImageLayout,
    new_layout: vk::ImageLayout,
    src_stage: vk::PipelineStageFlags,
    dst_stage: vk::PipelineStageFlags,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(old_layout)
        .new_layout(new_layout)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(image)
        .subresource_range(vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        })
        .src_access_mask(src_access)
        .dst_access_mask(dst_access);
    unsafe {
        device.cmd_pipeline_barrier(
            cmd,
            src_stage,
            dst_stage,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[barrier],
        );
    }
}

fn create_shader_module(device: &ash::Device, code: &[u32]) -> Result<vk::ShaderModule> {
    let ci = vk::ShaderModuleCreateInfo::default().code(code);
    Ok(unsafe { device.create_shader_module(&ci, None) }?)
}

fn create_sampler(device: &ash::Device) -> Result<vk::Sampler> {
    let ci = vk::SamplerCreateInfo::default()
        .mag_filter(vk::Filter::LINEAR)
        .min_filter(vk::Filter::LINEAR)
        .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
        .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
        .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE);
    Ok(unsafe { device.create_sampler(&ci, None) }?)
}

fn create_descriptor_layout(device: &ash::Device) -> Result<vk::DescriptorSetLayout> {
    let bindings = [
        vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(1)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(2)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(3)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(4)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        vk::DescriptorSetLayoutBinding::default()
            .binding(5)
            .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT),
    ];
    let ci = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
    Ok(unsafe { device.create_descriptor_set_layout(&ci, None) }?)
}

fn create_descriptor_pool(device: &ash::Device) -> Result<vk::DescriptorPool> {
    let f = FRAMES_IN_FLIGHT as u32;
    let sizes = [
        vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: f },
        vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 4 * f },
        vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: f },
    ];
    let ci = vk::DescriptorPoolCreateInfo::default()
        .max_sets(f)
        .pool_sizes(&sizes);
    Ok(unsafe { device.create_descriptor_pool(&ci, None) }?)
}

fn create_pipeline_layout(
    device: &ash::Device,
    desc_layout: vk::DescriptorSetLayout,
) -> Result<vk::PipelineLayout> {
    let layouts = [desc_layout];
    let ci = vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts);
    Ok(unsafe { device.create_pipeline_layout(&ci, None) }?)
}

fn create_render_pass(device: &ash::Device, format: vk::Format) -> Result<vk::RenderPass> {
    let attachment = vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::CLEAR)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR);
    let color_ref = vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
    let subpass = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(std::slice::from_ref(&color_ref));
    let dep = vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
    let ci = vk::RenderPassCreateInfo::default()
        .attachments(std::slice::from_ref(&attachment))
        .subpasses(std::slice::from_ref(&subpass))
        .dependencies(std::slice::from_ref(&dep));
    Ok(unsafe { device.create_render_pass(&ci, None) }?)
}

fn create_graphics_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    layout: vk::PipelineLayout,
    vs_module: vk::ShaderModule,
    fs_module: vk::ShaderModule,
) -> Result<vk::Pipeline> {
    let stages = [
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::VERTEX)
            .module(vs_module)
            .name(c"vs_main"),
        vk::PipelineShaderStageCreateInfo::default()
            .stage(vk::ShaderStageFlags::FRAGMENT)
            .module(fs_module)
            .name(c"fs_main"),
    ];
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
        .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let viewport_state = vk::PipelineViewportStateCreateInfo::default()
        .viewport_count(1)
        .scissor_count(1);
    let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL)
        .cull_mode(vk::CullModeFlags::NONE)
        .line_width(1.0);
    let multisampling = vk::PipelineMultisampleStateCreateInfo::default()
        .rasterization_samples(vk::SampleCountFlags::TYPE_1);
    let blend_attach = vk::PipelineColorBlendAttachmentState::default()
        .color_write_mask(vk::ColorComponentFlags::RGBA)
        .blend_enable(false);
    let color_blending = vk::PipelineColorBlendStateCreateInfo::default()
        .attachments(std::slice::from_ref(&blend_attach));
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);

    let gp_ci = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&input_assembly)
        .viewport_state(&viewport_state)
        .rasterization_state(&rasterizer)
        .multisample_state(&multisampling)
        .color_blend_state(&color_blending)
        .dynamic_state(&dynamic)
        .layout(layout)
        .render_pass(render_pass)
        .subpass(0);

    match unsafe { device.create_graphics_pipelines(vk::PipelineCache::null(), &[gp_ci], None) } {
        Ok(mut pipes) => Ok(pipes.remove(0)),
        Err((pipes, res)) => {
            for p in pipes {
                unsafe { device.destroy_pipeline(p, None) };
            }
            bail!("vkCreateGraphicsPipelines failed: {res}")
        }
    }
}
