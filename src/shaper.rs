use std::process::Command;

/// User-selectable adaptive CAKE shaper profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaperMode {
    /// Balanced adaptive CAKE (30 ms bloat threshold, up to 650 Mbps DL / 150 Mbps UL).
    #[default]
    Auto,
    /// Tighter low-latency CAKE (15 ms bloat threshold, up to 400 Mbps DL / 80 Mbps UL).
    LowLatency,
    /// Shaper disabled (tears down CAKE and restores raw fq_codel).
    Off,
}

impl ShaperMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ShaperMode::Auto => "auto",
            ShaperMode::LowLatency => "low-latency",
            ShaperMode::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "on" | "cake" | "balanced" => Some(ShaperMode::Auto),
            "low-latency" | "lowlatency" | "strict" | "gaming" => Some(ShaperMode::LowLatency),
            "off" | "disable" | "disabled" | "none" => Some(ShaperMode::Off),
            _ => None,
        }
    }

    pub fn config(self) -> ShaperConfig {
        match self {
            ShaperMode::Auto | ShaperMode::Off => ShaperConfig::default(),
            ShaperMode::LowLatency => ShaperConfig {
                min_dl_kbps: 10_000,
                base_dl_kbps: 150_000,
                max_dl_kbps: 400_000,
                min_ul_kbps: 5_000,
                base_ul_kbps: 30_000,
                max_ul_kbps: 80_000,
                delay_threshold_ms: 15.0,
                clean_threshold_ms: 10.0,
                active_rx_mbps: 1.0,
                active_tx_mbps: 0.4,
                ramp_load_ratio: 0.60,
                cut_cooldown_ms: 300,
                ramp_cooldown_ms: 500,
            },
        }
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
    /// RTT increase above baseline (ms) that triggers an immediate bandwidth cut.
    pub delay_threshold_ms: f64,
    /// RTT increase above baseline (ms) below which we allow ramping up under load.
    pub clean_threshold_ms: f64,
    /// Minimum RX/TX Mbps to consider the link actively loaded.
    pub active_rx_mbps: f64,
    pub active_tx_mbps: f64,
    /// Fraction of current ceiling that must be utilized before ramping up.
    pub ramp_load_ratio: f64,
    /// Minimum milliseconds between consecutive cuts to avoid over-collapsing on one spike.
    pub cut_cooldown_ms: u64,
    /// Minimum milliseconds between consecutive ramps.
    pub ramp_cooldown_ms: u64,
}

impl Default for ShaperConfig {
    fn default() -> Self {
        Self {
            min_dl_kbps: 15_000,   // 15 Mbps floor
            base_dl_kbps: 200_000, // 200 Mbps starting / idle target
            max_dl_kbps: 650_000,  // 650 Mbps ceiling
            min_ul_kbps: 5_000,    // 5 Mbps floor
            base_ul_kbps: 45_000,  // 45 Mbps starting / idle target
            max_ul_kbps: 150_000,  // 150 Mbps ceiling
            delay_threshold_ms: 30.0,
            clean_threshold_ms: 18.0,
            active_rx_mbps: 1.5,
            active_tx_mbps: 0.5,
            ramp_load_ratio: 0.55,
            cut_cooldown_ms: 350,
            ramp_cooldown_ms: 400,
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
    last_cut_ms: Option<u64>,
    last_ramp_ms: Option<u64>,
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
            last_cut_ms: None,
            last_ramp_ms: None,
            cuts: 0,
            ramps: 0,
        }
    }

    pub fn step(&mut self, sample: ShaperSample) -> ShaperAction {
        let rx_loaded = sample.rx_mbps >= self.cfg.active_rx_mbps;
        let tx_loaded = sample.tx_mbps >= self.cfg.active_tx_mbps;
        let loaded = rx_loaded || tx_loaded;

        self.last_rtt_ms = sample.rtt_ms;

        // Update asymmetric EWMA baseline RTT: fast downward, very slow upward so bloat never
        // poisons the baseline.
        if let Some(rtt) = sample.rtt_ms
            && rtt.is_finite()
            && rtt > 0.0
        {
            self.baseline_rtt_ms = Some(match self.baseline_rtt_ms {
                None => rtt,
                Some(base) if rtt < base => base + 0.25 * (rtt - base),
                Some(base) if !loaded => base + 0.05 * (rtt - base),
                Some(base) => base + 0.005 * (rtt - base),
            });
        }

        if !loaded {
            // Gently decay back toward base rates when idle so the next burst starts fresh.
            self.dl_kbps = drift_toward(self.dl_kbps, self.cfg.base_dl_kbps, 5_000);
            self.ul_kbps = drift_toward(self.ul_kbps, self.cfg.base_ul_kbps, 2_000);
            return self.maybe_emit_change();
        }

        let bloated = match (sample.rtt_ms, self.baseline_rtt_ms) {
            (None, _) => true, // ICMP timeout during active transfer = severe bloat/drop
            (Some(rtt), Some(base)) => (rtt - base) >= self.cfg.delay_threshold_ms,
            (Some(_), None) => false,
        };

        if bloated {
            let cooldown_ok = self
                .last_cut_ms
                .is_none_or(|t| sample.now_ms.saturating_sub(t) >= self.cfg.cut_cooldown_ms);
            if cooldown_ok {
                let mut did_cut = false;
                if rx_loaded {
                    let achieved_kbps = (sample.rx_mbps * 1000.0).round() as u32;
                    let by_cur = (self.dl_kbps as f64 * 0.78).round() as u32;
                    let by_ach = (achieved_kbps as f64 * 0.85).round() as u32;
                    let next = by_cur.min(by_ach.max(self.cfg.min_dl_kbps));
                    let clamped = next.clamp(self.cfg.min_dl_kbps, self.cfg.max_dl_kbps);
                    if clamped < self.dl_kbps {
                        self.dl_kbps = clamped;
                        did_cut = true;
                    }
                }
                if tx_loaded {
                    let achieved_kbps = (sample.tx_mbps * 1000.0).round() as u32;
                    let by_cur = (self.ul_kbps as f64 * 0.78).round() as u32;
                    let by_ach = (achieved_kbps as f64 * 0.85).round() as u32;
                    let next = by_cur.min(by_ach.max(self.cfg.min_ul_kbps));
                    let clamped = next.clamp(self.cfg.min_ul_kbps, self.cfg.max_ul_kbps);
                    if clamped < self.ul_kbps {
                        self.ul_kbps = clamped;
                        did_cut = true;
                    }
                }
                if did_cut {
                    self.last_cut_ms = Some(sample.now_ms);
                    self.cuts += 1;
                }
            }
            return self.maybe_emit_change();
        }

        let clean = match (sample.rtt_ms, self.baseline_rtt_ms) {
            (Some(rtt), Some(base)) => (rtt - base) <= self.cfg.clean_threshold_ms,
            _ => false,
        };

        if clean {
            let cooldown_ok = self
                .last_ramp_ms
                .is_none_or(|t| sample.now_ms.saturating_sub(t) >= self.cfg.ramp_cooldown_ms);
            if cooldown_ok {
                let mut did_ramp = false;
                let rx_kbps = sample.rx_mbps * 1000.0;
                if rx_loaded
                    && rx_kbps >= (self.dl_kbps as f64) * self.cfg.ramp_load_ratio
                    && self.dl_kbps < self.cfg.max_dl_kbps
                {
                    let step = ((self.dl_kbps as f64) * 0.08).round() as u32 + 5_000;
                    self.dl_kbps = self.dl_kbps.saturating_add(step).min(self.cfg.max_dl_kbps);
                    did_ramp = true;
                }
                let tx_kbps = sample.tx_mbps * 1000.0;
                if tx_loaded
                    && tx_kbps >= (self.ul_kbps as f64) * self.cfg.ramp_load_ratio
                    && self.ul_kbps < self.cfg.max_ul_kbps
                {
                    let step = ((self.ul_kbps as f64) * 0.08).round() as u32 + 2_000;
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
        let a1 = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: Some(120.0),
            rx_mbps: 140.0,
            tx_mbps: 2.0,
        });
        match a1 {
            ShaperAction::SetRates { dl_kbps, ul_kbps } => {
                // Should cut below achieved 140 Mbps (~119 Mbps)
                assert!(dl_kbps <= 125_000, "expected dl cut <= 125 Mbps, got {dl_kbps}");
                assert!(dl_kbps >= ctrl.cfg.min_dl_kbps);
                assert!(ul_kbps < ctrl.cfg.base_ul_kbps);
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
    fn timeout_during_load_triggers_cut() {
        let mut ctrl = ShaperController::new(ShaperConfig::default());
        ctrl.step(ShaperSample {
            now_ms: 0,
            rtt_ms: Some(25.0),
            rx_mbps: 0.0,
            tx_mbps: 0.0,
        });
        let a = ctrl.step(ShaperSample {
            now_ms: 500,
            rtt_ms: None,
            rx_mbps: 90.0,
            tx_mbps: 0.2,
        });
        assert!(matches!(a, ShaperAction::SetRates { dl_kbps, .. } if dl_kbps < 90_000));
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
        assert_eq!(ShaperMode::parse("auto"), Some(ShaperMode::Auto));
        assert_eq!(ShaperMode::parse("low-latency"), Some(ShaperMode::LowLatency));
        assert_eq!(ShaperMode::parse("strict"), Some(ShaperMode::LowLatency));
        assert_eq!(ShaperMode::parse("off"), Some(ShaperMode::Off));
        assert_eq!(ShaperMode::parse("bogus"), None);
        assert!(ShaperMode::LowLatency.config().delay_threshold_ms < ShaperMode::Auto.config().delay_threshold_ms);
    }
}
