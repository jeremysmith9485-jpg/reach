//! Linux PipeWire low-latency audio output via runtime-loaded `libpipewire-0.3.so.0`.

use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use reach_media::audio::{
    AudioJitterBuffer, AudioOpusDecoder, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE,
};

#[repr(C)]
struct ReachPwStream {
    _private: [u8; 0],
}

type PwAudioCb = unsafe extern "C" fn(user_data: *mut c_void, out: *mut f32, frames: u32);

unsafe extern "C" {
    fn reach_pw_probe(out_buf: *mut c_char, out_len: usize) -> i32;
    fn reach_pw_stream_open(
        sample_rate: u32,
        channels: u32,
        quantum_frames: u32,
        cb: PwAudioCb,
        user_data: *mut c_void,
        err_buf: *mut c_char,
        err_len: usize,
    ) -> *mut ReachPwStream;
    fn reach_pw_stream_close(s: *mut ReachPwStream);
}

pub fn probe_pipewire() -> String {
    let mut buf = [0i8; 256];
    let rc = unsafe { reach_pw_probe(buf.as_mut_ptr().cast::<c_char>(), buf.len()) };
    let msg = unsafe { CStr::from_ptr(buf.as_ptr().cast::<c_char>()) }
        .to_string_lossy()
        .into_owned();

    let remote_name = std::env::var("PIPEWIRE_REMOTE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "pipewire-0".into());
    let sock_status = match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => {
            let p = PathBuf::from(dir).join(&remote_name);
            if p.exists() {
                format!("socket={}", p.display())
            } else {
                format!("socket_missing={} (normal headless)", p.display())
            }
        }
        None => "XDG_RUNTIME_DIR unset (headless)".into(),
    };

    if rc == 0 {
        format!("PipeWire runtime: libpipewire {msg} | {sock_status} | target=48kHz/2ch/5ms")
    } else {
        format!("PipeWire runtime unavailable: {msg} | {sock_status}")
    }
}

unsafe extern "C" fn pw_audio_cb(user_data: *mut c_void, out: *mut f32, frames: u32) {
    if user_data.is_null()
        || out.is_null()
        || frames == 0
        || (out as usize) % std::mem::align_of::<f32>() != 0
    {
        return;
    }
    unsafe {
        let jb = &*(user_data as *const AudioJitterBuffer);
        let len = (frames as usize).saturating_mul(CHANNELS);
        let slice = std::slice::from_raw_parts_mut(out, len);
        jb.pull_into(slice);
    }
}

pub struct PipeWireAudioStats {
    pub active: bool,
    pub muted: bool,
    pub label: String,
    pub buffer_ms: f64,
    pub target_ms: f64,
    pub underruns: u64,
}

pub struct PipeWireAudioOutput {
    enabled: bool,
    decoder: Option<AudioOpusDecoder>,
    pcm_scratch: Vec<f32>,
    ring: Arc<AudioJitterBuffer>,
    ring_ptr: Option<*const AudioJitterBuffer>,
    stream: Option<NonNull<ReachPwStream>>,
    mode_label: String,
}

// SAFETY: Owned exclusively on the Linux client RX path; Drop stops the PipeWire thread loop
// before freeing the stream or reclaiming `ring_ptr`.
unsafe impl Send for PipeWireAudioOutput {}

impl PipeWireAudioOutput {
    pub fn open(enabled: bool, muted: Arc<AtomicBool>) -> Self {
        let ring = Arc::new(AudioJitterBuffer::new(muted));
        if !enabled {
            return Self {
                enabled: false,
                decoder: None,
                pcm_scratch: Vec::new(),
                ring,
                ring_ptr: None,
                stream: None,
                mode_label: "Off".into(),
            };
        }

        let decoder = match AudioOpusDecoder::new() {
            Ok(d) => Some(d),
            Err(e) => {
                tracing::warn!("Linux Opus decoder init failed: {e:#}");
                None
            }
        };

        let mut err = [0i8; 256];
        let ring_ptr = Arc::into_raw(Arc::clone(&ring));
        let raw_stream = unsafe {
            reach_pw_stream_open(
                SAMPLE_RATE,
                CHANNELS as u32,
                FRAME_SAMPLES as u32,
                pw_audio_cb,
                ring_ptr as *mut c_void,
                err.as_mut_ptr().cast::<c_char>(),
                err.len(),
            )
        };

        if let Some(stream) = NonNull::new(raw_stream) {
            tracing::info!("Linux PipeWire low-latency 48kHz/2ch (5ms quantum) audio output active");
            Self {
                enabled: true,
                decoder,
                pcm_scratch: Vec::with_capacity(FRAME_SAMPLES * CHANNELS * 4),
                ring,
                ring_ptr: Some(ring_ptr),
                stream: Some(stream),
                mode_label: "PipeWire 48kHz".into(),
            }
        } else {
            // Stream never started, so callback was never armed: reclaim raw Arc safely now.
            unsafe { drop(Arc::from_raw(ring_ptr)) };
            let err_str = unsafe { CStr::from_ptr(err.as_ptr().cast::<c_char>()) }
                .to_string_lossy()
                .into_owned();
            tracing::warn!("PipeWire audio open failed: {err_str}");
            Self {
                enabled: true,
                decoder,
                pcm_scratch: Vec::new(),
                ring,
                ring_ptr: None,
                stream: None,
                mode_label: format!("PipeWire err ({err_str})"),
            }
        }
    }

    pub fn push_opus(&mut self, seq: u32, opus_bytes: &[u8]) {
        if !self.enabled {
            return;
        }
        let Some(dec) = self.decoder.as_mut() else {
            return;
        };
        self.pcm_scratch.clear();
        if dec.decode_packet(seq, opus_bytes, &mut self.pcm_scratch).is_ok()
            && !self.pcm_scratch.is_empty()
        {
            self.ring.push_samples(&self.pcm_scratch);
        }
    }

    pub fn stats(&self) -> PipeWireAudioStats {
        let active = self.enabled && self.stream.is_some();
        let buf_ms = self.ring.buffered_ms();
        let tgt_ms = self.ring.target_ms();
        let xruns = self.ring.underruns();
        let muted = self.ring.is_muted();

        let label = if !self.enabled {
            "Off".into()
        } else if !active {
            self.mode_label.clone()
        } else if muted {
            format!("PipeWire 48kHz [MUTED] | buf={buf_ms:.1}ms tgt={tgt_ms:.0}ms xrun={xruns}")
        } else {
            format!("PipeWire 48kHz | buf={buf_ms:.1}ms tgt={tgt_ms:.0}ms xrun={xruns}")
        };

        PipeWireAudioStats {
            active,
            muted,
            label,
            buffer_ms: buf_ms,
            target_ms: tgt_ms,
            underruns: xruns,
        }
    }

    pub fn summary_label(&self) -> String {
        self.stats().label
    }
}

impl Drop for PipeWireAudioOutput {
    fn drop(&mut self) {
        if let Some(stream) = self.stream.take() {
            unsafe {
                // Blocks until pw_thread_loop_stop finishes, so pw_audio_cb can never fire after.
                reach_pw_stream_close(stream.as_ptr());
            }
        }
        if let Some(ptr) = self.ring_ptr.take() {
            unsafe {
                drop(Arc::from_raw(ptr));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_probe_and_open_do_not_crash() {
        let probe = probe_pipewire();
        assert!(!probe.is_empty());

        let muted = Arc::new(AtomicBool::new(false));
        let mut out = PipeWireAudioOutput::open(true, muted);
        let _ = out.summary_label();
        out.push_opus(0, &[]);
        drop(out);
    }
}
