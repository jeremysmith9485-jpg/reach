use std::ffi::CStr;

use ash::vk;
use reach_media::nvdec;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

use crate::state::SharedHandle;

struct ProbeDummy;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ProbeDummy {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

pub fn probe_wayland() -> String {
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            return format!(
                "Wayland compositor not connected ({e}). (Normal in headless environments without $WAYLAND_DISPLAY.)"
            );
        }
    };
    let (globals, _queue) = match registry_queue_init::<ProbeDummy>(&conn) {
        Ok(v) => v,
        Err(e) => return format!("Wayland registry init failed: {e}"),
    };
    let interesting = [
        "zwp_pointer_constraints_v1",
        "zwp_relative_pointer_manager_v1",
        "wp_fractional_scale_manager_v1",
        "wp_viewporter",
        "wp_tearing_control_manager_v1",
        "wp_cursor_shape_manager_v1",
        "zwp_keyboard_shortcuts_inhibit_manager_v1",
        "zwp_linux_dmabuf_v1",
        "wl_data_device_manager",
    ];
    let list = globals.contents().clone_list();
    let mut lines = vec![format!("Wayland globals ({} total):", list.len())];
    for name in interesting {
        if let Some(g) = list.iter().find(|g| g.interface == name) {
            lines.push(format!("  [OK] {name} v{}", g.version));
        } else {
            lines.push(format!("  [--] {name} (not advertised)"));
        }
    }
    lines.join("\n")
}

pub fn probe_vulkan() -> String {
    let entry = match unsafe { ash::Entry::load() } {
        Ok(e) => e,
        Err(e) => return format!("Vulkan loader (libvulkan.so.1) unavailable: {e}"),
    };
    let inst_exts: Vec<String> = unsafe { entry.enumerate_instance_extension_properties(None) }
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| {
            unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }
                .to_str()
                .ok()
                .map(str::to_owned)
        })
        .collect();
    let has_inst = |ext: &str| inst_exts.iter().any(|x| x == ext);

    let app_info = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 3, 0));
    let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    let inst = match unsafe { entry.create_instance(&inst_info, None) } {
        Ok(i) => i,
        Err(e) => return format!("vkCreateInstance failed: {e}"),
    };
    let mut lines = vec![format!(
        "Vulkan instance extensions: surface={} wayland_surface={}",
        has_inst("VK_KHR_surface"),
        has_inst("VK_KHR_wayland_surface")
    )];
    match unsafe { inst.enumerate_physical_devices() } {
        Ok(devs) => {
            lines.push(format!("Vulkan physical devices ({}):", devs.len()));
            for dev in devs {
                let props = unsafe { inst.get_physical_device_properties(dev) };
                let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                let exts: Vec<String> = unsafe { inst.enumerate_device_extension_properties(dev) }
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|e| {
                        unsafe { CStr::from_ptr(e.extension_name.as_ptr()) }
                            .to_str()
                            .ok()
                            .map(str::to_owned)
                    })
                    .collect();
                let has = |ext: &str| exts.iter().any(|x| x == ext);
                lines.push(format!(
                    "  - {name} (api {}.{}.{}) | swapchain={} ext_mem_fd={} | video_decode_queue={} h265={} av1={}",
                    vk::api_version_major(props.api_version),
                    vk::api_version_minor(props.api_version),
                    vk::api_version_patch(props.api_version),
                    has("VK_KHR_swapchain"),
                    has("VK_KHR_external_memory_fd"),
                    has("VK_KHR_video_decode_queue"),
                    has("VK_KHR_video_decode_h265"),
                    has("VK_KHR_video_decode_av1"),
                ));
            }
        }
        Err(e) => lines.push(format!("enumerate_physical_devices failed: {e}")),
    }
    unsafe { inst.destroy_instance(None) };
    lines.join("\n")
}

pub fn run_all_probes(shared: &SharedHandle) {
    let dev_id = crate::identity::device_endpoint_id(false);
    let dev_name = crate::identity::device_name();
    let trusted_hosts =
        reach_net::trust::TrustedPeerStore::load(crate::identity::trusted_hosts_path())
            .map(|s| s.peers().to_vec())
            .unwrap_or_default();
    let saved_hosts =
        reach_net::hosts::SavedHostStore::load(crate::identity::saved_hosts_path())
            .map(|s| s.hosts().to_vec())
            .unwrap_or_default();
    let (_rmode, relay_label, custom_relay) = crate::net_cfg::configured_relay_mode(false);
    reach_log::set_section(
        "Device Identity & Trust",
        format!(
            "Device: {dev_name} ({}) | Paired Hosts: {} | Saved Launcher Hosts: {} | Relay: {relay_label}",
            reach_net::trust::short_id(&dev_id),
            trusted_hosts.len(),
            saved_hosts.len()
        ),
    );

    let wl = probe_wayland();
    reach_log::set_section("Linux Wayland Globals", &wl);

    let vk = probe_vulkan();
    reach_log::set_section("Linux Vulkan Probe", &vk);

    let nv = nvdec::probe();
    let nv_sum = nv.summary();
    reach_log::set_section("Linux NVDEC Probe", &nv_sum);

    let pw_sum = super::pipewire_audio::probe_pipewire();
    reach_log::set_section("Linux PipeWire Probe", &pw_sum);

    let gp_sum = super::gamepad::probe_gamepads();
    reach_log::set_section("Linux Gamepad (evdev) Probe", &gp_sum);

    let hypr_probe = super::hyprland::probe_hyprland();
    reach_log::set_section("Linux Hyprland Host Probe", &hypr_probe.summary);

    let combined = format!("{hypr_probe_sum}\n\n{wl}\n\n{vk}\n\n{nv_sum}\n\n{pw_sum}\n\n{gp_sum}", hypr_probe_sum = hypr_probe.summary);
    if let Ok(mut g) = shared.lock() {
        g.device_id = dev_id;
        g.device_name = dev_name;
        g.trusted_hosts = trusted_hosts;
        g.saved_hosts = saved_hosts;
        g.relay_mode_label = relay_label;
        g.custom_relay_url = custom_relay;
        g.monitors = hypr_probe.monitors;
        g.hyprland_status = hypr_probe.summary;
        g.linux_diag_summary = combined;
    }
}

pub fn spawn_hyprland_resize_sweep(shared: SharedHandle, ctx: eframe::egui::Context) {
    if let Ok(mut g) = shared.lock() {
        if g.busy_task.is_some() {
            return;
        }
        g.busy_task = Some("Hyprland Headless Resize Sweep".into());
    }
    ctx.request_repaint();
    std::thread::spawn(move || {
        let res = super::hyprland::run_headless_resize_sweep();
        if let Ok(mut g) = shared.lock() {
            g.busy_task = None;
            g.last_diag_summary = match res {
                Ok(s) => {
                    reach_log::set_section("Hyprland Headless Resize Sweep", &s);
                    s
                }
                Err(e) => {
                    let msg = format!("Hyprland Headless Resize Sweep FAILED:\n{e:#}");
                    reach_log::set_section("Hyprland Headless Resize Sweep", &msg);
                    msg
                }
            };
        }
        run_all_probes(&shared);
        ctx.request_repaint();
    });
}
