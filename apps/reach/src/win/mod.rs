pub mod amf;
pub mod audio;
pub mod capture;
pub mod client_dnd;
pub mod client_input;
pub mod clip_files;
pub mod d3d11_presenter;
pub mod diag;
pub mod dnd;
pub mod encoder;
pub mod fullscreen;
pub mod gamepad;
pub mod gpu_priority;
pub mod host;
pub mod input;
pub mod mf_enc;
pub mod mic;
pub mod power;
pub mod service;
pub mod test_card;
pub mod vdd;
pub mod viewer;

use crate::state::SharedHandle;

pub fn run_self_check(shared: &SharedHandle) {
    // Isolate all COM/DXGI/AMF/MF/WASAPI startup probes onto a worker thread so winit/eframe's
    // main thread OleInitialize (STA) never collides with MTA initialization.
    let shared_c = shared.clone();
    let _ = std::thread::spawn(move || {
        audio::restore_pending_audio_if_needed(false);
        diag::refresh_system_sections(&shared_c);
        let probe = encoder::probe_windows_encoders(true);
        reach_log::set_section("Windows Hardware Encoder Probe", &probe.full_report);
        if let Ok(mut g) = shared_c.lock() {
            g.win_encoder_status = probe.summary_line;
        }
        reach_log::set_section("Windows AMF Decoder Probe", reach_media::amf_dec::probe());
    })
    .join();
}
