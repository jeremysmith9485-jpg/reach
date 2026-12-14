//! Real-time delay-based adaptive bitrate (ABR), adaptive FEC, and network impairment simulator.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct AbrConfig {
    pub min_bps: u64,
    pub max_bps: u64,
    pub initial_bps: u64,
}

impl Default for AbrConfig {
    fn default() -> Self {
        Self {
            min_bps: 3_000_000,
            max_bps: 30_000_000,
            initial_bps: 30_000_000,
        }
    }
}

/// Delay- + loss-driven bitrate controller tuned for interactive game streaming.
///
/// Reacts quickly to send-buffer backpressure, receiver keyframe loss reports, or
/// queueing delay spikes (`smoothed_rtt - min_rtt`), and ramps bitrate smoothly back up
/// while decaying FEC parity overhead once the path is clear.
pub struct AbrController {
    cfg: AbrConfig,
    current_bps: u64,
    fec_parity_permille: u16,
    min_rtt_ms: Option<f64>,
    smoothed_rtt_ms: Option<f64>,
    bp_drops_window: u64,
    kf_reqs_window: u64,
    last_decrease: Instant,
    last_increase: Instant,
    state_label: &'static str,
}

impl AbrController {
    pub fn new(cfg: AbrConfig) -> Self {
        let now = Instant::now();
        let initial = cfg.initial_bps.clamp(cfg.min_bps, cfg.max_bps);
        Self {
            cfg,
            current_bps: initial,
            fec_parity_permille: 100,
            min_rtt_ms: None,
            smoothed_rtt_ms: None,
            bp_drops_window: 0,
            kf_reqs_window: 0,
            last_decrease: now - Duration::from_secs(10),
            last_increase: now,
            state_label: "steady",
        }
    }

    pub fn current_bps(&self) -> u64 {
        self.current_bps
    }

    pub fn set_max_bps(&mut self, max_bps: u64) {
        self.cfg.max_bps = max_bps.max(self.cfg.min_bps);
        self.current_bps = self.current_bps.min(self.cfg.max_bps);
    }

    pub fn fec_parity_permille(&self) -> u16 {
        self.fec_parity_permille
    }

    pub fn state_label(&self) -> &'static str {
        self.state_label
    }

    pub fn queue_delay_ms(&self) -> f64 {
        match (self.smoothed_rtt_ms, self.min_rtt_ms) {
            (Some(s), Some(m)) => (s - m).max(0.0),
            _ => 0.0,
        }
    }

    pub fn on_rtt_ms(&mut self, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        let min = match self.min_rtt_ms {
            Some(prev) => prev.min(rtt_ms),
            None => rtt_ms,
        };
        self.min_rtt_ms = Some(min);
        self.smoothed_rtt_ms = Some(match self.smoothed_rtt_ms {
            Some(prev) => prev * 0.75 + rtt_ms * 0.25,
            None => rtt_ms,
        });
    }

    pub fn on_backpressure_drop(&mut self) {
        self.bp_drops_window += 1;
    }

    pub fn on_keyframe_request(&mut self) {
        self.kf_reqs_window += 1;
    }

    /// Evaluate once per control tick; returns `Some(new_bps)` when the encoder bitrate should update.
    pub fn tick(&mut self, now: Instant) -> Option<u64> {
        let qdelay = self.queue_delay_ms();
        let loss_signal = self.bp_drops_window > 0 || self.kf_reqs_window > 0;
        let delay_signal = qdelay > 30.0;

        if loss_signal || delay_signal {
            if now.duration_since(self.last_decrease) >= Duration::from_millis(900) {
                let prev = self.current_bps;
                let factor = if self.bp_drops_window > 0 { 70 } else { 80 };
                self.current_bps = (self.current_bps * factor / 100).max(self.cfg.min_bps);
                if loss_signal {
                    self.fec_parity_permille = (self.fec_parity_permille + 50).min(250);
                }
                self.last_decrease = now;
                self.last_increase = now;
                self.bp_drops_window = 0;
                self.kf_reqs_window = 0;
                self.state_label = if loss_signal { "loss-backoff" } else { "delay-backoff" };
                if prev != self.current_bps {
                    return Some(self.current_bps);
                }
            }
            return None;
        }

        // Healthy path: hold briefly after backoff, then probe upward every ~1s.
        if now.duration_since(self.last_decrease) >= Duration::from_secs(2)
            && now.duration_since(self.last_increase) >= Duration::from_secs(1)
            && qdelay < 15.0
        {
            self.last_increase = now;
            self.fec_parity_permille = self.fec_parity_permille.saturating_sub(25).max(100);
            let prev = self.current_bps;
            if self.current_bps < self.cfg.max_bps {
                let step = (self.current_bps / 15).max(1_000_000);
                self.current_bps = (self.current_bps + step).min(self.cfg.max_bps);
                self.state_label = if self.current_bps == self.cfg.max_bps {
                    "max"
                } else {
                    "recovering"
                };
                if self.current_bps.abs_diff(prev) >= 500_000 || self.current_bps == self.cfg.max_bps
                {
                    return Some(self.current_bps);
                }
            } else {
                self.state_label = "steady";
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImpairmentConfig {
    pub loss_permille: u16,
    pub extra_latency_ms: u32,
    pub bandwidth_cap_kbps: u32,
}

/// Token-bucket + deterministic xorshift64 packet dropper for testing FEC & ABR offline or in loopback.
pub struct NetImpairment {
    cfg: ImpairmentConfig,
    rng: u64,
    tokens_bytes: f64,
    last_refill: Instant,
    pub dropped_loss: u64,
    pub dropped_cap: u64,
}

impl NetImpairment {
    pub fn new(cfg: ImpairmentConfig) -> Self {
        Self::with_seed(cfg, 0x5EED_CAFE_BABE_1337)
    }

    pub fn with_seed(cfg: ImpairmentConfig, seed: u64) -> Self {
        let cap_bytes_s = (cfg.bandwidth_cap_kbps as f64) * 1000.0 / 8.0;
        Self {
            cfg,
            rng: seed.max(1),
            tokens_bytes: (cap_bytes_s * 0.1).max(64_000.0),
            last_refill: Instant::now(),
            dropped_loss: 0,
            dropped_cap: 0,
        }
    }

    pub fn extra_latency_ms(&self) -> u32 {
        self.cfg.extra_latency_ms
    }

    fn next_u32(&mut self) -> u32 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 32) as u32
    }

    /// Returns `true` if the outbound packet of `bytes` size should be dropped.
    pub fn should_drop(&mut self, bytes: usize, now: Instant) -> bool {
        if self.cfg.bandwidth_cap_kbps > 0 {
            let dt = now.duration_since(self.last_refill).as_secs_f64();
            self.last_refill = now;
            let rate_bytes_s = (self.cfg.bandwidth_cap_kbps as f64) * 1000.0 / 8.0;
            let burst_cap = (rate_bytes_s * 0.08).max(16_384.0);
            self.tokens_bytes = (self.tokens_bytes + dt * rate_bytes_s).min(burst_cap);
            if self.tokens_bytes < bytes as f64 {
                self.dropped_cap += 1;
                return true;
            }
            self.tokens_bytes -= bytes as f64;
        }
        if self.cfg.loss_permille > 0 {
            let roll = (self.next_u32() % 1000) as u16;
            if roll < self.cfg.loss_permille {
                self.dropped_loss += 1;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_on_backpressure_and_raises_fec() {
        let mut abr = AbrController::new(AbrConfig::default());
        let t0 = Instant::now();
        abr.on_backpressure_drop();
        let next = abr.tick(t0).expect("should back off");
        assert!(next < 30_000_000);
        assert_eq!(abr.fec_parity_permille(), 150);
    }

    #[test]
    fn backs_off_on_queueing_delay_spike() {
        let mut abr = AbrController::new(AbrConfig::default());
        let t0 = Instant::now();
        abr.on_rtt_ms(2.0);
        for _ in 0..8 {
            abr.on_rtt_ms(40.0);
        }
        let next = abr.tick(t0).expect("should detect queueing delay");
        assert!(next < 30_000_000);
        assert_eq!(abr.state_label(), "delay-backoff");
    }

    #[test]
    fn recovers_bitrate_when_network_clears() {
        let mut abr = AbrController::new(AbrConfig::default());
        let t0 = Instant::now();
        abr.on_rtt_ms(2.0);
        abr.on_backpressure_drop();
        let reduced = abr.tick(t0).unwrap();

        let mut cur = reduced;
        for step in 2..=10 {
            abr.on_rtt_ms(2.0);
            if let Some(v) = abr.tick(t0 + Duration::from_secs(step)) {
                cur = v;
            }
        }
        assert!(cur > reduced, "expected recovery above {reduced}, got {cur}");
        assert_eq!(abr.fec_parity_permille(), 100);
    }

    #[test]
    fn impairment_drops_at_configured_rate_and_caps_bandwidth() {
        let t0 = Instant::now();
        let mut sim = NetImpairment::new(ImpairmentConfig {
            loss_permille: 100, // 10%
            extra_latency_ms: 0,
            bandwidth_cap_kbps: 0,
        });
        let mut dropped = 0u32;
        for _ in 0..2000 {
            if sim.should_drop(1000, t0) {
                dropped += 1;
            }
        }
        assert!((140..=260).contains(&dropped), "dropped={dropped}");

        let mut capped = NetImpairment::new(ImpairmentConfig {
            loss_permille: 0,
            extra_latency_ms: 0,
            bandwidth_cap_kbps: 800, // 100 KB/s
        });
        for _ in 0..500 {
            let _ = capped.should_drop(1200, t0);
        }
        assert!(capped.dropped_cap > 400);
    }
}
