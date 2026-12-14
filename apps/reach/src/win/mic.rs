//! Windows host virtual microphone sink (`VirtualMicSink` trait -> WASAPI render into a
//! virtual audio cable such as VB-CABLE `CABLE Input`, VoiceMeeter, or a user-selected device).
//!
//! Includes a safe [`UnavailableVirtualMicSink`] fallback (drops audio rather than accidentally
//! playing remote mic audio through physical host speakers) and a [`MockVirtualMicSink`] for
//! unit tests and Diagnostic #16.

#![allow(unsafe_op_in_unsafe_fn)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use reach_media::audio::{
    peak_dbfs, AudioJitterBuffer, MicOpusDecoder, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE,
};
use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

// `PKEY_Device_FriendlyName`: `{A45C254E-DF1C-4EFD-8020-67D146A850E0}, 14`
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioRenderDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_virtual_cable: bool,
}

#[derive(Debug, Clone)]
pub struct VirtualMicProbe {
    pub available: bool,
    pub selected_id: Option<String>,
    pub selected_name: String,
    pub summary: String,
    pub devices: Vec<AudioRenderDeviceInfo>,
}

/// Match common Windows virtual audio cable render endpoints (the playback side that feeds a
/// corresponding virtual recording/microphone endpoint).
pub fn is_virtual_cable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "cable input",
        "vb-audio",
        "virtual audio cable",
        "voicemeeter",
        "reach virtual mic",
        "steam streaming microphone",
        "line 1 (virtual",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
}

fn make_f32_stereo_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 4,
        nBlockAlign: (CHANNELS * 4) as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Enumerate active Windows audio render endpoints on an isolated COM MTA worker thread so the UI
/// thread (`OleInitialize` STA) stays untouched.
pub fn list_render_devices() -> Vec<AudioRenderDeviceInfo> {
    std::thread::spawn(list_render_devices_mta)
        .join()
        .unwrap_or_default()
}

fn list_render_devices_mta() -> Vec<AudioRenderDeviceInfo> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return Vec::new();
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let count = collection.GetCount().unwrap_or(0);
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let Ok(dev) = collection.Item(i) else { continue };
            let Ok(id_pwstr) = dev.GetId() else { continue };
            let id = id_pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id_pwstr.0.cast()));
            if id.is_empty() {
                continue;
            }
            let name = dev
                .OpenPropertyStore(STGM_READ)
                .ok()
                .and_then(|store: IPropertyStore| store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok())
                .map(|pv| pv.to_string())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("Audio Render Device #{i}"));
            let is_virtual_cable = is_virtual_cable_name(&name);
            out.push(AudioRenderDeviceInfo {
                id,
                name,
                is_virtual_cable,
            });
        }
        out.sort_by(|a, b| {
            b.is_virtual_cable
                .cmp(&a.is_virtual_cable)
                .then_with(|| a.name.cmp(&b.name))
        });
        out
    }
}

/// Select an explicit render device ID if valid, else auto-pick the first detected virtual cable.
pub fn probe_virtual_mic(preferred_device_id: &str) -> VirtualMicProbe {
    let devices = list_render_devices();
    let chosen = if !preferred_device_id.trim().is_empty() {
        devices
            .iter()
            .find(|d| d.id == preferred_device_id.trim())
            .cloned()
    } else {
        devices.iter().find(|d| d.is_virtual_cable).cloned()
    };

    if let Some(dev) = chosen {
        let summary = format!(
            "Virtual Mic Sink: Ready -> {} (virtual_cable={}, {} active render devices)",
            dev.name,
            dev.is_virtual_cable,
            devices.len()
        );
        VirtualMicProbe {
            available: true,
            selected_id: Some(dev.id),
            selected_name: dev.name,
            summary,
            devices,
        }
    } else {
        VirtualMicProbe {
            available: false,
            selected_id: None,
            selected_name: String::new(),
            summary: format!(
                "Virtual Mic Sink: No virtual audio cable detected ({} render devices). Install VB-CABLE (vb-audio.com/Cable) or choose a target render device in Host Settings.",
                devices.len()
            ),
            devices,
        }
    }
}

/// Swappable virtual microphone output abstraction.
pub trait VirtualMicSink: Send + Sync {
    fn device_name(&self) -> &str;
    fn is_available(&self) -> bool;
    fn push_stereo_pcm(&self, stereo_f32: &[f32]);
    fn stats_label(&self) -> String;
}

/// Safe fallback sink used when no virtual cable is installed (prevents host speaker feedback).
pub struct UnavailableVirtualMicSink {
    reason: String,
}

impl UnavailableVirtualMicSink {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl VirtualMicSink for UnavailableVirtualMicSink {
    fn device_name(&self) -> &str {
        "No Virtual Mic Cable"
    }

    fn is_available(&self) -> bool {
        false
    }

    fn push_stereo_pcm(&self, _stereo_f32: &[f32]) {}

    fn stats_label(&self) -> String {
        self.reason.clone()
    }
}

/// In-memory virtual microphone sink for unit tests and Diagnostic #16.
#[derive(Default)]
pub struct MockVirtualMicSink {
    frames_rx: AtomicU64,
    peak_bits: std::sync::atomic::AtomicU32,
}

impl MockVirtualMicSink {
    pub fn new() -> Self {
        Self {
            frames_rx: AtomicU64::new(0),
            peak_bits: std::sync::atomic::AtomicU32::new((-120.0f32).to_bits()),
        }
    }

    pub fn frames_received(&self) -> u64 {
        self.frames_rx.load(Ordering::Relaxed)
    }

    pub fn peak_dbfs(&self) -> f32 {
        f32::from_bits(self.peak_bits.load(Ordering::Relaxed))
    }
}

impl VirtualMicSink for MockVirtualMicSink {
    fn device_name(&self) -> &str {
        "Mock Virtual Mic"
    }

    fn is_available(&self) -> bool {
        true
    }

    fn push_stereo_pcm(&self, stereo_f32: &[f32]) {
        self.frames_rx
            .fetch_add((stereo_f32.len() / CHANNELS) as u64, Ordering::Relaxed);
        let p = peak_dbfs(stereo_f32);
        let cur = self.peak_dbfs();
        if p > cur {
            self.peak_bits.store(p.to_bits(), Ordering::Relaxed);
        }
    }

    fn stats_label(&self) -> String {
        format!(
            "Mock Virtual Mic | {} frames | peak {:.1} dBFS",
            self.frames_received(),
            self.peak_dbfs()
        )
    }
}

/// Live WASAPI render sink writing 48 kHz stereo `f32` PCM into a virtual audio cable.
pub struct WasapiVirtualMicSink {
    device_name: String,
    ring: Arc<AudioJitterBuffer>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiVirtualMicSink {
    pub fn open(device_id: &str, device_name: String) -> Result<Self> {
        let muted = Arc::new(AtomicBool::new(false));
        let ring = Arc::new(AudioJitterBuffer::new(muted));
        let stop = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        let id_owned = device_id.to_string();
        let ring_bg = Arc::clone(&ring);
        let stop_bg = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("reach-host-vmic".into())
            .spawn(move || {
                let (client, render, buf_frames) = match unsafe { open_render_by_id(&id_owned) } {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut scratch = Vec::with_capacity((buf_frames as usize).max(FRAME_SAMPLES) * CHANNELS);
                while !stop_bg.load(Ordering::Relaxed) {
                    unsafe {
                        let Ok(pad) = client.GetCurrentPadding() else {
                            break;
                        };
                        let avail = buf_frames.saturating_sub(pad) as usize;
                        if avail > 0 {
                            let need = avail * CHANNELS;
                            scratch.resize(need, 0.0);
                            ring_bg.pull_into(&mut scratch);
                            if let Ok(ptr) = render.GetBuffer(avail as u32) {
                                std::ptr::copy_nonoverlapping(
                                    scratch.as_ptr(),
                                    ptr as *mut f32,
                                    need,
                                );
                                let _ = render.ReleaseBuffer(avail as u32, 0);
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            })?;

        ready_rx.recv().context("WASAPI virtual mic thread exited")??;
        Ok(Self {
            device_name,
            ring,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for WasapiVirtualMicSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl VirtualMicSink for WasapiVirtualMicSink {
    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn is_available(&self) -> bool {
        true
    }

    fn push_stereo_pcm(&self, stereo_f32: &[f32]) {
        self.ring.push_samples(stereo_f32);
    }

    fn stats_label(&self) -> String {
        format!(
            "{} | buf {:.1}ms tgt {:.0}ms xrun={}",
            self.device_name,
            self.ring.buffered_ms(),
            self.ring.target_ms(),
            self.ring.underruns()
        )
    }
}

unsafe fn open_render_by_id(device_id: &str) -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator)")?;
    let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
    let device = enumerator
        .GetDevice(PCWSTR(wide.as_ptr()))
        .context("IMMDeviceEnumerator::GetDevice")?;
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .context("Activate virtual mic IAudioClient")?;
    let fmt = make_f32_stereo_format();
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 250_000, 0, &fmt, None)
        .context("IAudioClient::Initialize(virtual mic)")?;
    let buf_frames = client.GetBufferSize()?;
    let render: IAudioRenderClient = client
        .GetService()
        .context("GetService(IAudioRenderClient)")?;
    client.Start().context("virtual mic Start")?;
    Ok((client, render, buf_frames))
}

/// Open the configured or auto-detected virtual mic sink for a live session.
pub fn open_configured_virtual_mic(preferred_device_id: &str) -> Arc<dyn VirtualMicSink> {
    let probe = probe_virtual_mic(preferred_device_id);
    if let Some(id) = probe.selected_id {
        match WasapiVirtualMicSink::open(&id, probe.selected_name.clone()) {
            Ok(sink) => {
                tracing::info!("opened host virtual mic sink: {}", probe.selected_name);
                return Arc::new(sink);
            }
            Err(e) => {
                let msg = format!("Failed to open '{}': {e:#}", probe.selected_name);
                tracing::warn!("{msg}");
                return Arc::new(UnavailableVirtualMicSink::new(msg));
            }
        }
    }
    Arc::new(UnavailableVirtualMicSink::new(probe.summary))
}

/// Host-side Opus mic decoder + telemetry wrapper driving a [`VirtualMicSink`].
pub struct HostMicRouter {
    decoder: MicOpusDecoder,
    sink: Arc<dyn VirtualMicSink>,
    pcm_scratch: Vec<f32>,
    pkts_rx: u64,
    bytes_rx: u64,
    peak_dbfs: f32,
}

impl HostMicRouter {
    pub fn new(sink: Arc<dyn VirtualMicSink>) -> Result<Self> {
        Ok(Self {
            decoder: MicOpusDecoder::new()?,
            sink,
            pcm_scratch: Vec::with_capacity(FRAME_SAMPLES * CHANNELS * 4),
            pkts_rx: 0,
            bytes_rx: 0,
            peak_dbfs: -120.0,
        })
    }

    pub fn on_datagram(&mut self, seq: u32, opus_bytes: &[u8]) {
        self.pcm_scratch.clear();
        if self
            .decoder
            .decode_packet_stereo(seq, opus_bytes, &mut self.pcm_scratch)
            .is_ok()
            && !self.pcm_scratch.is_empty()
        {
            self.pkts_rx += 1;
            self.bytes_rx += opus_bytes.len() as u64;
            self.peak_dbfs = self.peak_dbfs.max(peak_dbfs(&self.pcm_scratch));
            self.sink.push_stereo_pcm(&self.pcm_scratch);
        }
    }

    pub fn status_line(&mut self) -> String {
        let line = format!(
            "Virtual Mic -> {} | {} pkts | peak {:.1} dBFS",
            self.sink.stats_label(),
            self.pkts_rx,
            self.peak_dbfs
        );
        self.peak_dbfs = -120.0;
        line
    }
}

/// Thread-safe handle shared between `ctrl_task` and `dgram_task`.
pub type HostMicHandle = Arc<Mutex<Option<HostMicRouter>>>;

#[cfg(test)]
mod tests {
    use super::*;
    use reach_media::audio::{MicOpusEncoder, MIC_BITRATE_BPS, MIC_SAMPLE_RATE};

    #[test]
    fn virtual_cable_name_matcher_recognizes_common_drivers() {
        assert!(is_virtual_cable_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual_cable_name("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual_cable_name("Line 1 (Virtual Audio Cable)"));
        assert!(!is_virtual_cable_name("Speakers (Realtek(R) Audio)"));
    }

    #[test]
    fn host_mic_router_decodes_opus_into_mock_sink() {
        let mock = Arc::new(MockVirtualMicSink::new());
        let mut router = HostMicRouter::new(mock.clone()).unwrap();
        let mut enc = MicOpusEncoder::new(MIC_BITRATE_BPS).unwrap();

        let mono: Vec<f32> = (0..2400)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / MIC_SAMPLE_RATE as f32)).sin() * 0.4)
            .collect();
        let mut seq = 0u32;
        enc.push_and_encode(&mono, |pkt| {
            router.on_datagram(seq, pkt);
            seq += 1;
        })
        .unwrap();

        assert_eq!(mock.frames_received(), 2400);
        assert!(mock.peak_dbfs() > -12.0, "peak={}", mock.peak_dbfs());
    }
}
