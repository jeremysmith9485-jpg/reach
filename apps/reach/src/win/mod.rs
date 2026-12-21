pub mod amf;
pub mod audio;
pub mod capture;
pub mod client_dnd;
pub mod client_input;
pub mod clip_files;
pub mod d3d11_presenter;
pub mod diag;
pub mod dnd;
pub mod fullscreen;
pub mod gamepad;
pub mod gpu_priority;
pub mod host;
pub mod input;
pub mod mic;
pub mod service;
pub mod test_card;
pub mod vdd;
pub mod viewer;

use crate::state::SharedHandle;

pub fn run_self_check(shared: &SharedHandle) {
    // Isolate all COM/DXGI/AMF/WASAPI startup probes onto a worker thread so winit/eframe's
    // main thread OleInitialize (STA) never collides with MTA initialization.
    let shared_c = shared.clone();
    let _ = std::thread::spawn(move || {
        audio::restore_pending_audio_if_needed(false);
        diag::refresh_system_sections(&shared_c);
        if let Ok(rt) = amf::Runtime::load() {
            if let Ok((dev, _ctx, name)) = capture::create_primary_d3d11_device() {
                let mut caps = vec![format!("D3D11 Primary Adapter: {name}")];
                for codec in [
                    reach_proto::control::Codec::Av1,
                    reach_proto::control::Codec::Hevc,
                    reach_proto::control::Codec::H264,
                ] {
                    let ok = amf::AmfEncoder::new(
                        &rt,
                        &dev,
                        &amf::EncoderConfig {
                            codec,
                            width: 1920,
                            height: 1080,
                            fps: 60,
                            bitrate: 20_000_000,
                            hdr_p010: false,
                        },
                        true,
                    )
                    .is_ok();
                    caps.push(format!(
                        "AMF {codec:?} 1080p60: {}",
                        if ok { "OK" } else { "unavailable" }
                    ));
                }
                let (hevc_10, av1_10) = amf::probe_10bit_p010(&rt, &dev);
                caps.push(format!("AMF P010 10-bit: HEVC={hevc_10} AV1={av1_10}"));
                reach_log::set_section("Windows AMF Encoder Probe", caps.join("\n"));
            }
        }
        reach_log::set_section("Windows AMF Decoder Probe", reach_media::amf_dec::probe());
    })
    .join();
}
