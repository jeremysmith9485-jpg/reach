pub mod capture;
pub mod clip_files;
pub mod cursor;
pub mod diag;
pub mod encode;
pub mod gamepad;
pub mod host;
pub mod hyprland;
pub mod pipewire_audio;
pub mod uinput;
pub mod vulkan_presenter;
pub mod wayland_window;

use crate::state::SharedHandle;

pub fn run_self_check(shared: &SharedHandle) {
    pipewire_audio::restore_pending_linux_audio_if_needed();
    diag::run_all_probes(shared);
}
