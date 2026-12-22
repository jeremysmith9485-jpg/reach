#![allow(unsafe_op_in_unsafe_fn)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use eframe::egui;
use hdrhistogram::Histogram;
use iroh::endpoint::Connection;
use reach_media::audio::{
    decay_meter_permille, peak_dbfs, smooth_meter_permille, AudioOpusDecoder, AudioOpusEncoder,
    MicOpusEncoder, CHANNELS, MIC_BITRATE_BPS, MIC_CHANNELS, MIC_FRAME_SAMPLES, MIC_SAMPLE_RATE,
    SAMPLE_RATE,
};
use reach_proto::datagram::{AudioHeader, MicAudioHeader};
use serde::{Deserialize, Serialize};
use windows::core::{GUID, HRESULT, PCWSTR};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

use crate::state::SharedHandle;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Cap speaker playback jitter buffer at 40 ms so latency stays bounded.
const MAX_PLAYBACK_SAMPLES: usize = (SAMPLE_RATE as usize * CHANNELS) / 25;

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

pub struct WasapiLoopback {
    _client: IAudioClient,
    capture: IAudioCaptureClient,
    pub buffer_frames: u32,
}

impl WasapiLoopback {
    pub fn open() -> Result<Self> {
        Self::open_device(None)
    }

    pub fn open_device(device_id: Option<&str>) -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("CoCreateInstance(MMDeviceEnumerator)")?;
            let device = match device_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(id) => {
                    let wide_id: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    match enumerator.GetDevice(PCWSTR(wide_id.as_ptr())) {
                        Ok(dev) => dev,
                        Err(e) => {
                            tracing::warn!(
                                "WASAPI GetDevice({id}) failed ({e:#}); falling back to default render endpoint"
                            );
                            enumerator
                                .GetDefaultAudioEndpoint(eRender, eConsole)
                                .context("GetDefaultAudioEndpoint(eRender)")?
                        }
                    }
                }
                None => enumerator
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .context("GetDefaultAudioEndpoint(eRender)")?,
            };
            let client: IAudioClient =
                device.Activate(CLSCTX_ALL, None).context("Activate IAudioClient")?;

            let fmt = make_f32_stereo_format();
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 250_000, 0, &fmt, None)
                .context("IAudioClient::Initialize(loopback)")?;
            let buffer_frames = client.GetBufferSize().unwrap_or(0);
            let capture: IAudioCaptureClient =
                client.GetService().context("GetService(IAudioCaptureClient)")?;
            client.Start().context("IAudioClient::Start")?;
            Ok(Self { _client: client, capture, buffer_frames })
        }
    }

    pub fn read_available(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        let mut total_frames = 0usize;
        unsafe {
            loop {
                let next = self.capture.GetNextPacketSize()?;
                if next == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)?;
                let n_samples = frames as usize * CHANNELS;
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                    out.resize(out.len() + n_samples, 0.0);
                } else {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, n_samples);
                    out.extend_from_slice(slice);
                }
                total_frames += frames as usize;
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(total_frames)
    }
}

pub struct WasapiPlayer {
    queue: Arc<Mutex<VecDeque<f32>>>,
    muted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WasapiPlayer {
    pub fn start(muted_initial: bool) -> Result<Self> {
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_PLAYBACK_SAMPLES)));
        let muted = Arc::new(AtomicBool::new(muted_initial));
        let stop = Arc::new(AtomicBool::new(false));

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let q_c = queue.clone();
        let m_c = muted.clone();
        let s_c = stop.clone();

        let thread = std::thread::Builder::new()
            .name("reach-wasapi-render".into())
            .spawn(move || {
                let init = unsafe { init_render_client() };
                let (client, render, buf_frames) = match init {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut scratch = Vec::with_capacity(buf_frames as usize * CHANNELS);
                while !s_c.load(Ordering::Relaxed) {
                    unsafe {
                        let Ok(pad) = client.GetCurrentPadding() else { break };
                        let avail = buf_frames.saturating_sub(pad) as usize;
                        if avail > 0 {
                            let need = avail * CHANNELS;
                            scratch.clear();
                            if m_c.load(Ordering::Relaxed) {
                                scratch.resize(need, 0.0);
                                if let Ok(mut q) = q_c.lock() {
                                    let drop_n = need.min(q.len());
                                    q.drain(..drop_n);
                                }
                            } else if let Ok(mut q) = q_c.lock() {
                                let take = need.min(q.len());
                                scratch.extend(q.drain(..take));
                                if scratch.len() < need {
                                    scratch.resize(need, 0.0);
                                }
                            } else {
                                scratch.resize(need, 0.0);
                            }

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

        ready_rx.recv().context("WASAPI render thread exited")??;
        Ok(Self { queue, muted, stop, thread: Some(thread) })
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn push_samples(&self, pcm: &[f32]) {
        if let Ok(mut q) = self.queue.lock() {
            q.extend(pcm.iter().copied());
            if q.len() > MAX_PLAYBACK_SAMPLES {
                let drop_n = q.len() - MAX_PLAYBACK_SAMPLES;
                q.drain(..drop_n);
            }
        }
    }
}

impl Drop for WasapiPlayer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn make_f32_mono_mic_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: MIC_CHANNELS as u16,
        nSamplesPerSec: MIC_SAMPLE_RATE,
        nAvgBytesPerSec: MIC_SAMPLE_RATE * MIC_CHANNELS as u32 * 4,
        nBlockAlign: (MIC_CHANNELS * 4) as u16,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

struct WasapiMicStream {
    _client: IAudioClient,
    capture: IAudioCaptureClient,
}

impl WasapiMicStream {
    fn open() -> Result<Self> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .context("CoCreateInstance(MMDeviceEnumerator)")?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eCapture, eCommunications)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eConsole))
                .context("GetDefaultAudioEndpoint(eCapture)")?;
            let client: IAudioClient =
                device.Activate(CLSCTX_ALL, None).context("Activate capture IAudioClient")?;
            let fmt = make_f32_mono_mic_format();
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 250_000, 0, &fmt, None)
                .context("IAudioClient::Initialize(mic)")?;
            let capture: IAudioCaptureClient =
                client.GetService().context("GetService(IAudioCaptureClient mic)")?;
            client.Start().context("IAudioClient::Start(mic)")?;
            Ok(Self { _client: client, capture })
        }
    }

    fn read_available(&mut self, out: &mut Vec<f32>) -> Result<usize> {
        let mut total_frames = 0usize;
        unsafe {
            loop {
                let next = self.capture.GetNextPacketSize()?;
                if next == 0 {
                    break;
                }
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.capture
                    .GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)?;
                let n_samples = frames as usize * MIC_CHANNELS;
                if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                    out.resize(out.len() + n_samples, 0.0);
                } else {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, n_samples);
                    out.extend_from_slice(slice);
                }
                total_frames += frames as usize;
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(total_frames)
    }
}

/// On-demand Windows WASAPI 48 kHz mono microphone -> 5 ms Opus QUIC sender with live level meter.
pub struct WasapiMicInput {
    status: Arc<Mutex<String>>,
    thread: Option<JoinHandle<()>>,
    local_stop: Arc<AtomicBool>,
}

impl WasapiMicInput {
    pub fn start(
        conn: Connection,
        epoch: Instant,
        capture_armed: Arc<AtomicBool>,
        transmitting: Arc<AtomicBool>,
        level_permille: Arc<AtomicU32>,
        session_stop: Arc<AtomicBool>,
    ) -> Self {
        let local_stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new("Mic: OFF".to_string()));
        let status_bg = Arc::clone(&status);
        let stop_bg = Arc::clone(&local_stop);

        let thread = std::thread::Builder::new()
            .name("reach-win-mic-tx".into())
            .spawn(move || {
                let mut stream: Option<WasapiMicStream> = None;
                let mut encoder = match MicOpusEncoder::new(MIC_BITRATE_BPS) {
                    Ok(e) => e,
                    Err(e) => {
                        *status_bg.lock().unwrap() = format!("Mic err: {e}");
                        return;
                    }
                };
                let mut pcm = Vec::with_capacity(MIC_FRAME_SAMPLES * 8);
                let mut dgram = Vec::with_capacity(256);
                let mut seq = 0u32;

                while !stop_bg.load(Ordering::Relaxed) && !session_stop.load(Ordering::Relaxed) {
                    let want = capture_armed.load(Ordering::Acquire);
                    if want && stream.is_none() {
                        match WasapiMicStream::open() {
                            Ok(s) => {
                                tracing::info!("Windows WASAPI 48kHz mono mic capture started");
                                *status_bg.lock().unwrap() = "Mic: ON (WASAPI 48kHz)".into();
                                stream = Some(s);
                            }
                            Err(e) => {
                                tracing::warn!("WASAPI mic open failed: {e:#}");
                                *status_bg.lock().unwrap() = format!("Mic err: {e}");
                                level_permille.store(0, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_millis(300));
                                continue;
                            }
                        }
                    } else if !want && stream.is_some() {
                        drop(stream.take());
                        level_permille.store(0, Ordering::Relaxed);
                        *status_bg.lock().unwrap() = "Mic: OFF".into();
                        tracing::info!("Windows WASAPI mic capture stopped");
                    }

                    if let Some(s) = stream.as_mut() {
                        pcm.clear();
                        match s.read_available(&mut pcm) {
                            Ok(frames) if frames > 0 && !pcm.is_empty() => {
                                let prev_lvl = level_permille.load(Ordering::Relaxed);
                                level_permille.store(
                                    smooth_meter_permille(prev_lvl, &pcm),
                                    Ordering::Relaxed,
                                );
                                if transmitting.load(Ordering::Acquire) {
                                    let _ = encoder.push_and_encode(&pcm, |opus_pkt| {
                                        dgram.clear();
                                        MicAudioHeader {
                                            seq,
                                            capture_ts_us: epoch.elapsed().as_micros() as u64,
                                        }
                                        .encode(opus_pkt, &mut dgram);
                                        let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                                        seq = seq.wrapping_add(1);
                                    });
                                }
                            }
                            Ok(_) => {
                                let prev_lvl = level_permille.load(Ordering::Relaxed);
                                if prev_lvl > 0 {
                                    level_permille
                                        .store(decay_meter_permille(prev_lvl), Ordering::Relaxed);
                                }
                                std::thread::sleep(Duration::from_millis(3));
                            }
                            Err(e) => {
                                tracing::warn!("WASAPI mic read failed ({e:#}); reopening");
                                stream = None;
                                level_permille.store(0, Ordering::Relaxed);
                                std::thread::sleep(Duration::from_millis(200));
                            }
                        }
                    } else {
                        level_permille.store(0, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
                level_permille.store(0, Ordering::Relaxed);
                drop(stream);
            })
            .ok();

        Self {
            status,
            thread,
            local_stop,
        }
    }

    #[allow(dead_code)]
    pub fn status_label(&self) -> String {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| "Mic: OFF".into())
    }
}

impl Drop for WasapiMicInput {
    fn drop(&mut self) {
        self.local_stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe fn init_render_client() -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator)")?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .context("GetDefaultAudioEndpoint(eRender)")?;
    let client: IAudioClient =
        device.Activate(CLSCTX_ALL, None).context("Activate render IAudioClient")?;
    let fmt = make_f32_stereo_format();
    let flags =
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    client
        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 400_000, 0, &fmt, None)
        .context("IAudioClient::Initialize(render)")?;
    let buf_frames = client.GetBufferSize()?;
    let render: IAudioRenderClient =
        client.GetService().context("GetService(IAudioRenderClient)")?;
    client.Start().context("render Start")?;
    Ok((client, render, buf_frames))
}

pub fn probe_endpoint() -> String {
    // Run COM MTA initialization on a worker thread so the main UI thread stays free for OleInitialize (STA).
    std::thread::spawn(|| match WasapiLoopback::open() {
        Ok(lb) => format!(
            "Default Render Loopback (48kHz stereo f32): OK (buffer {} frames)",
            lb.buffer_frames
        ),
        Err(e) => format!("Default Render Loopback: UNAVAILABLE ({e:#})"),
    })
    .join()
    .unwrap_or_else(|_| "Default Render Loopback: probe thread panicked".into())
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SilentSinkProbe {
    pub available: bool,
    pub selected_id: Option<String>,
    pub selected_name: String,
    pub summary: String,
}

/// Classify whether an active Windows render device can serve as a silent virtual speaker sink
/// while streaming remote audio. Lower return value = higher priority (`Some(1)` beats `Some(2)`).
pub fn classify_silent_sink_priority(
    name: &str,
    device_id: &str,
    virtual_mic_device_id: &str,
) -> Option<u8> {
    if !virtual_mic_device_id.trim().is_empty() && device_id == virtual_mic_device_id.trim() {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains("microphone") || lower.contains("mic ") || lower.ends_with(" mic") {
        return None;
    }
    let preferred = [
        "steam streaming speakers",
        "reach virtual audio",
        "reach virtual speakers",
        "virtual desktop audio",
        "parsec virtual",
        "oculus virtual",
        "sunshine",
        "apollo",
    ];
    if preferred.iter().any(|p| lower.contains(p)) {
        return Some(1);
    }
    let secondary = [
        "vb-audio",
        "cable input",
        "voicemeeter",
        "virtual audio",
        "null audio",
    ];
    if secondary.iter().any(|p| lower.contains(p)) {
        return Some(2);
    }
    None
}

pub fn select_silent_sink<'a>(
    devices: &'a [crate::win::mic::AudioRenderDeviceInfo],
    preferred_id: &str,
    virtual_mic_device_id: &str,
) -> Option<&'a crate::win::mic::AudioRenderDeviceInfo> {
    let pref = preferred_id.trim();
    if !pref.is_empty() {
        return devices.iter().find(|d| d.id == pref);
    }
    devices
        .iter()
        .filter_map(|d| {
            classify_silent_sink_priority(&d.name, &d.id, virtual_mic_device_id)
                .map(|prio| (prio, d))
        })
        .min_by_key(|(prio, _)| *prio)
        .map(|(_, d)| d)
}

pub fn probe_silent_sink(preferred_id: &str, virtual_mic_device_id: &str) -> SilentSinkProbe {
    let devices = crate::win::mic::list_render_devices();
    if let Some(dev) = select_silent_sink(&devices, preferred_id, virtual_mic_device_id) {
        SilentSinkProbe {
            available: true,
            selected_id: Some(dev.id.clone()),
            selected_name: dev.name.clone(),
            summary: format!("Ready ({})", dev.name),
        }
    } else {
        SilentSinkProbe {
            available: false,
            selected_id: None,
            selected_name: String::new(),
            summary: "None detected — install Steam Streaming Speakers or VB-Cable to mute host desk speakers while streaming".into(),
        }
    }
}

const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

#[repr(C)]
struct IPolicyConfigVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    // Slots 3..=12: GetMixFormat .. SetPropertyValue
    _reserved: [usize; 10],
    // Slot 13: SetDefaultEndpoint(PCWSTR device_id, ERole role)
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, u32) -> HRESULT,
}

#[repr(C)]
struct IPolicyConfigRaw {
    vtbl: *const IPolicyConfigVtbl,
}

struct PolicyConfig {
    ptr: *mut c_void,
}

impl PolicyConfig {
    unsafe fn create() -> Result<Self> {
        windows_core::link!(
            "ole32.dll" "system" fn CoCreateInstance(
                rclsid: *const GUID,
                punkouter: *mut c_void,
                dwclscontext: u32,
                riid: *const GUID,
                ppv: *mut *mut c_void,
            ) -> HRESULT
        );
        let mut ptr: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_POLICY_CONFIG_CLIENT,
            std::ptr::null_mut(),
            CLSCTX_ALL.0,
            &IID_IPOLICY_CONFIG,
            &mut ptr,
        );
        if hr.is_err() || ptr.is_null() {
            anyhow::bail!("CoCreateInstance(IPolicyConfig) failed: {hr:?}");
        }
        Ok(Self { ptr })
    }

    unsafe fn set_default_endpoint(&self, device_id: &str, role: ERole) -> Result<()> {
        let wide_id: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        let raw = self.ptr as *mut IPolicyConfigRaw;
        let hr = ((*(*raw).vtbl).set_default_endpoint)(
            self.ptr,
            PCWSTR(wide_id.as_ptr()),
            role.0 as u32,
        );
        if hr.is_err() {
            anyhow::bail!("IPolicyConfig::SetDefaultEndpoint(role={}) failed: {hr:?}", role.0);
        }
        Ok(())
    }
}

impl Drop for PolicyConfig {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let raw = self.ptr as *mut IPolicyConfigRaw;
                ((*(*raw).vtbl).release)(self.ptr);
            }
            self.ptr = std::ptr::null_mut();
        }
    }
}

unsafe fn get_default_render_endpoint_id(role: ERole) -> Option<String> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let device = enumerator.GetDefaultAudioEndpoint(eRender, role).ok()?;
    let id_pwstr = device.GetId().ok()?;
    let id = id_pwstr.to_string().ok();
    CoTaskMemFree(Some(id_pwstr.0.cast()));
    id.filter(|s| !s.trim().is_empty())
}

unsafe fn set_default_render_endpoint_all_roles(device_id: &str) -> Result<()> {
    let pc = PolicyConfig::create()?;
    for role in [eConsole, eMultimedia, eCommunications] {
        pc.set_default_endpoint(device_id, role)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioRestoreState {
    pub console_id: Option<String>,
    pub multimedia_id: Option<String>,
    pub communications_id: Option<String>,
    pub switched_to_id: String,
    pub switched_to_name: String,
}

impl AudioRestoreState {
    pub fn save(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(bytes) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            if std::fs::rename(&tmp, path).is_ok() {
                return;
            }
            let _ = std::fs::remove_file(&tmp);
        }
        let _ = std::fs::write(path, bytes);
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }
}

/// RAII guard that switches Windows default playback to a silent virtual speaker sink during a
/// remote streaming session and always restores the user's real speakers on drop.
pub struct HostAudioMuteGuard {
    restore_path: PathBuf,
    restore_state: Option<AudioRestoreState>,
    capture_device_id: String,
    sink_name: String,
}

impl HostAudioMuteGuard {
    pub fn enter(
        is_service: bool,
        preferred_silent_id: &str,
        virtual_mic_device_id: &str,
    ) -> Result<Option<Self>> {
        let devices = crate::win::mic::list_render_devices();
        let Some(target) = select_silent_sink(&devices, preferred_silent_id, virtual_mic_device_id)
        else {
            tracing::warn!(
                "mute host speakers enabled, but no silent virtual audio sink is installed; streaming default audio without muting desk speakers"
            );
            return Ok(None);
        };
        let target_id = target.id.clone();
        let target_name = target.name.clone();
        let restore_path = crate::identity::audio_restore_path(is_service);

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let console_id = get_default_render_endpoint_id(eConsole);
            if console_id.as_deref() == Some(target_id.as_str()) {
                tracing::info!(
                    "default playback is already on silent sink '{target_name}'; leaving default unchanged"
                );
                return Ok(Some(Self {
                    restore_path,
                    restore_state: None,
                    capture_device_id: target_id,
                    sink_name: target_name,
                }));
            }
            let multimedia_id = get_default_render_endpoint_id(eMultimedia);
            let communications_id = get_default_render_endpoint_id(eCommunications);
            let state = AudioRestoreState {
                console_id,
                multimedia_id,
                communications_id,
                switched_to_id: target_id.clone(),
                switched_to_name: target_name.clone(),
            };
            state.save(&restore_path);
            if let Err(e) = set_default_render_endpoint_all_roles(&target_id) {
                let _ = std::fs::remove_file(&restore_path);
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(60));
            tracing::info!(
                "host speakers muted -> routed playback to silent sink '{target_name}' ({target_id})"
            );
            Ok(Some(Self {
                restore_path,
                restore_state: Some(state),
                capture_device_id: target_id,
                sink_name: target_name,
            }))
        }
    }

    pub fn capture_device_id(&self) -> &str {
        &self.capture_device_id
    }

    pub fn sink_name(&self) -> &str {
        &self.sink_name
    }
}

unsafe fn apply_audio_restore(state: &AudioRestoreState, active_ids: &[String]) {
    let Ok(pc) = PolicyConfig::create() else {
        tracing::warn!("could not create IPolicyConfig to restore host speakers");
        return;
    };
    let pairs = [
        (eConsole, &state.console_id),
        (eMultimedia, &state.multimedia_id),
        (eCommunications, &state.communications_id),
    ];
    for (role, id_opt) in pairs {
        if let Some(id) = id_opt.as_deref() {
            if active_ids.is_empty() || active_ids.iter().any(|a| a == id) {
                if let Err(e) = pc.set_default_endpoint(id, role) {
                    tracing::warn!("restore speaker role {} -> {id} failed: {e:#}", role.0);
                }
            }
        }
    }
}

impl Drop for HostAudioMuteGuard {
    fn drop(&mut self) {
        if let Some(st) = self.restore_state.take() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                apply_audio_restore(&st, &[]);
            }
            let _ = std::fs::remove_file(&self.restore_path);
            tracing::info!("restored host speakers after session");
        }
    }
}

/// Recover host default speakers on startup if a previous Reach session crashed mid-stream.
pub fn restore_pending_audio_if_needed(is_service: bool) {
    let path = crate::identity::audio_restore_path(is_service);
    if !path.exists() {
        return;
    }
    let Some(state) = AudioRestoreState::load(&path) else {
        let _ = std::fs::remove_file(&path);
        return;
    };
    let devices = crate::win::mic::list_render_devices();
    let active_ids: Vec<String> = devices.into_iter().map(|d| d.id).collect();
    let any_exists = [&state.console_id, &state.multimedia_id, &state.communications_id]
        .iter()
        .filter_map(|o| o.as_deref())
        .any(|id| active_ids.iter().any(|a| a == id));
    if any_exists {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            apply_audio_restore(&state, &active_ids);
        }
        tracing::info!("recovered host audio speakers from interrupted session");
    } else {
        tracing::warn!(
            "pending audio restore file found, but saved speaker endpoints are no longer active; cleaning up"
        );
    }
    let _ = std::fs::remove_file(&path);
}

/// Lock the active Windows user workstation.
pub fn lock_workstation() -> Result<()> {
    unsafe { windows::Win32::System::Shutdown::LockWorkStation().context("LockWorkStation") }
}

pub fn spawn_host_audio_thread(
    conn: Connection,
    shared: SharedHandle,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
    capture_device_id: Option<String>,
    muted_sink_label: Option<String>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("reach-host-audio".into())
        .spawn(move || {
            if let Err(e) = host_audio_loop(
                conn,
                shared,
                epoch,
                sess_stop,
                master_stop,
                egui_ctx,
                capture_device_id,
                muted_sink_label,
            ) {
                tracing::warn!("host audio stopped: {e:#}");
            }
        })
        .expect("spawn reach-host-audio")
}

#[allow(clippy::too_many_arguments)]
fn host_audio_loop(
    conn: Connection,
    shared: SharedHandle,
    epoch: Instant,
    sess_stop: Arc<AtomicBool>,
    master_stop: Arc<AtomicBool>,
    egui_ctx: Option<egui::Context>,
    capture_device_id: Option<String>,
    muted_sink_label: Option<String>,
) -> Result<()> {
    let mut loopback = WasapiLoopback::open_device(capture_device_id.as_deref())?;
    let mut encoder = AudioOpusEncoder::new(96_000)?;
    let mut pcm = Vec::with_capacity(4096);
    let mut dgram = Vec::with_capacity(512);
    let mut seq = 0u32;
    let mut pkts_1s = 0u64;
    let mut bytes_1s = 0u64;
    let mut peak = -120.0f32;
    let mut last_rep = Instant::now();

    tracing::info!("host WASAPI loopback -> Opus 5ms stream active");

    while !sess_stop.load(Ordering::Relaxed) && !master_stop.load(Ordering::Relaxed) {
        pcm.clear();
        let frames = loopback.read_available(&mut pcm)?;
        if frames > 0 {
            peak = peak.max(peak_dbfs(&pcm));
            encoder.push_and_encode(&pcm, |opus_pkt| {
                dgram.clear();
                AudioHeader {
                    seq,
                    capture_ts_us: epoch.elapsed().as_micros() as u64,
                }
                .encode(opus_pkt, &mut dgram);
                let _ = conn.send_datagram(Bytes::copy_from_slice(&dgram));
                seq = seq.wrapping_add(1);
                pkts_1s += 1;
                bytes_1s += dgram.len() as u64;
            })?;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }

        if last_rep.elapsed() >= Duration::from_secs(1) {
            let kbps = bytes_1s as f64 * 8.0 / 1e3 / last_rep.elapsed().as_secs_f64();
            let line = match &muted_sink_label {
                Some(name) => format!(
                    "Opus 5ms 48kHz stereo | {pkts_1s} pkt/s | {kbps:.0} kbps | peak {peak:.1} dBFS | Host Speakers Muted ({name})"
                ),
                None => format!(
                    "Opus 5ms 48kHz stereo | {pkts_1s} pkt/s | {kbps:.0} kbps | peak {peak:.1} dBFS"
                ),
            };
            reach_log::set_section("Live Host Audio", &line);
            if let Ok(mut g) = shared.lock() {
                g.host_audio_stats = line;
            }
            if let Some(c) = egui_ctx.as_ref() {
                c.request_repaint();
            }
            pkts_1s = 0;
            bytes_1s = 0;
            peak = -120.0;
            last_rep = Instant::now();
        }
    }
    Ok(())
}

/// 3-second local WASAPI playback -> loopback -> Opus 5 ms encode/decode self-test.
pub fn run_audio_diagnostic(dur: Duration) -> Result<String> {
    let player = WasapiPlayer::start(false)?;
    let mut loopback = WasapiLoopback::open()?;
    let mut encoder = AudioOpusEncoder::new(96_000)?;
    let mut decoder = AudioOpusDecoder::new()?;

    // Feed a quiet -26 dBFS chord for 400ms, then ultra-quiet keepalive so WASAPI doesn't sleep.
    let total_samples = (SAMPLE_RATE as f64 * dur.as_secs_f64()) as usize;
    let mut chunk = Vec::with_capacity(480 * CHANNELS);
    let mut pcm = Vec::with_capacity(4096);
    let mut decoded = Vec::with_capacity(2048);
    let mut h_enc = Histogram::<u64>::new_with_bounds(1, 1_000_000, 3)?;
    let mut h_dec = Histogram::<u64>::new_with_bounds(1, 1_000_000, 3)?;
    let mut packets = 0u64;
    let mut packet_bytes = 0u64;
    let mut seq = 0u32;
    let mut peak = -120.0f32;

    let start = Instant::now();
    let mut pushed = 0usize;
    while start.elapsed() < dur {
        while pushed < total_samples && start.elapsed().as_secs_f64() * SAMPLE_RATE as f64 + 1920.0 > pushed as f64 {
            chunk.clear();
            let amp = if pushed < (SAMPLE_RATE as usize * 4 / 10) { 0.05f32 } else { 0.002f32 };
            for i in 0..480 {
                let t = (pushed + i) as f32 / SAMPLE_RATE as f32;
                let s = ((2.0 * std::f32::consts::PI * 440.0 * t).sin()
                    + (2.0 * std::f32::consts::PI * 554.37 * t).sin())
                    * 0.5
                    * amp;
                chunk.push(s);
                chunk.push(s);
            }
            player.push_samples(&chunk);
            pushed += 480;
        }

        pcm.clear();
        if loopback.read_available(&mut pcm)? > 0 {
            let t0 = Instant::now();
            encoder.push_and_encode(&pcm, |pkt| {
                let _ = h_enc.record(t0.elapsed().as_micros().max(1) as u64);
                let t1 = Instant::now();
                decoded.clear();
                if decoder.decode_packet(seq, pkt, &mut decoded).is_ok() {
                    let _ = h_dec.record(t1.elapsed().as_micros().max(1) as u64);
                    peak = peak.max(peak_dbfs(&decoded));
                }
                seq = seq.wrapping_add(1);
                packets += 1;
                packet_bytes += pkt.len() as u64;
            })?;
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    let avg_bytes = if packets > 0 { packet_bytes as f64 / packets as f64 } else { 0.0 };
    let line = format!(
        "WASAPI Loopback -> Opus 5ms -> Decode ({:.1}s): {packets} pkts ({:.1} pkt/s), avg {avg_bytes:.0} B/pkt | enc p50 {:.2}ms | dec p50 {:.2}ms | peak {peak:.1} dBFS",
        dur.as_secs_f64(),
        packets as f64 / dur.as_secs_f64().max(0.1),
        h_enc.value_at_quantile(0.5) as f64 / 1e3,
        h_dec.value_at_quantile(0.5) as f64 / 1e3,
    );
    reach_log::set_section("Windows Audio & Opus Diagnostic", &line);
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::mic::AudioRenderDeviceInfo;

    #[test]
    fn silent_sink_classifier_prefers_streaming_speakers_and_skips_mics() {
        assert_eq!(
            classify_silent_sink_priority("Speakers (Steam Streaming Speakers)", "id-1", ""),
            Some(1)
        );
        assert_eq!(
            classify_silent_sink_priority("Reach Virtual Audio", "id-2", ""),
            Some(1)
        );
        assert_eq!(
            classify_silent_sink_priority("CABLE Input (VB-Audio Virtual Cable)", "id-3", ""),
            Some(2)
        );
        assert_eq!(
            classify_silent_sink_priority("Speakers (Steam Streaming Microphone)", "id-4", ""),
            None
        );
        assert_eq!(
            classify_silent_sink_priority("CABLE Input (VB-Audio Virtual Cable)", "mic-id", "mic-id"),
            None
        );
        assert_eq!(
            classify_silent_sink_priority("Speakers (Realtek(R) Audio)", "id-5", ""),
            None
        );
    }

    #[test]
    fn select_silent_sink_respects_preference_and_avoids_virtual_mic_collision() {
        let devices = vec![
            AudioRenderDeviceInfo {
                id: "realtek".into(),
                name: "Speakers (Realtek(R) Audio)".into(),
                is_virtual_cable: false,
            },
            AudioRenderDeviceInfo {
                id: "vb".into(),
                name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                is_virtual_cable: true,
            },
            AudioRenderDeviceInfo {
                id: "steam".into(),
                name: "Speakers (Steam Streaming Speakers)".into(),
                is_virtual_cable: false,
            },
        ];

        assert_eq!(select_silent_sink(&devices, "", "vb").map(|d| d.id.as_str()), Some("steam"));
        assert_eq!(select_silent_sink(&devices, "", "steam").map(|d| d.id.as_str()), Some("vb"));
        assert_eq!(select_silent_sink(&devices, "realtek", "").map(|d| d.id.as_str()), Some("realtek"));
        assert_eq!(select_silent_sink(&devices, "missing", "").map(|d| d.id.as_str()), None);
    }

    #[test]
    fn audio_restore_state_roundtrip_and_cleanup() {
        let dir = std::env::temp_dir().join(format!("reach-audio-restore-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("audio_restore.json");

        assert_eq!(AudioRestoreState::load(&path), None);
        let state = AudioRestoreState {
            console_id: Some("{dev-console}".into()),
            multimedia_id: Some("{dev-media}".into()),
            communications_id: Some("{dev-comm}".into()),
            switched_to_id: "{dev-steam}".into(),
            switched_to_name: "Speakers (Steam Streaming Speakers)".into(),
        };
        state.save(&path);
        assert_eq!(AudioRestoreState::load(&path), Some(state));
        let _ = std::fs::remove_file(&path);
        assert_eq!(AudioRestoreState::load(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
