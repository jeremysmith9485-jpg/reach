//! Real-time delay-based adaptive bitrate (ABR), adaptive FEC, and network impairment simulator.

use std::collections::VecDeque;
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
const MIN_RTT_WINDOW: Duration = Duration::from_secs(20);
const MIN_RTT_WINDOW_CAP: usize = 256;
const CONGESTION_CEILING_TTL: Duration = Duration::from_secs(25);
const LAN_CONGESTION_CEILING_TTL: Duration = Duration::from_secs(6);
const STREAM_RESET_GRACE: Duration = Duration::from_millis(300);

/// Compute ABR `(min_bps, max_bps)` bounds for the active client bitrate cap and target FPS.
/// At <= 15 fps (Low Bandwidth mode), caps bitrate to <= 4 Mbps with a 1 Mbps floor.
pub fn effective_bitrate_bounds(client_cap_bps: u64, target_hz: u32) -> (u64, u64) {
    let cap = client_cap_bps.max(1_000_000);
    if target_hz > 0 && target_hz <= 15 {
        let max_bps = cap.min(4_000_000);
        let min_bps = 1_000_000.min(max_bps);
        (min_bps, max_bps)
    } else {
        let max_bps = cap.max(2_000_000);
        let min_bps = 2_000_000.min(max_bps);
        (min_bps, max_bps)
    }
}

/// Safe conservative starting bitrate so the very first IDR keyframe does not immediately
/// saturate Wi-Fi, WAN, or relay links before ABR has observed RTT and loss.
pub fn initial_bitrate_for_bounds(min_bps: u64, max_bps: u64, is_direct_lan: bool) -> u64 {
    let cap = if is_direct_lan { 20_000_000 } else { 10_000_000 };
    max_bps.min(cap).max(min_bps)
}

pub struct AbrController {
    cfg: AbrConfig,
    current_bps: u64,
    fec_parity_permille: u16,
    rtt_window: VecDeque<(Instant, f64)>,
    min_rtt_ms: Option<f64>,
    smoothed_rtt_ms: Option<f64>,
    direct_path: bool,
    resize_grace_until: Option<Instant>,
    bp_drops_window: u64,
    kf_reqs_window: u64,
    consecutive_delay_ticks: u32,
    congestion_bps: Option<u64>,
    last_congestion_at: Instant,
    last_decrease: Instant,
    last_increase: Instant,
    last_fec_decay: Instant,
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
            rtt_window: VecDeque::with_capacity(64),
            min_rtt_ms: None,
            smoothed_rtt_ms: None,
            direct_path: false,
            resize_grace_until: None,
            bp_drops_window: 0,
            kf_reqs_window: 0,
            consecutive_delay_ticks: 0,
            congestion_bps: None,
            last_congestion_at: now - Duration::from_secs(60),
            last_decrease: now - Duration::from_secs(10),
            last_increase: now,
            last_fec_decay: now,
            state_label: "steady",
        }
    }

    pub fn set_direct_path(&mut self, direct: bool) {
        self.direct_path = direct;
    }

    pub fn is_direct_lan(&self) -> bool {
        self.direct_path && self.min_rtt_ms.is_some_and(|m| m < 8.0)
    }

    fn effective_min_bps(&self) -> u64 {
        if self.is_direct_lan() {
            (self.cfg.max_bps * 40 / 100)
                .clamp(self.cfg.min_bps, 12_000_000.min(self.cfg.max_bps))
        } else {
            self.cfg.min_bps
        }
    }

    /// Notify ABR that a new encoder generation / resize / codec switch just occurred.
    /// Absorbs transient IDR keyframe bursts for 300 ms and restores headroom on Direct LAN.
    pub fn notify_stream_reset(&mut self, now: Instant) {
        self.resize_grace_until = Some(now + STREAM_RESET_GRACE);
        self.bp_drops_window = 0;
        self.kf_reqs_window = 0;
        self.consecutive_delay_ticks = 0;
        if self.is_direct_lan() {
            self.congestion_bps = None;
            let floor = (self.cfg.max_bps / 2).max(self.effective_min_bps());
            self.current_bps = self.current_bps.max(floor).min(self.cfg.max_bps);
        }
    }

    pub fn on_stream_reset(&mut self) {
        self.notify_stream_reset(Instant::now());
    }

    pub fn current_bps(&self) -> u64 {
        self.current_bps
    }

    pub fn set_max_bps(&mut self, max_bps: u64) {
        self.cfg.max_bps = max_bps.max(self.cfg.min_bps);
        self.current_bps = self.current_bps.min(self.cfg.max_bps);
    }

    pub fn set_bounds(&mut self, min_bps: u64, max_bps: u64) {
        self.cfg.min_bps = min_bps;
        self.cfg.max_bps = max_bps.max(min_bps);
        self.current_bps = self.current_bps.clamp(self.cfg.min_bps, self.cfg.max_bps);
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

    fn prune_rtt_window(&mut self, now: Instant) {
        while let Some(&(ts, _)) = self.rtt_window.front() {
            if now.saturating_duration_since(ts) > MIN_RTT_WINDOW {
                self.rtt_window.pop_front();
            } else {
                break;
            }
        }
        if let Some(min) = self
            .rtt_window
            .iter()
            .map(|&(_, r)| r)
            .reduce(f64::min)
        {
            self.min_rtt_ms = Some(min);
        }
    }

    pub fn on_rtt_ms(&mut self, rtt_ms: f64) {
        self.on_rtt_ms_at(rtt_ms, Instant::now());
    }

    pub fn on_rtt_ms_at(&mut self, rtt_ms: f64, now: Instant) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        if self.rtt_window.len() >= MIN_RTT_WINDOW_CAP {
            self.rtt_window.pop_front();
        }
        self.rtt_window.push_back((now, rtt_ms));
        self.prune_rtt_window(now);
        self.smoothed_rtt_ms = Some(match self.smoothed_rtt_ms {
            Some(prev) => prev * 0.75 + rtt_ms * 0.25,
            None => rtt_ms,
        });
    }

    pub fn on_backpressure_drop_at(&mut self, now: Instant) {
        if self.resize_grace_until.is_some_and(|u| now < u) {
            return;
        }
        self.bp_drops_window += 1;
    }

    pub fn on_backpressure_drop(&mut self) {
        self.on_backpressure_drop_at(Instant::now());
    }

    pub fn on_keyframe_request_at(&mut self, now: Instant) {
        if self.resize_grace_until.is_some_and(|u| now < u) {
            return;
        }
        self.kf_reqs_window += 1;
    }

    pub fn on_keyframe_request(&mut self) {
        self.on_keyframe_request_at(Instant::now());
    }

    /// Evaluate once per control tick; returns `Some(new_bps)` when the encoder bitrate should update.
    pub fn tick(&mut self, now: Instant) -> Option<u64> {
        self.prune_rtt_window(now);
        let in_grace = self.resize_grace_until.is_some_and(|u| now < u);
        if in_grace {
            self.bp_drops_window = 0;
            self.kf_reqs_window = 0;
        }
        let qdelay = self.queue_delay_ms();
        if qdelay > 35.0 {
            self.consecutive_delay_ticks = self.consecutive_delay_ticks.saturating_add(1);
        } else {
            self.consecutive_delay_ticks = 0;
        }

        let is_lan = self.is_direct_lan();
        let eff_min = self.effective_min_bps();
        let bp_signal = self.bp_drops_window > 0;
        let kf_signal = self.kf_reqs_window > 0;
        let loss_signal = bp_signal || kf_signal;
        let delay_signal = self.consecutive_delay_ticks >= 2;

        if loss_signal || delay_signal {
            let cooldown = if bp_signal {
                Duration::from_millis(900)
            } else {
                Duration::from_millis(1200)
            };
            if now.saturating_duration_since(self.last_decrease) >= cooldown {
                let prev = self.current_bps;
                let factor = if is_lan {
                    if bp_signal {
                        85
                    } else if kf_signal {
                        92
                    } else {
                        88
                    }
                } else if bp_signal {
                    75
                } else if kf_signal {
                    88
                } else {
                    85
                };
                self.current_bps = (self.current_bps * factor / 100).max(eff_min);
                if loss_signal {
                    self.congestion_bps = Some(
                        self.congestion_bps
                            .map_or(prev, |c| c.min(prev).max(eff_min)),
                    );
                    self.last_congestion_at = now;
                    self.fec_parity_permille = (self.fec_parity_permille + 25).min(250);
                }
                self.last_decrease = now;
                self.last_increase = now;
                self.last_fec_decay = now;
                self.bp_drops_window = 0;
                self.kf_reqs_window = 0;
                self.consecutive_delay_ticks = 0;
                self.state_label = if loss_signal { "loss-backoff" } else { "delay-backoff" };
                if prev != self.current_bps {
                    return Some(self.current_bps);
                }
            }
            return None;
        }

        // Healthy path: hold briefly after backoff, decay FEC gently, and probe upward carefully
        // near the last known congestion ceiling so we don't oscillate straight into a cliff.
        let hold_after_dec = if is_lan {
            Duration::from_secs(1)
        } else {
            Duration::from_secs(2)
        };
        let ceiling_ttl = if is_lan {
            LAN_CONGESTION_CEILING_TTL
        } else {
            CONGESTION_CEILING_TTL
        };
        if now.saturating_duration_since(self.last_decrease) >= hold_after_dec && qdelay < 20.0 {
            if now.saturating_duration_since(self.last_fec_decay) >= Duration::from_secs(2)
                && self.fec_parity_permille > 100
            {
                self.fec_parity_permille = self.fec_parity_permille.saturating_sub(25).max(100);
                self.last_fec_decay = now;
            }
            if self.congestion_bps.is_some()
                && now.saturating_duration_since(self.last_congestion_at) >= ceiling_ttl
            {
                self.congestion_bps = None;
            }
            let near_ceiling = self
                .congestion_bps
                .is_some_and(|c| self.current_bps >= c * 85 / 100);
            let probe_interval = if near_ceiling && !is_lan {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(1)
            };
            if now.saturating_duration_since(self.last_increase) >= probe_interval {
                self.last_increase = now;
                if self.current_bps < self.cfg.max_bps {
                    let step = if is_lan {
                        if near_ceiling {
                            1_500_000
                        } else {
                            (self.current_bps / 4).max(3_000_000)
                        }
                    } else if near_ceiling {
                        500_000
                    } else {
                        (self.current_bps / 8).max(1_500_000)
                    };
                    let prev = self.current_bps;
                    self.current_bps = (self.current_bps + step).min(self.cfg.max_bps);
                    self.state_label = if self.current_bps == self.cfg.max_bps {
                        "max"
                    } else if near_ceiling {
                        "probing"
                    } else {
                        "recovering"
                    };
                    if self.current_bps != prev {
                        return Some(self.current_bps);
                    }
                } else {
                    self.state_label = "steady";
                }
            }
        }
        None
    }
}

/// Rolling minimum-RTT clock offset estimator converting `Ping`/`Pong` exchanges into
/// approximate one-way network transit latency for the Stats HUD pipeline breakdown.
#[derive(Debug, Default)]
pub struct ClockSyncEstimator {
    samples: VecDeque<(Instant, u64, i64)>,
}

impl ClockSyncEstimator {
    const WINDOW: Duration = Duration::from_secs(20);
    const CAP: usize = 32;

    pub fn new() -> Self {
        Self::default()
    }

    /// Record a `Pong` sample (`client_sent_us`, `host_ts_us`, `client_now_us`) and return RTT in ms.
    pub fn on_pong(
        &mut self,
        client_sent_us: u64,
        host_ts_us: u64,
        client_now_us: u64,
        now: Instant,
    ) -> f64 {
        let rtt_us = client_now_us.saturating_sub(client_sent_us);
        let mid_client_us = client_sent_us.saturating_add(rtt_us / 2);
        let offset_us = (mid_client_us as i64).wrapping_sub(host_ts_us as i64);
        while let Some(&(ts, _, _)) = self.samples.front() {
            if now.saturating_duration_since(ts) > Self::WINDOW {
                self.samples.pop_front();
            } else {
                break;
            }
        }
        if self.samples.len() >= Self::CAP {
            self.samples.pop_front();
        }
        self.samples.push_back((now, rtt_us, offset_us));
        rtt_us as f64 / 1e3
    }

    /// Estimate one-way network transit latency in milliseconds.
    pub fn estimate_net_ms(
        &self,
        capture_ts_us: u64,
        client_arrival_us: u64,
        host_encode_us: u32,
        fallback_rtt_ms: f64,
    ) -> f64 {
        let fallback = (fallback_rtt_ms * 0.5).max(0.1);
        let Some(&(_, _, best_offset_us)) = self.samples.iter().min_by_key(|&&(_, rtt, _)| rtt)
        else {
            return fallback;
        };
        let one_way_plus_enc_us =
            (client_arrival_us as i64).saturating_sub((capture_ts_us as i64).wrapping_add(best_offset_us));
        let net_us = one_way_plus_enc_us.saturating_sub(host_encode_us as i64);
        if net_us < 0 {
            return (fallback_rtt_ms * 0.4).max(0.05);
        }
        let ms = net_us as f64 / 1e3;
        if !ms.is_finite() || ms > 500.0 {
            return fallback;
        }
        ms.max((fallback_rtt_ms * 0.4).max(0.05))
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
        assert_eq!(abr.fec_parity_permille(), 125);
    }

    #[test]
    fn backs_off_on_queueing_delay_spike() {
        let mut abr = AbrController::new(AbrConfig::default());
        let t0 = Instant::now();
        abr.on_rtt_ms_at(2.0, t0);
        for _ in 0..10 {
            abr.on_rtt_ms_at(45.0, t0);
        }
        // First high-delay tick arms hysteresis; second consecutive tick triggers backoff.
        assert!(abr.tick(t0).is_none());
        let next = abr
            .tick(t0 + Duration::from_millis(250))
            .expect("should detect sustained queueing delay");
        assert!(next < 30_000_000);
        assert_eq!(abr.state_label(), "delay-backoff");
    }

    #[test]
    fn recovers_bitrate_when_network_clears() {
        let mut abr = AbrController::new(AbrConfig::default());
        let t0 = Instant::now();
        abr.on_rtt_ms_at(2.0, t0);
        abr.on_backpressure_drop();
        let reduced = abr.tick(t0).unwrap();

        let mut cur = reduced;
        for step in 2..=10 {
            let now = t0 + Duration::from_secs(step);
            abr.on_rtt_ms_at(2.0, now);
            if let Some(v) = abr.tick(now) {
                cur = v;
            }
        }
        assert!(cur > reduced, "expected recovery above {reduced}, got {cur}");
        assert_eq!(abr.fec_parity_permille(), 100);
    }

    #[test]
    fn min_rtt_window_adapts_after_baseline_shift() {
        let mut abr = AbrController::new(AbrConfig::default());
        let t0 = Instant::now();
        abr.on_rtt_ms_at(2.0, t0);
        let t1 = t0 + Duration::from_secs(21);
        for _ in 0..20 {
            abr.on_rtt_ms_at(38.0, t1);
        }
        assert!(
            abr.queue_delay_ms() < 5.0,
            "stale min RTT should expire after 20s, got qdelay={}",
            abr.queue_delay_ms()
        );
    }

    #[test]
    fn congestion_ceiling_slows_probing_near_cliff() {
        let mut abr = AbrController::new(AbrConfig {
            min_bps: 4_000_000,
            max_bps: 30_000_000,
            initial_bps: 20_000_000,
        });
        let t0 = Instant::now();
        abr.on_rtt_ms_at(5.0, t0);
        abr.on_backpressure_drop();
        let after_drop = abr.tick(t0).unwrap();
        assert_eq!(after_drop, 15_000_000);

        // Recovering from 15M toward 20M ceiling (85% = 17M): first step recovers quickly.
        let t2 = t0 + Duration::from_secs(2);
        abr.on_rtt_ms_at(5.0, t2);
        let step1 = abr.tick(t2).unwrap();
        assert!(step1 >= 16_875_000);

        // Second step crosses 85% of ceiling (17M).
        let t3 = t0 + Duration::from_secs(3);
        abr.on_rtt_ms_at(5.0, t3);
        let step2 = abr.tick(t3).unwrap();
        assert!(step2 >= 17_000_000, "expected step2 >= 17M, got {step2}");

        // Near ceiling: should NOT probe after only 1 second.
        let t4 = t0 + Duration::from_secs(4);
        abr.on_rtt_ms_at(5.0, t4);
        assert!(abr.tick(t4).is_none());

        // After 3s quiet, probes slowly by 500 kbps.
        let t6 = t0 + Duration::from_secs(6);
        abr.on_rtt_ms_at(5.0, t6);
        let step3 = abr.tick(t6).unwrap();
        assert_eq!(abr.state_label(), "probing");
        assert_eq!(step3 - step2, 500_000);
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

    #[test]
    fn direct_lan_keeps_higher_floor_and_recovers_fast() {
        let mut abr = AbrController::new(AbrConfig {
            min_bps: 4_000_000,
            max_bps: 30_000_000,
            initial_bps: 30_000_000,
        });
        let t0 = Instant::now();
        abr.set_direct_path(true);
        abr.on_rtt_ms_at(1.8, t0);
        assert!(abr.is_direct_lan());

        // Hammer backpressure repeatedly: floor stays at 12 Mbps (40% of 30 Mbps).
        for i in 0..20 {
            let now = t0 + Duration::from_secs(i);
            abr.on_rtt_ms_at(1.8, now);
            abr.on_backpressure_drop_at(now);
            let _ = abr.tick(now);
        }
        assert!(
            abr.current_bps() >= 12_000_000,
            "Direct LAN floor should stay >= 12 Mbps, got {}",
            abr.current_bps()
        );

        // Recovery starts after 1s hold, climbs carefully near the 6s congestion ceiling,
        // then ramps quickly back to 30 Mbps once the ceiling expires.
        let t_rec = t0 + Duration::from_secs(21);
        for s in 0..=8 {
            let now = t_rec + Duration::from_secs(s);
            abr.on_rtt_ms_at(1.8, now);
            let _ = abr.tick(now);
            if s == 2 {
                assert!(
                    abr.current_bps() > 12_000_000,
                    "Direct LAN should begin recovering promptly, got {}",
                    abr.current_bps()
                );
            }
        }
        assert_eq!(abr.current_bps(), 30_000_000);
    }

    #[test]
    fn stream_reset_grace_window_ignores_resize_burst() {
        let mut abr = AbrController::new(AbrConfig {
            min_bps: 4_000_000,
            max_bps: 30_000_000,
            initial_bps: 30_000_000,
        });
        let t0 = Instant::now();
        abr.set_direct_path(true);
        abr.on_rtt_ms_at(2.0, t0);
        abr.notify_stream_reset(t0);

        // Backpressure and keyframe requests inside the 300 ms grace window are absorbed.
        let inside = t0 + Duration::from_millis(120);
        abr.on_backpressure_drop_at(inside);
        abr.on_keyframe_request_at(inside);
        assert!(abr.tick(inside).is_none());
        assert_eq!(abr.current_bps(), 30_000_000);

        // After grace window expires, real loss triggers backoff normally.
        let after = t0 + Duration::from_millis(350);
        abr.on_backpressure_drop_at(after);
        let next = abr.tick(after).expect("should react after grace window");
        assert!(next < 30_000_000);
        assert!(next >= 12_000_000);
    }

    #[test]
    fn clock_sync_estimator_removes_arbitrary_clock_offset() {
        let mut est = ClockSyncEstimator::new();
        let t0 = Instant::now();
        // Host clock is 500s behind client clock; RTT is 2.0ms (1.0ms each way).
        let host_offset = 500_000_000u64;
        let rtt = est.on_pong(host_offset + 10_000, 11_000, host_offset + 12_000, t0);
        assert!((rtt - 2.0).abs() < 0.01);

        // Frame captured at host_ts=20_000, encoded in 5_000us, arrives 1_500us later over network.
        let capture_ts_us = 20_000;
        let host_enc_us = 5_000;
        let client_arrival_us = host_offset + 20_000 + host_enc_us as u64 + 1_500;
        let net_ms = est.estimate_net_ms(capture_ts_us, client_arrival_us, host_enc_us, rtt);
        assert!(
            (net_ms - 1.5).abs() < 0.2,
            "expected ~1.5ms one-way net latency, got {net_ms}"
        );
    }

    #[test]
    fn low_bandwidth_15fps_caps_bitrate_bounds() {
        assert_eq!(effective_bitrate_bounds(30_000_000, 15), (1_000_000, 4_000_000));
        assert_eq!(effective_bitrate_bounds(2_500_000, 15), (1_000_000, 2_500_000));
        assert_eq!(effective_bitrate_bounds(30_000_000, 30), (2_000_000, 30_000_000));
        assert_eq!(effective_bitrate_bounds(30_000_000, 60), (2_000_000, 30_000_000));

        assert_eq!(initial_bitrate_for_bounds(2_000_000, 30_000_000, true), 20_000_000);
        assert_eq!(initial_bitrate_for_bounds(2_000_000, 30_000_000, false), 10_000_000);
        assert_eq!(initial_bitrate_for_bounds(1_000_000, 4_000_000, false), 4_000_000);

        let mut abr = AbrController::new(AbrConfig {
            min_bps: 2_000_000,
            max_bps: 30_000_000,
            initial_bps: 25_000_000,
        });
        let (min_b, max_b) = effective_bitrate_bounds(30_000_000, 15);
        abr.set_bounds(min_b, max_b);
        assert_eq!(abr.current_bps(), 4_000_000);
        abr.set_bounds(2_000_000, 30_000_000);
        assert_eq!(abr.current_bps(), 4_000_000);
    }
}
