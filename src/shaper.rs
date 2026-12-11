use std::process::Command;

/// User-selectable adaptive CAKE shaper state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaperMode {
    /// Adaptive CAKE enabled (auto-adapts to link capacity and keeps bufferbloat low).
    #[default]
    On,
    /// Shaper disabled (tears down CAKE and restores raw fq_codel).
    Off,
}

impl ShaperMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ShaperMode::On => "on",
            ShaperMode::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "on" | "auto" | "cake" | "1" | "true" => Some(ShaperMode::On),
            "off" | "disable" | "disabled" | "none" | "0" | "false" => Some(ShaperMode::Off),
            _ => None,
        }
    }

    pub fn config(self) -> ShaperConfig {
        ShaperConfig::default()
    }
}

/// Configuration for the adaptive CAKE autorate controller on `wwan0` + `ifb0`.
#[derive(Debug, Clone)]
pub struct ShaperConfig {
    pub min_dl_kbps: u32,
    pub base_dl_kbps: u32,
    pub max_dl_kbps: u32,
    pub min_ul_kbps: u32,
    pub base_ul_kbps: u32,
    pub max_ul_kbps: u32,
    /// RTT increase above baseline (ms) that triggers mild bloat confirmation.
    pub delay_threshold_ms: f64,
    /// RTT increase above baseline (ms) that triggers an immediate bandwidth cut.
    pub severe_delay_threshold_ms: f64,
    /// RTT increase above baseline (ms) below which we allow ramping up under load and reset bloat streak.
    pub clean_threshold_ms: f64,
    /// Minimum RX/TX Mbps to consider the link actively loaded.
    pub active_rx_mbps: f64,
    pub active_tx_mbps: f64,
    /// Minimum ratio to the opposite direction's throughput to count as real load rather than ACK traffic.
    pub reverse_ack_ratio: f64,
    /// Cap above which reverse traffic is never dismissed as pure TCP ACKs (Mbps).
    pub reverse_ack_max_mbps: f64,
    /// Number of consecutive mild-bloat samples required before cutting (severe bloat cuts immediately).
    pub bloat_confirm_samples: u8,
    /// Fraction of current ceiling that must be utilized before ramping up.
    pub ramp_load_ratio: f64,
    /// Minimum milliseconds between consecutive cuts to avoid over-collapsing on one spike.
    pub cut_cooldown_ms: u64,
    /// Minimum milliseconds between consecutive ramps.
    pub ramp_cooldown_ms: u64,
    /// Minimum milliseconds to wait after a cut before allowing any ramp up.
    pub post_cut_ramp_hold_ms: u64,
    /// Minimum milliseconds to wait after any bloated sample before allowing a ramp up.
    pub post_bloat_ramp_hold_ms: u64,
}

impl Default for ShaperConfig {
    fn default() -> Self {
        Self {
            min_dl_kbps: 5_000,      // 5 Mbps floor (handles slow 4G too)
            base_dl_kbps: 200_000,   // 200 Mbps starting / idle target
            max_dl_kbps: 2_500_000,  // 2.5 Gbps ceiling (auto-adapts freely to link capacity)
            min_ul_kbps: 2_000,      // 2 Mbps floor
            base_ul_kbps: 80_000,    // 80 Mbps starting / idle target (5G UL headroom)
            max_ul_kbps: 1_000_000,  // 1 Gbps ceiling
            delay_threshold_ms: 30.0,
            severe_delay_threshold_ms: 60.0,
            clean_threshold_ms: 18.0,
            active_rx_mbps: 1.5,
            active_tx_mbps: 1.0,
            reverse_ack_ratio: 0.035,
            reverse_ack_max_mbps: 10.0,
            bloat_confirm_samples: 2,
            ramp_load_ratio: 0.70,
            cut_cooldown_ms: 300,
            ramp_cooldown_ms: 300,
            post_cut_ramp_hold_ms: 1_500,
            post_bloat_ramp_hold_ms: 600,
        }
    }
}

/// One telemetry sample fed into the pure `ShaperController`.
#[derive(Debug, Clone, Copy)]
pub struct ShaperSample {
    pub now_ms: u64,
    /// Measured RTT in ms (`None` if probe timed out during active load).
    pub rtt_ms: Option<f64>,
    /// Measured interface receive throughput in Mbps.
    pub rx_mbps: f64,
    /// Measured interface transmit throughput in Mbps.
    pub tx_mbps: f64,
}

/// Decision returned by `ShaperController::step`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShaperAction {
    NoChange,
    SetRates { dl_kbps: u32, ul_kbps: u32 },
}

/// Snapshot of live shaper state for `bestlinkd status`.
#[derive(Debug, Clone, Default)]
pub struct ShaperStatus {
    pub mode: ShaperMode,
    pub enabled: bool,
    pub active_iface: Option<String>,
    pub dl_kbps: u32,
    pub ul_kbps: u32,
    pub max_dl_kbps: u32,
    pub max_ul_kbps: u32,
    pub delay_threshold_ms: f64,
    pub baseline_rtt_ms: Option<f64>,
    pub last_rtt_ms: Option<f64>,
    pub cuts: u64,
    pub ramps: u64,
    pub error: Option<String>,
}

/// Pure, hardware-free adaptive CAKE bandwidth controller (cake-autorate style).
#[derive(Debug, Clone)]
pub struct ShaperController {
    pub cfg: ShaperConfig,
    pub dl_kbps: u32,
    pub ul_kbps: u32,
    applied_dl_kbps: u32,
    applied_ul_kbps: u32,
    pub baseline_rtt_ms: Option<f64>,
    pub last_rtt_ms: Option<f64>,
    prev_measured_rtt_ms: Option<f64>,
    rtt_var_ms: f64,
    last_cut_ms: Option<u64>,
    last_ramp_ms: Option<u64>,
    last_bloat_ms: Option<u64>,
    bloat_streak: u8,
    ema_rx_mbps: f64,
    ema_tx_mbps: f64,
    pub cuts: u64,
    pub ramps: u64,
}

impl ShaperController {
    pub fn new(cfg: ShaperConfig) -> Self {
        let dl = cfg.base_dl_kbps;
        let ul = cfg.base_ul_kbps;
        Self {
            cfg,
            dl_kbps: dl,
            ul_kbps: ul,
            applied_dl_kbps: dl,
            applied_ul_kbps: ul,
            baseline_rtt_ms: None,
            last_rtt_ms: None,
            prev_measured_rtt_ms: None,
            rtt_var_ms: 0.0,
            last_cut_ms: None,
            last_ramp_ms: None,
            last_bloat_ms: None,
            bloat_streak: 0,
            ema_rx_mbps: 0.0,
            ema_tx_mbps: 0.0,
            cuts: 0,
            ramps: 0,
        }
    }

    /// Jitter-adapted delay threshold above baseline (ms) that triggers mild bloat confirmation.
    pub fn effective_delay_threshold_ms(&self) -> f64 {
        self.cfg.delay_threshold_ms + (self.rtt_var_ms * 1.5).min(24.0)
    }

    fn effective_severe_threshold_ms(&self) -> f64 {
        self.cfg.severe_delay_threshold_ms + (self.rtt_var_ms * 2.0).min(32.0)
    }

    /// Classify whether RX and TX are carrying real payload load rather than reverse TCP ACKs.
    pub fn classify_load(&self, rx_mbps: f64, tx_mbps: f64) -> (bool, bool) {
        let rx_ack_floor = (tx_mbps * self.cfg.reverse_ack_ratio).min(self.cfg.reverse_ack_max_mbps);
        let tx_ack_floor = (rx_mbps * self.cfg.reverse_ack_ratio).min(self.cfg.reverse_ack_max_mbps);
        let rx_loaded = rx_mbps >= self.cfg.active_rx_mbps && rx_mbps >= rx_ack_floor;
        let tx_loaded = tx_mbps >= self.cfg.active_tx_mbps && tx_mbps >= tx_ack_floor;
        (rx_loaded, tx_loaded)
    }

    /// Return true if either direction is actively loaded.
    pub fn is_loaded(&self, rx_mbps: f64, tx_mbps: f64) -> bool {
        let (rx_loaded, tx_loaded) = self.classify_load(rx_mbps, tx_mbps);
        rx_loaded || tx_loaded
    }

    pub fn step(&mut self, sample: ShaperSample) -> ShaperAction {
        let (rx_loaded, tx_loaded) = self.classify_load(sample.rx_mbps, sample.tx_mbps);
        let loaded = rx_loaded || tx_loaded;

        // Update asymmetric EWMA baseline RTT only on valid measured RTT samples so idle
        // non-probing ticks passing `None` do not erase `last_rtt_ms` or poison `baseline_rtt_ms`.
        if let Some(rtt) = sample.rtt_ms
            && rtt.is_finite()
            && rtt > 0.0
        {
            self.last_rtt_ms = Some(rtt);
            self.baseline_rtt_ms = Some(match self.baseline_rtt_ms {
                None => rtt,
                Some(base) if rtt < base => base + 0.25 * (rtt - base),
                Some(base) if !loaded => base + 0.05 * (rtt - base),
                Some(base) => base + 0.005 * (rtt - base),
            });
            // Learn radio jitter variance ONLY from unloaded or genuinely clean samples so
            // load-induced TCP sawtooth bufferbloat can never create a positive feedback loop.
            let is_clean_for_var = !loaded
                || self
                    .baseline_rtt_ms
                    .is_some_and(|base| (rtt - base) <= self.cfg.clean_threshold_ms);
            if is_clean_for_var {
                if let Some(pr) = self.prev_measured_rtt_ms {
                    let diff = (rtt - pr).abs().min(20.0);
                    self.rtt_var_ms =
                        (self.rtt_var_ms + 0.15 * (diff - self.rtt_var_ms)).clamp(0.0, 16.0);
                }
                self.prev_measured_rtt_ms = Some(rtt);
            }
        } else if loaded && sample.rtt_ms.is_none() {
            self.last_rtt_ms = None;
        }

        if !loaded {
            self.bloat_streak = 0;
            if sample.rtt_ms.is_none() {
                self.rtt_var_ms *= 0.98;
            }
            self.ema_rx_mbps *= 0.5;
            if self.ema_rx_mbps < 0.1 {
                self.ema_rx_mbps = 0.0;
            }
            self.ema_tx_mbps *= 0.5;
            if self.ema_tx_mbps < 0.1 {
                self.ema_tx_mbps = 0.0;
            }
            // Symmetrically drift back toward base rates when idle so learned ceilings settle smoothly.
            self.dl_kbps = drift_toward(self.dl_kbps, self.cfg.base_dl_kbps, 4_000);
            self.ul_kbps = drift_toward(self.ul_kbps, self.cfg.base_ul_kbps, 1_500);
            return self.maybe_emit_change();
        }

        let alpha_rx = if sample.rx_mbps > self.ema_rx_mbps { 0.50 } else { 0.45 };
        self.ema_rx_mbps += alpha_rx * (sample.rx_mbps - self.ema_rx_mbps);
        let alpha_tx = if sample.tx_mbps > self.ema_tx_mbps { 0.50 } else { 0.45 };
        self.ema_tx_mbps += alpha_tx * (sample.tx_mbps - self.ema_tx_mbps);

        let eff_delay = self.effective_delay_threshold_ms();
        let eff_severe = self.effective_severe_threshold_ms();
        let (bloated, severe_bloat) = match (sample.rtt_ms, self.baseline_rtt_ms) {
            // Single ICMP timeout increments bloat streak; two consecutive timeouts confirm and cut.
            (None, _) => (true, false),
            (Some(rtt), Some(base)) => {
                let d = rtt - base;
                (d >= eff_delay, d >= eff_severe)
            }
            (Some(_), None) => (false, false),
        };

        if bloated {
            self.rtt_var_ms *= 0.99;
            self.last_bloat_ms = Some(sample.now_ms);
            if severe_bloat {
                self.bloat_streak = self.cfg.bloat_confirm_samples;
            } else {
                self.bloat_streak = self.bloat_streak.saturating_add(1);
            }
            let cooldown_ok = self
                .last_cut_ms
                .is_none_or(|t| sample.now_ms.saturating_sub(t) >= self.cfg.cut_cooldown_ms);
            if self.bloat_streak >= self.cfg.bloat_confirm_samples && cooldown_ok {
                let mut did_cut = false;
                if rx_loaded {
                    let ref_rx_kbps = (sample.rx_mbps.max(self.ema_rx_mbps) * 1000.0).round() as u32;
                    let clamped = cut_rate(
                        self.dl_kbps,
                        ref_rx_kbps,
                        self.cfg.min_dl_kbps,
                        self.cfg.max_dl_kbps,
                    );
                    if clamped < self.dl_kbps {
                        self.dl_kbps = clamped;
                        did_cut = true;
                    }
                }
                if tx_loaded {
                    let ref_tx_kbps = (sample.tx_mbps.max(self.ema_tx_mbps) * 1000.0).round() as u32;
                    let clamped = cut_rate(
                        self.ul_kbps,
                        ref_tx_kbps,
                        self.cfg.min_ul_kbps,
                        self.cfg.max_ul_kbps,
                    );
                    if clamped < self.ul_kbps {
                        self.ul_kbps = clamped;
                        did_cut = true;
                    }
                }
                if did_cut {
                    self.last_cut_ms = Some(sample.now_ms);
                    self.cuts += 1;
                    self.bloat_streak = 0;
                }
            }
            return self.maybe_emit_change();
        }

        let clean = match (sample.rtt_ms, self.baseline_rtt_ms) {
            (Some(rtt), Some(base)) => (rtt - base) <= self.cfg.clean_threshold_ms,
            _ => false,
        };

        if clean {
            self.bloat_streak = 0;
            let cooldown_ok = self
                .last_ramp_ms
                .is_none_or(|t| sample.now_ms.saturating_sub(t) >= self.cfg.ramp_cooldown_ms);
            let cut_hold_ok = self
                .last_cut_ms
                .is_none_or(|t| sample.now_ms.saturating_sub(t) >= self.cfg.post_cut_ramp_hold_ms);
            let bloat_hold_ok = self
                .last_bloat_ms
                .is_none_or(|t| sample.now_ms.saturating_sub(t) >= self.cfg.post_bloat_ramp_hold_ms);
            if cooldown_ok && cut_hold_ok && bloat_hold_ok {
                let mut did_ramp = false;
                let rx_kbps = sample.rx_mbps * 1000.0;
                if rx_loaded
                    && rx_kbps >= (self.dl_kbps as f64) * self.cfg.ramp_load_ratio
                    && self.dl_kbps < self.cfg.max_dl_kbps
                {
                    let step = ((self.dl_kbps as f64) * 0.08).round() as u32 + 6_000;
                    self.dl_kbps = self.dl_kbps.saturating_add(step).min(self.cfg.max_dl_kbps);
                    did_ramp = true;
                }
                let tx_kbps = sample.tx_mbps * 1000.0;
                if tx_loaded
                    && tx_kbps >= (self.ul_kbps as f64) * self.cfg.ramp_load_ratio
                    && self.ul_kbps < self.cfg.max_ul_kbps
                {
                    let step = ((self.ul_kbps as f64) * 0.10).round() as u32 + 4_000;
                    self.ul_kbps = self.ul_kbps.saturating_add(step).min(self.cfg.max_ul_kbps);
                    did_ramp = true;
                }
                if did_ramp {
                    self.last_ramp_ms = Some(sample.now_ms);
                    self.ramps += 1;
                }
            }
        }

        self.maybe_emit_change()
    }

    fn maybe_emit_change(&mut self) -> ShaperAction {
        if rate_changed_meaningfully(self.applied_dl_kbps, self.dl_kbps)
            || rate_changed_meaningfully(self.applied_ul_kbps, self.ul_kbps)
        {
            self.applied_dl_kbps = self.dl_kbps;
            self.applied_ul_kbps = self.ul_kbps;
            ShaperAction::SetRates {
                dl_kbps: self.dl_kbps,
                ul_kbps: self.ul_kbps,
            }
        } else {
            ShaperAction::NoChange
        }
    }
}

/// Cut below the EWMA-smoothed achieved rate reference while guarding against invalid min/max bounds.
fn cut_rate(cur_kbps: u32, ref_achieved_kbps: u32, min_kbps: u32, max_kbps: u32) -> u32 {
    let lo = min_kbps.min(max_kbps);
    let hi = min_kbps.max(max_kbps);
    let by_cur = (cur_kbps as f64 * 0.80).round() as u32;
    let by_ach = (ref_achieved_kbps as f64 * 0.88).round() as u32;
    by_cur.min(by_ach.max(lo)).clamp(lo, hi)
}

fn drift_toward(cur: u32, target: u32, step: u32) -> u32 {
    if cur < target {
        cur.saturating_add(step).min(target)
    } else if cur > target {
        cur.saturating_sub(step).max(target)
    } else {
        cur
    }
}

fn rate_changed_meaningfully(prev: u32, next: u32) -> bool {
    if prev == next {
        return false;
    }
    let diff = prev.abs_diff(next);
    diff >= 2_000 || (diff as f64) >= (prev as f64) * 0.04
}

// ---------------------------------------------------------------------------
// Linux CAP_NET_ADMIN ambient capability elevation + `tc` / `ip` CAKE driver
// ---------------------------------------------------------------------------

const CAP_NET_ADMIN: u32 = 12;
const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;
const PR_CAP_AMBIENT: libc::c_int = 47;
const PR_CAP_AMBIENT_RAISE: libc::c_ulong = 2;

#[repr(C)]
struct CapUserHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Default)]
struct CapUserData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// If this process has `CAP_NET_ADMIN` in its Permitted set (e.g. via `setcap cap_net_admin=ep`),
/// copy it into Inheritable and raise it as an Ambient capability so child `tc` and `ip` processes
/// inherit `CAP_NET_ADMIN` without needing root or sudo.
pub fn raise_net_admin_ambient() -> bool {
    let mut hdr = CapUserHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    let mut data = [CapUserData::default(), CapUserData::default()];
    let rc = unsafe { libc::syscall(libc::SYS_capget, &mut hdr, data.as_mut_ptr()) };
    if rc != 0 {
        return false;
    }
    let bit = 1u32 << CAP_NET_ADMIN;
    if (data[0].permitted & bit) == 0 {
        return false;
    }
    data[0].effective |= bit;
    data[0].inheritable |= bit;
    let rc = unsafe { libc::syscall(libc::SYS_capset, &mut hdr, data.as_ptr()) };
    if rc != 0 {
        return false;
    }
    let rc = unsafe { libc::prctl(PR_CAP_AMBIENT, PR_CAP_AMBIENT_RAISE, CAP_NET_ADMIN as libc::c_ulong, 0, 0) };
    rc == 0
}

fn run_cmd(prog: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(prog)
        .args(args)
        .output()
        .map_err(|e| format!("{prog} exec error: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(format!("{prog} {} failed: {stderr}", args.join(" ")))
    }
}

/// Configure CAKE on `ifname` (egress + `ack-filter`) and `ifb0` (mirrored ingress).
pub fn setup_cake(ifname: &str, dl_kbps: u32, ul_kbps: u32) -> Result<(), String> {
    // Ensure ifb0 exists (ignore error if it already exists).
    let _ = run_cmd("ip", &["link", "add", "ifb0", "type", "ifb"]);
    run_cmd("ip", &["link", "set", "dev", "ifb0", "up"])?;

    let ul_arg = format!("{ul_kbps}kbit");
    let dl_arg = format!("{dl_kbps}kbit");

    run_cmd(
        "tc",
        &[
            "qdisc",
            "replace",
            "dev",
            ifname,
            "root",
            "cake",
            "bandwidth",
            &ul_arg,
            "diffserv4",
            "ack-filter",
        ],
    )?;

    run_cmd("tc", &["qdisc", "replace", "dev", ifname, "handle", "ffff:", "ingress"])?;
    // Clear any stale ingress filters before adding the mirred redirect.
    let _ = run_cmd("tc", &["filter", "del", "dev", ifname, "parent", "ffff:"]);
    run_cmd(
        "tc",
        &[
            "filter",
            "add",
            "dev",
            ifname,
            "parent",
            "ffff:",
            "protocol",
            "all",
            "u32",
            "match",
            "u32",
            "0",
            "0",
            "action",
            "mirred",
            "egress",
            "redirect",
            "dev",
            "ifb0",
        ],
    )?;

    run_cmd(
        "tc",
        &[
            "qdisc",
            "replace",
            "dev",
            "ifb0",
            "root",
            "cake",
            "bandwidth",
            &dl_arg,
            "ingress",
            "diffserv4",
        ],
    )?;

    Ok(())
}

/// Fast in-place CAKE bandwidth update (no packet drops).
pub fn update_cake_rates(ifname: &str, dl_kbps: u32, ul_kbps: u32) -> Result<(), String> {
    let ul_arg = format!("{ul_kbps}kbit");
    let dl_arg = format!("{dl_kbps}kbit");
    run_cmd(
        "tc",
        &[
            "qdisc",
            "change",
            "dev",
            ifname,
            "root",
            "cake",
            "bandwidth",
            &ul_arg,
            "diffserv4",
            "ack-filter",
        ],
    )?;
    run_cmd(
        "tc",
        &[
            "qdisc",
            "change",
            "dev",
            "ifb0",
            "root",
            "cake",
            "bandwidth",
            &dl_arg,
            "ingress",
            "diffserv4",
        ],
    )?;
    Ok(())
}

/// Remove CAKE ingress redirect and restore default `fq_codel` on `ifname`.
pub fn teardown_cake(ifname: &str) {
    let _ = run_cmd("tc", &["qdisc", "del", "dev", ifname, "ingress"]);
    let _ = run_cmd("tc", &["qdisc", "replace", "dev", ifname, "root", "fq_codel"]);
    let _ = run_cmd("tc", &["qdisc", "del", "dev", "ifb0", "root"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_downlink_immediately_on_bufferbloat_spike() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        // Establish 25 ms unloaded baseline.
        let a0 = ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(25.0),
            rx_mbps: 0.1,
            tx_mbps: 0.05,
        });
        assert_eq!(a0, ShaperAction::NoChange);
        assert!((ctrl.baseline_rtt_ms.unwrap() - 25.0).abs() < 0.01);

        // Heavy download causes 120 ms RTT (+95 ms bloat) while achieving 140 Mbps.
        // 2 Mbps reverse traffic is only TCP ACKs (< 3.5% of 140 Mbps), so UL must NOT be cut.
        let a1 = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(120.0),
            rx_mbps: 140.0,
            tx_mbps: 2.0,
        });
        match a1 {
            ShaperAction::SetRates { dl_kbps, ul_kbps } => {
                // Should cut below achieved 140 Mbps (~126 Mbps)
                assert!(dl_kbps <= 130_000, "expected dl cut <= 130 Mbps, got {dl_kbps}");
                assert!(dl_kbps >= ctrl.cfg.min_dl_kbps);
                assert_eq!(ul_kbps, ctrl.cfg.base_ul_kbps);
            }
            ShaperAction::NoChange => panic!("expected bandwidth cut on 95 ms bloat"),
        }
        assert_eq!(ctrl.cuts, 1);
    }

    #[test]
    fn ramps_up_under_high_load_when_rtt_stays_clean() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(25.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // Achieving 180 Mbps (90% of 200 Mbps ceiling) with only +5 ms RTT delta -> ramp up!
        let a = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(30.0),
            rx_mbps: 180.0,
            tx_mbps: 1.0,
        });
        match a {
            ShaperAction::SetRates { dl_kbps, .. } => {
                assert!(dl_kbps > 200_000, "expected ramp above 200 Mbps, got {dl_kbps}");
            }
            ShaperAction::NoChange => panic!("expected ramp up on clean high load"),
        }
        assert_eq!(ctrl.ramps, 1);
    }

    #[test]
    fn small_real_upload_during_download_still_gets_cut_on_bloat() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // 100 Mbps DL + 5 Mbps real video-call UL -> 5 >= 100 * 0.035 (3.5 Mbps), so BOTH get cut.
        let a = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(90.0),
            rx_mbps: 100.0,
            tx_mbps: 5.0,
        });
        match a {
            ShaperAction::SetRates { dl_kbps, ul_kbps } => {
                assert!(dl_kbps < ctrl.cfg.base_dl_kbps);
                assert!(ul_kbps < ctrl.cfg.base_ul_kbps);
            }
            ShaperAction::NoChange => panic!("expected both DL and UL to cut on severe bloat"),
        }
    }

    #[test]
    fn timeout_during_load_requires_confirmation_then_cuts_below_achieved() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(25.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });
        let a1 = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: None,
            rx_mbps: 90.0,
            tx_mbps: 0.2,
        });
        assert_eq!(a1, ShaperAction::NoChange);
        assert_eq!(ctrl.cuts, 0);

        let a2 = ctrl.step(ShaperSample {
            now_ms: 900,
            rtt_ms: None,
            rx_mbps: 90.0,
            tx_mbps: 0.2,
        });
        assert!(matches!(a2, ShaperAction::SetRates { dl_kbps, .. } if dl_kbps < 90_000));
        assert_eq!(ctrl.cuts, 1);
    }

    #[test]
    fn single_mild_5g_spike_does_not_cut_and_suppresses_immediate_ramp() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // One +35 ms spike (between 30 ms and 60 ms severe threshold) does not cut.
        let a1 = ctrl.step(ShaperSample {
            now_ms: 300,
            rtt_ms: Some(47.0),
            rx_mbps: 1.0,
            tx_mbps: 65.0,
        });
        assert_eq!(a1, ShaperAction::NoChange);
        assert_eq!(ctrl.cuts, 0);

        // Clean sample 300 ms later resets bloat streak, but post_bloat_ramp_hold_ms suppresses ramp.
        let a_clean = ctrl.step(ShaperSample {
            now_ms: 600,
            rtt_ms: Some(20.0),
            rx_mbps: 1.0,
            tx_mbps: 65.0,
        });
        assert_eq!(a_clean, ShaperAction::NoChange);
        assert_eq!(ctrl.cuts, 0);
        assert_eq!(ctrl.ramps, 0);
        assert_eq!(ctrl.ul_kbps, ctrl.cfg.base_ul_kbps);

        // Two consecutive +35 ms samples confirm sustained bloat and cut UL.
        let a2 = ctrl.step(ShaperSample {
            now_ms: 900,
            rtt_ms: Some(47.0),
            rx_mbps: 1.0,
            tx_mbps: 65.0,
        });
        assert_eq!(a2, ShaperAction::NoChange);
        let a3 = ctrl.step(ShaperSample {
            now_ms: 1200,
            rtt_ms: Some(47.0),
            rx_mbps: 1.0,
            tx_mbps: 65.0,
        });
        assert!(matches!(
            a3,
            ShaperAction::SetRates { ul_kbps, .. } if ul_kbps < ctrl.cfg.base_ul_kbps
        ));
        assert_eq!(ctrl.cuts, 1);
    }

    #[test]
    fn oscillating_bloat_across_dead_zone_still_cuts() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // +35 ms mild bloat -> streak = 1
        assert_eq!(
            ctrl.step(ShaperSample {
                now_ms: 300,
                rtt_ms: Some(47.0),
                rx_mbps: 1.0,
                tx_mbps: 60.0,
            }),
            ShaperAction::NoChange
        );
        // +24 ms dead-zone sample (between 18 ms clean and 30 ms bloat) preserves streak.
        assert_eq!(
            ctrl.step(ShaperSample {
                now_ms: 600,
                rtt_ms: Some(36.0),
                rx_mbps: 1.0,
                tx_mbps: 60.0,
            }),
            ShaperAction::NoChange
        );
        // Next +35 ms confirms bloat and cuts.
        let a = ctrl.step(ShaperSample {
            now_ms: 900,
            rtt_ms: Some(47.0),
            rx_mbps: 1.0,
            tx_mbps: 60.0,
        });
        assert!(matches!(
            a,
            ShaperAction::SetRates { ul_kbps, .. } if ul_kbps < ctrl.cfg.base_ul_kbps
        ));
        assert_eq!(ctrl.cuts, 1);
    }

    #[test]
    fn upload_trough_after_steady_load_does_not_collapse_to_min_ul() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // Build steady 60 Mbps UL EMA over 4 clean samples.
        for i in 1..=4 {
            ctrl.step(ShaperSample {
                now_ms: i * 300,
                rtt_ms: Some(20.0),
                rx_mbps: 0.5,
                tx_mbps: 60.0,
            });
        }

        // Single 3 Mbps trough during severe bloat trims moderately instead of collapsing to 2 Mbps.
        let a = ctrl.step(ShaperSample {
            now_ms: 1500,
            rtt_ms: Some(90.0),
            rx_mbps: 0.5,
            tx_mbps: 3.0,
        });
        assert!(matches!(
            a,
            ShaperAction::SetRates { ul_kbps, .. } if ul_kbps >= 25_000 && ul_kbps < ctrl.cfg.base_ul_kbps
        ));
    }

    #[test]
    fn fresh_slow_4g_upload_cuts_immediately_to_real_capacity() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(25.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // Fresh upload on slow 4G (6 Mbps) with severe bloat cuts directly below 8 Mbps.
        let a = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(110.0),
            rx_mbps: 0.2,
            tx_mbps: 6.0,
        });
        assert!(matches!(
            a,
            ShaperAction::SetRates { ul_kbps, .. } if ul_kbps < 8_000 && ul_kbps >= ctrl.cfg.min_ul_kbps
        ));
    }

    #[test]
    fn upload_ramps_above_base_with_moderate_5g_rtt() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // Achieving 65 Mbps UL (>= 70% of 80 Mbps base) with +15 ms RTT delta (<= 18 ms clean) -> ramp up!
        let a = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(27.0),
            rx_mbps: 2.0,
            tx_mbps: 65.0,
        });
        assert!(matches!(
            a,
            ShaperAction::SetRates { ul_kbps, .. } if ul_kbps > ctrl.cfg.base_ul_kbps
        ));
        assert_eq!(ctrl.ramps, 1);
    }

    #[test]
    fn post_cut_ramp_hold_prevents_immediate_sawtooth() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // Cut UL via severe bloat at 500 ms.
        let cut = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(90.0),
            rx_mbps: 1.0,
            tx_mbps: 50.0,
        });
        let ul_after_cut = match cut {
            ShaperAction::SetRates { ul_kbps, .. } => ul_kbps,
            ShaperAction::NoChange => panic!("expected UL cut"),
        };

        // Clean high-load sample 500 ms after cut (1000 ms) must NOT ramp during 1500 ms hold.
        let hold = ctrl.step(ShaperSample {
            now_ms: 1000,
            rtt_ms: Some(15.0),
            rx_mbps: 1.0,
            tx_mbps: 45.0,
        });
        assert_eq!(hold, ShaperAction::NoChange);
        assert_eq!(ctrl.ul_kbps, ul_after_cut);
        assert_eq!(ctrl.ramps, 0);

        // Once 1500 ms hold has elapsed (2100 ms), clean high load ramps up.
        let ramp = ctrl.step(ShaperSample {
            now_ms: 2100,
            rtt_ms: Some(15.0),
            rx_mbps: 1.0,
            tx_mbps: 45.0,
        });
        assert!(matches!(
            ramp,
            ShaperAction::SetRates { ul_kbps, .. } if ul_kbps > ul_after_cut
        ));
        assert_eq!(ctrl.ramps, 1);
    }

    #[test]
    fn idle_none_rtt_does_not_poison_baseline() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(12.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });
        ctrl.step(ShaperSample {
            now_ms: 300,
            rtt_ms: Some(40.0),
            rx_mbps: 100.0,
            tx_mbps: 1.0,
        });
        let base_after_load = ctrl.baseline_rtt_ms.unwrap();
        assert_eq!(ctrl.last_rtt_ms, Some(40.0));

        for i in 1..=5 {
            ctrl.step(ShaperSample {
                now_ms: 300 + i * 1000,
                rtt_ms: None,
                rx_mbps: 0.0,
                tx_mbps: 0.0,
            });
        }
        assert!((ctrl.baseline_rtt_ms.unwrap() - base_after_load).abs() < 1e-9);
        assert_eq!(ctrl.last_rtt_ms, Some(40.0));
    }

    #[test]
    fn idle_decays_back_toward_base_rate() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.dl_kbps = 60_000;
        for i in 1..=35 {
            ctrl.step(ShaperSample {
                now_ms: i * 1000,
                rtt_ms: Some(25.0),
                rx_mbps: 0.0,
                tx_mbps: 0.0,
            });
        }
        assert_eq!(ctrl.dl_kbps, ctrl.cfg.base_dl_kbps);
    }

    #[test]
    fn parses_shaper_modes_and_presets() {
        assert_eq!(ShaperMode::parse("on"), Some(ShaperMode::On));
        assert_eq!(ShaperMode::parse("auto"), Some(ShaperMode::On));
        assert_eq!(ShaperMode::parse("off"), Some(ShaperMode::Off));
        assert_eq!(ShaperMode::parse("bogus"), None);
    }

    #[test]
    fn jittery_weak_cellular_adapts_bloat_threshold_instead_of_crushing_rate() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(20.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });

        // Alternating 18-35 ms unloaded/clean radio jitter adapts effective threshold upward.
        for i in 1..=16 {
            let rtt = if i % 2 == 1 { 35.0 } else { 18.0 };
            ctrl.step(ShaperSample {
                now_ms: i * 300,
                rtt_ms: Some(rtt),
                rx_mbps: 0.2,
                tx_mbps: 0.1,
            });
        }
        assert!(
            ctrl.effective_delay_threshold_ms() > 45.0,
            "expected adapted threshold > 45 ms, got {}",
            ctrl.effective_delay_threshold_ms()
        );
        assert_eq!(ctrl.cuts, 0);

        // Two 60 ms jitter samples stay within adapted threshold (~40 ms delta < ~51 ms) -> no false cuts.
        ctrl.step(ShaperSample {
            now_ms: 5_100,
            rtt_ms: Some(60.0),
            rx_mbps: 20.0,
            tx_mbps: 15.0,
        });
        ctrl.step(ShaperSample {
            now_ms: 5_400,
            rtt_ms: Some(60.0),
            rx_mbps: 20.0,
            tx_mbps: 15.0,
        });
        assert_eq!(ctrl.cuts, 0);
        assert!(ctrl.ul_kbps >= ctrl.cfg.base_ul_kbps);

        // Genuine 130 ms bufferbloat spike still cuts cleanly.
        let a = ctrl.step(ShaperSample {
            now_ms: 5_800,
            rtt_ms: Some(130.0),
            rx_mbps: 20.0,
            tx_mbps: 15.0,
        });
        assert!(matches!(a, ShaperAction::SetRates { dl_kbps, ul_kbps } if dl_kbps < 200_000 && ul_kbps < 80_000));
        assert_eq!(ctrl.cuts, 1);
    }
}
