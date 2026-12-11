use std::collections::HashMap;
use std::io;
use std::process::Command;

use crate::state::{CellularSignal, CellularTier};

/// Discovered NetworkManager uplink device (Wi-Fi or WWAN).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NmDevice {
    /// NetworkManager control device name (e.g. `wlp0s20f3`, `wwan0mbim0`).
    pub nm_device: String,
    /// Linux IP network interface name (e.g. `wlp0s20f3`, `wwan0`).
    pub ip_iface: String,
    /// NetworkManager device type (`wifi` or `gsm`).
    pub dev_type: String,
    /// Active connection name (e.g. `powerfamily_5g`, `Telia 5G`).
    pub connection: String,
    /// Current kernel IPv4 default route metric (if present in `/proc/net/route`).
    pub route_metric: Option<u32>,
    /// Current kernel IPv6 default route metric (if present in `/proc/net/ipv6_route`).
    pub route_metric_v6: Option<u32>,
}

/// Snapshot of active Wi-Fi and WWAN uplinks on the host.
#[derive(Debug, Clone, Default)]
pub struct UplinkSnapshot {
    pub wifi: Option<NmDevice>,
    pub wwan: Option<NmDevice>,
}

/// ModemManager cellular status summary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModemInfo {
    pub roaming: bool,
    pub access_tech: Option<String>,
    pub current_tier: Option<CellularTier>,
    pub signal: CellularSignal,
}

/// Query NetworkManager for currently connected Wi-Fi and WWAN devices and enrich
/// them with live kernel default-route metrics from `/proc/net/route`.
pub fn discover_uplinks() -> io::Result<UplinkSnapshot> {
    let out = Command::new("nmcli")
        .args([
            "-t",
            "-f",
            "GENERAL.DEVICE,GENERAL.TYPE,GENERAL.STATE,GENERAL.CONNECTION,GENERAL.IP-IFACE",
            "device",
            "show",
        ])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "nmcli device show failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }

    let metrics = read_default_route_metrics().unwrap_or_default();
    let metrics_v6 = read_default_ipv6_route_metrics().unwrap_or_default();
    Ok(parse_nmcli_device_show(
        &String::from_utf8_lossy(&out.stdout),
        &metrics,
        &metrics_v6,
    ))
}

/// Apply runtime-only metric, DNS priority, and optional IPv6 default-route suppression
/// to the Wi-Fi device via NetworkManager.
///
/// Important: We ONLY ever call `nmcli device modify` on the Wi-Fi device, never on
/// the WWAN/GSM device (`wwan0mbim0`), because NM's `Reapply` on static MBIM bearers
/// can drop the WWAN IPv4 address.
pub fn apply_wifi_steering(
    wifi_nm_device: &str,
    route_metric: u32,
    dns_priority: i32,
    ipv6_never_default: Option<bool>,
) -> io::Result<bool> {
    let metric_s = route_metric.to_string();
    let dns_s = dns_priority.to_string();
    let base_args = [
        "device",
        "modify",
        wifi_nm_device,
        "ipv4.route-metric",
        &metric_s,
        "ipv6.route-metric",
        &metric_s,
        "ipv4.dns-priority",
        &dns_s,
        "ipv6.dns-priority",
        &dns_s,
    ];

    let mut args: Vec<&str> = base_args.to_vec();
    if let Some(never_def) = ipv6_never_default {
        args.push("ipv6.never-default");
        args.push(if never_def { "yes" } else { "no" });
    }

    let out = Command::new("nmcli").args(&args).output()?;
    if out.status.success() {
        return Ok(ipv6_never_default.is_some());
    }

    // Some Wi-Fi profiles have `ipv6.method=disabled` which may reject `ipv6.never-default`;
    // retry with base steering args so IPv4 steering still succeeds, and report `false` so
    // the caller does not falsely record the IPv6 setting as applied.
    if ipv6_never_default.is_some() {
        let retry = Command::new("nmcli").args(base_args).output()?;
        if retry.status.success() {
            return Ok(false);
        }
        return Err(io::Error::other(format!(
            "nmcli device modify {wifi_nm_device} failed: {}",
            String::from_utf8_lossy(&retry.stderr).trim()
        )));
    }

    Err(io::Error::other(format!(
        "nmcli device modify {wifi_nm_device} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// Restore only `ipv6.never-default=no` on a Wi-Fi device (used on clean daemon shutdown).
pub fn restore_wifi_ipv6_default(wifi_nm_device: &str) -> io::Result<()> {
    let out = Command::new("nmcli")
        .args(["device", "modify", wifi_nm_device, "ipv6.never-default", "no"])
        .output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "nmcli device modify {wifi_nm_device} ipv6.never-default no failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// Ask NetworkManager asynchronously to refresh its connectivity check so stale +20000 penalties clear promptly.
pub fn trigger_nm_connectivity_check() {
    std::thread::spawn(|| {
        let _ = Command::new("nmcli")
            .args(["networking", "connectivity", "check"])
            .status();
    });
}

/// Switch cellular allowed/preferred radio modes (and `ngran-1` band mask) via ModemManager (`mmcli`).
pub fn apply_cellular_tier(tier: CellularTier) -> io::Result<()> {
    let (allowed, preferred) = match tier {
        CellularTier::Auto5g | CellularTier::NoN15g => ("3g|4g|5g", "5g"),
        CellularTier::Prefer4g => ("4g|5g", "4g"),
        CellularTier::Only4g => ("4g", "none"),
    };

    // Inspect current/supported bands so we only touch bands when switching into or out of `5g-no-n1`.
    let band_state = Command::new("mmcli")
        .args(["-m", "any", "-K"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_mmcli_bands(&String::from_utf8_lossy(&o.stdout)));

    if tier == CellularTier::NoN15g {
        let Some((supported, current)) = band_state else {
            return Err(io::Error::other(
                "mmcli failed to query modem bands for 5g-no-n1",
            ));
        };
        let source = if !current.is_empty() {
            &current
        } else {
            &supported
        };
        let Some(filtered) = bands_without_n1(source) else {
            return Err(io::Error::other(
                "modem has no alternative 5G bands besides ngran-1",
            ));
        };
        let out = Command::new("mmcli")
            .args([
                "-m",
                "any",
                &format!("--set-allowed-modes={allowed}"),
                &format!("--set-preferred-mode={preferred}"),
            ])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "mmcli set-allowed-modes ({}) failed: {}",
                tier.as_str(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let bout = Command::new("mmcli")
            .args(["-m", "any", &format!("--set-current-bands={filtered}")])
            .output()?;
        if !bout.status.success() {
            return Err(io::Error::other(format!(
                "mmcli set-current-bands (5g-no-n1) failed: {}",
                String::from_utf8_lossy(&bout.stderr).trim()
            )));
        }
        return Ok(());
    }

    // For all other tiers (`5g-auto`, `4g-pref`, `4g-only`), restore all default bands (`any`)
    // if `ngran-1` was previously masked off.
    if let Some((supported, current)) = band_state
        && is_n1_masked(&supported, &current)
    {
        let bout = Command::new("mmcli")
            .args(["-m", "any", "--set-current-bands=any"])
            .output()?;
        if !bout.status.success() {
            return Err(io::Error::other(format!(
                "mmcli set-current-bands=any failed: {}",
                String::from_utf8_lossy(&bout.stderr).trim()
            )));
        }
    }

    let out = Command::new("mmcli")
        .args([
            "-m",
            "any",
            &format!("--set-allowed-modes={allowed}"),
            &format!("--set-preferred-mode={preferred}"),
        ])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "mmcli set-allowed-modes ({}) failed: {}",
            tier.as_str(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Bounce the active WWAN NetworkManager connection (`down` + `up`) to clear a wedged bearer/CGNAT.
pub fn reconnect_wwan_connection(connection_name: &str) -> io::Result<()> {
    let _ = Command::new("nmcli")
        .args(["connection", "down", connection_name])
        .output();

    let out = Command::new("nmcli")
        .args(["connection", "up", connection_name])
        .output()?;

    if !out.status.success() {
        return Err(io::Error::other(format!(
            "nmcli connection up '{connection_name}' failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Best-effort query of cellular roaming state, active radio technology, current modes,
/// and extended RSRP/SINR signal metrics via `mmcli`.
pub fn query_modem_info(enable_signal_polling: bool) -> ModemInfo {
    let Ok(out) = Command::new("mmcli").args(["-m", "any", "-K"]).output() else {
        return ModemInfo::default();
    };
    if !out.status.success() {
        return ModemInfo::default();
    }
    let mut info = parse_mmcli_info(&String::from_utf8_lossy(&out.stdout));

    if let Ok(sig_out) = Command::new("mmcli")
        .args(["-m", "any", "--signal-get", "-K"])
        .output()
        && sig_out.status.success()
    {
        let (refresh_rate, rsrp, sinr) = parse_mmcli_signal(
            &String::from_utf8_lossy(&sig_out.stdout),
            info.access_tech.as_deref(),
        );
        info.signal.rsrp_dbm = rsrp;
        info.signal.sinr_db = sinr;

        // Enable lightweight passive signal polling (15s) in ModemManager once so
        // RSRP/SINR populate automatically without waking data bearers.
        if enable_signal_polling && refresh_rate == Some(0) && rsrp.is_none() {
            let _ = Command::new("mmcli")
                .args(["-m", "any", "--signal-setup=15"])
                .output();
        }
    }

    info
}

/// Disable ModemManager periodic signal polling on clean daemon shutdown.
pub fn disable_modem_signal_polling() {
    let _ = Command::new("mmcli")
        .args(["-m", "any", "--signal-setup=0"])
        .output();
}

/// Read live IPv4 default route metrics per interface from `/proc/net/route`.
pub fn read_default_route_metrics() -> io::Result<HashMap<String, u32>> {
    let content = std::fs::read_to_string("/proc/net/route")?;
    Ok(parse_proc_net_route_metrics(&content))
}

/// Pure parser for `/proc/net/route` default routes (`Destination == 00000000`, `Mask == 00000000`).
pub fn parse_proc_net_route_metrics(content: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for line in content.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 {
            continue;
        }
        let iface = cols[0];
        let dest = cols[1];
        let flags = u32::from_str_radix(cols[3], 16).unwrap_or(0);
        let metric = cols[6].parse::<u32>().ok();
        let mask = cols[7];

        // RTF_UP = 0x1
        if dest == "00000000" && mask == "00000000" && (flags & 0x1) != 0
            && let Some(m) = metric {
                map.entry(iface.to_string())
                    .and_modify(|cur: &mut u32| {
                        if m < *cur {
                            *cur = m;
                        }
                    })
                    .or_insert(m);
            }
    }
    map
}

/// Read live IPv6 default route metrics per interface from `ip -6 route show table main default`,
/// falling back to `/proc/net/ipv6_route` if `ip` is unavailable.
pub fn read_default_ipv6_route_metrics() -> io::Result<HashMap<String, u32>> {
    if let Ok(out) = Command::new("ip")
        .args(["-6", "route", "show", "table", "main", "default"])
        .output()
        && out.status.success()
    {
        return Ok(parse_ip6_default_routes(&String::from_utf8_lossy(&out.stdout)));
    }
    let content = std::fs::read_to_string("/proc/net/ipv6_route")?;
    Ok(parse_proc_net_ipv6_route_metrics(&content))
}

/// Pure parser for `ip -6 route show table main default` output.
pub fn parse_ip6_default_routes(output: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let line = line.trim();
        if !line.starts_with("default ") {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        if tokens.iter().any(|&t| t == "from") {
            continue;
        }
        let mut dev: Option<&str> = None;
        let mut metric: u32 = 1024;
        let mut i = 1;
        while i < tokens.len() {
            match tokens[i] {
                "dev" if i + 1 < tokens.len() => {
                    dev = Some(tokens[i + 1]);
                    i += 2;
                }
                "metric" if i + 1 < tokens.len() => {
                    if let Ok(m) = tokens[i + 1].parse::<u32>() {
                        metric = m;
                    }
                    i += 2;
                }
                _ => i += 1,
            }
        }
        let Some(iface) = dev else {
            continue;
        };
        if iface == "lo" {
            continue;
        }
        map.entry(iface.to_string())
            .and_modify(|cur: &mut u32| {
                if metric < *cur {
                    *cur = metric;
                }
            })
            .or_insert(metric);
    }
    map
}

/// Pure parser for `/proc/net/ipv6_route` default routes (`::/0` without source prefix, up, non-reject, non-loopback).
pub fn parse_proc_net_ipv6_route_metrics(content: &str) -> HashMap<String, u32> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        let dest = cols[0];
        let plen = cols[1];
        let src_plen = cols[3];
        let metric = u32::from_str_radix(cols[5], 16).ok();
        let flags = u32::from_str_radix(cols[8], 16).unwrap_or(0);
        let iface = cols[9];

        // RTF_UP = 0x1, RTF_REJECT = 0x0200
        if dest == "00000000000000000000000000000000"
            && plen == "00"
            && src_plen == "00"
            && iface != "lo"
            && (flags & 0x1) != 0
            && (flags & 0x0000_0200) == 0
            && let Some(m) = metric
        {
            map.entry(iface.to_string())
                .and_modify(|cur: &mut u32| {
                    if m < *cur {
                        *cur = m;
                    }
                })
                .or_insert(m);
        }
    }
    map
}

/// Pure parser for `nmcli -t -f ... device show` output.
pub fn parse_nmcli_device_show(
    output: &str,
    default_metrics: &HashMap<String, u32>,
    default_metrics_v6: &HashMap<String, u32>,
) -> UplinkSnapshot {
    let mut snap = UplinkSnapshot::default();

    for block in output.split("\n\n") {
        let mut nm_device = String::new();
        let mut dev_type = String::new();
        let mut state = String::new();
        let mut connection = String::new();
        let mut ip_iface = String::new();

        for line in block.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, val)) = line.split_once(':') else {
                continue;
            };
            match key {
                "GENERAL.DEVICE" => nm_device = val.to_string(),
                "GENERAL.TYPE" => dev_type = val.to_string(),
                "GENERAL.STATE" => state = val.to_string(),
                "GENERAL.CONNECTION" => connection = val.to_string(),
                "GENERAL.IP-IFACE" => ip_iface = val.to_string(),
                _ => {}
            }
        }

        if !state.starts_with("100") || nm_device.is_empty() || ip_iface.is_empty() {
            continue;
        }

        let metric = default_metrics.get(&ip_iface).copied();
        let metric_v6 = default_metrics_v6.get(&ip_iface).copied();
        let dev = NmDevice {
            nm_device,
            ip_iface,
            dev_type: dev_type.clone(),
            connection,
            route_metric: metric,
            route_metric_v6: metric_v6,
        };

        if dev_type == "wifi" && snap.wifi.is_none() {
            snap.wifi = Some(dev);
        } else if (dev_type == "gsm" || dev_type == "cdma") && snap.wwan.is_none() {
            snap.wwan = Some(dev);
        }
    }

    snap
}

/// Pure parser for `mmcli -m any -K` roaming, access technology, signal quality, and current modes.
pub fn parse_mmcli_info(output: &str) -> ModemInfo {
    let mut info = ModemInfo::default();
    let mut techs: Vec<String> = Vec::new();
    let (supported_bands, current_bands) = parse_mmcli_bands(output);

    for line in output.lines() {
        let line = line.trim();
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key == "modem.3gpp.registration-state" || key == "modem.3gpp.registration" {
            info.roaming = val.eq_ignore_ascii_case("roaming");
        } else if key.starts_with("modem.generic.access-technologies.value[")
            && !val.is_empty()
            && val != "--"
        {
            techs.push(val.to_string());
        } else if key == "modem.generic.signal-quality.value" {
            if let Ok(pct) = val.parse::<u8>() {
                info.signal.quality_pct = Some(pct.min(100));
            }
        } else if key == "modem.generic.current-modes" {
            info.current_tier = parse_current_modes(val);
        }
    }

    if info.current_tier == Some(CellularTier::Auto5g)
        && is_n1_masked(&supported_bands, &current_bands)
    {
        info.current_tier = Some(CellularTier::NoN15g);
    }

    if !techs.is_empty() {
        info.access_tech = Some(techs.join("+"));
    }
    info
}

/// Pure parser for `modem.generic.supported-bands.value[...]` and `current-bands.value[...]`.
pub fn parse_mmcli_bands(output: &str) -> (Vec<String>, Vec<String>) {
    let mut supported = Vec::new();
    let mut current = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if val.is_empty() || val == "--" {
            continue;
        }
        if key.starts_with("modem.generic.supported-bands.value[") {
            supported.push(val.to_string());
        } else if key.starts_with("modem.generic.current-bands.value[") {
            current.push(val.to_string());
        }
    }
    (supported, current)
}

/// Returns true when the modem supports `ngran-1` but it is currently excluded from `current_bands`.
pub fn is_n1_masked(supported: &[String], current: &[String]) -> bool {
    supported.iter().any(|b| b == "ngran-1")
        && !current.is_empty()
        && !current.iter().any(|b| b == "ngran-1")
}

/// Pure band filter that drops `ngran-1` only when at least one other `ngran-*` band remains.
pub fn bands_without_n1(bands: &[String]) -> Option<String> {
    let filtered: Vec<&str> = bands
        .iter()
        .map(String::as_str)
        .filter(|&b| b != "ngran-1")
        .collect();
    let has_other_5g = filtered.iter().any(|b| b.starts_with("ngran-"));
    if !has_other_5g {
        return None;
    }
    Some(filtered.join("|"))
}

/// Pure parser for `modem.generic.current-modes` (e.g. `allowed: 3g, 4g, 5g; preferred: 5g`).
pub fn parse_current_modes(val: &str) -> Option<CellularTier> {
    let lower = val.to_ascii_lowercase();
    let (allowed_part, pref_part) = lower.split_once(';').unwrap_or((&lower, ""));
    let allowed = allowed_part
        .trim()
        .strip_prefix("allowed:")
        .unwrap_or(allowed_part);
    let pref = pref_part
        .trim()
        .strip_prefix("preferred:")
        .unwrap_or(pref_part)
        .trim();

    let has_4g = allowed.contains("4g");
    let has_5g = allowed.contains("5g");

    if has_5g && pref == "4g" {
        Some(CellularTier::Prefer4g)
    } else if has_5g {
        Some(CellularTier::Auto5g)
    } else if has_4g {
        Some(CellularTier::Only4g)
    } else {
        None
    }
}

/// Pure parser for `mmcli -m any --signal-get -K`.
/// Returns `(refresh_rate_secs, rsrp_dbm, sinr_db)` while filtering Qualcomm/MBIM sentinel values
/// such as `-156.0 dBm` / `-23.0 dB` reported for inactive RATs.
pub fn parse_mmcli_signal(
    output: &str,
    access_tech: Option<&str>,
) -> (Option<u32>, Option<f64>, Option<f64>) {
    let mut refresh_rate: Option<u32> = None;
    let mut nr_rsrp: Option<f64> = None;
    let mut nr_snr: Option<f64> = None;
    let mut lte_rsrp: Option<f64> = None;
    let mut lte_snr: Option<f64> = None;

    let valid_rsrp = |v: f64| v > -150.0 && v < 0.0;
    let valid_snr = |v: f64| v > -22.5 && v < 50.0;

    for line in output.lines() {
        let line = line.trim();
        let Some((key, val)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if val.is_empty() || val == "--" {
            continue;
        }
        match key {
            "modem.signal.refresh.rate" => {
                refresh_rate = val.parse::<u32>().ok();
            }
            "modem.signal.5g.rsrp" => {
                if let Ok(v) = val.parse::<f64>()
                    && valid_rsrp(v) {
                        nr_rsrp = Some(v);
                    }
            }
            "modem.signal.5g.snr" => {
                if let Ok(v) = val.parse::<f64>()
                    && valid_snr(v)
                {
                    nr_snr = Some(v);
                }
            }
            "modem.signal.lte.rsrp" => {
                if let Ok(v) = val.parse::<f64>()
                    && valid_rsrp(v) {
                        lte_rsrp = Some(v);
                    }
            }
            "modem.signal.lte.snr" => {
                if let Ok(v) = val.parse::<f64>()
                    && valid_snr(v)
                {
                    lte_snr = Some(v);
                }
            }
            _ => {}
        }
    }

    // Discard SNR when its corresponding RAT has no valid RSRP (avoids sentinel -23.0 dB).
    if nr_rsrp.is_none() {
        nr_snr = None;
    }
    if lte_rsrp.is_none() {
        lte_snr = None;
    }

    let prefer_nr = access_tech.is_some_and(|t| t.contains("5gnr"));
    let (rsrp, snr) = if prefer_nr && nr_rsrp.is_some() {
        (nr_rsrp, nr_snr)
    } else if lte_rsrp.is_some() {
        (lte_rsrp, lte_snr)
    } else {
        (nr_rsrp, nr_snr)
    };

    (refresh_rate, rsrp, snr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_net_route_default_metrics() {
        let sample = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlp0s20f3\t00000000\t0109A8C0\t0003\t0\t0\t500\t00000000\t0\t0\t0
wwan0\t00000000\t325D460A\t0003\t0\t0\t700\t00000000\t0\t0\t0
wwan0\t305D460A\t00000000\t0001\t0\t0\t700\tFCFFFFFF\t0\t0\t0
wlp0s20f3\t0009A8C0\t00000000\t0001\t0\t0\t500\t00FFFFFF\t0\t0\t0
";
        let m = parse_proc_net_route_metrics(sample);
        assert_eq!(m.get("wlp0s20f3"), Some(&500));
        assert_eq!(m.get("wwan0"), Some(&700));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn parses_ip6_default_routes_main_table() {
        let sample = "\
default via fe80::2297:27ff:fe2f:b1f dev wlp0s20f3 proto ra metric 20900 pref medium
default from 2001:999:5030::/64 via fe80::1 dev wlp0s20f3 metric 100
unreachable default dev lo metric 4294967295
";
        let m = parse_ip6_default_routes(sample);
        assert_eq!(m.get("wlp0s20f3"), Some(&20900));
        assert_eq!(m.get("lo"), None);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn parses_proc_net_ipv6_route_default_metrics() {
        let sample = "\
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo
20010999503011b00000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000384 00000003 00000000 00000001 wlp0s20f3
00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe80000000000000229727fffe2f0b1f 000051a4 00000027 00000000 00000003 wlp0s20f3
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo
";
        let m = parse_proc_net_ipv6_route_metrics(sample);
        assert_eq!(m.get("wlp0s20f3"), Some(&20900));
        assert_eq!(m.get("lo"), None);
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn parses_nmcli_device_show_wifi_and_wwan() {
        let sample = "\
GENERAL.DEVICE:wwan0mbim0
GENERAL.TYPE:gsm
GENERAL.STATE:100 (connected)
GENERAL.CONNECTION:Telia 5G
GENERAL.IP-IFACE:wwan0

GENERAL.DEVICE:lo
GENERAL.TYPE:loopback
GENERAL.STATE:100 (connected (externally))
GENERAL.CONNECTION:lo
GENERAL.IP-IFACE:lo

GENERAL.DEVICE:wlp0s20f3
GENERAL.TYPE:wifi
GENERAL.STATE:100 (connected)
GENERAL.CONNECTION:powerfamily_5g
GENERAL.IP-IFACE:wlp0s20f3
";
        let mut metrics = HashMap::new();
        metrics.insert("wwan0".to_string(), 700);
        metrics.insert("wlp0s20f3".to_string(), 500);
        let mut metrics_v6 = HashMap::new();
        metrics_v6.insert("wlp0s20f3".to_string(), 20900);

        let snap = parse_nmcli_device_show(sample, &metrics, &metrics_v6);
        let wifi = snap.wifi.unwrap();
        assert_eq!(wifi.nm_device, "wlp0s20f3");
        assert_eq!(wifi.ip_iface, "wlp0s20f3");
        assert_eq!(wifi.connection, "powerfamily_5g");
        assert_eq!(wifi.route_metric, Some(500));
        assert_eq!(wifi.route_metric_v6, Some(20900));

        let wwan = snap.wwan.unwrap();
        assert_eq!(wwan.nm_device, "wwan0mbim0");
        assert_eq!(wwan.ip_iface, "wwan0");
        assert_eq!(wwan.connection, "Telia 5G");
        assert_eq!(wwan.route_metric, Some(700));
        assert_eq!(wwan.route_metric_v6, None);
    }

    #[test]
    fn parses_mmcli_roaming_access_tech_signal_and_modes() {
        let home_5g = "\
modem.generic.access-technologies.length : 1
modem.generic.access-technologies.value[1] : 5gnr
modem.generic.signal-quality.value : 34
modem.generic.current-modes : allowed: 3g, 4g, 5g; preferred: 5g
modem.3gpp.registration-state : home
";
        assert_eq!(
            parse_mmcli_info(home_5g),
            ModemInfo {
                roaming: false,
                access_tech: Some("5gnr".to_string()),
                current_tier: Some(CellularTier::Auto5g),
                signal: CellularSignal {
                    quality_pct: Some(34),
                    rsrp_dbm: None,
                    sinr_db: None,
                },
            }
        );

        let roam_nsa = "\
modem.generic.access-technologies.length : 2
modem.generic.access-technologies.value[1] : lte
modem.generic.access-technologies.value[2] : 5gnr
modem.generic.signal-quality.value : 62
modem.generic.current-modes : allowed: 4g, 5g; preferred: 4g
modem.3gpp.registration-state : roaming
";
        assert_eq!(
            parse_mmcli_info(roam_nsa),
            ModemInfo {
                roaming: true,
                access_tech: Some("lte+5gnr".to_string()),
                current_tier: Some(CellularTier::Prefer4g),
                signal: CellularSignal {
                    quality_pct: Some(62),
                    rsrp_dbm: None,
                    sinr_db: None,
                },
            }
        );

        assert_eq!(
            parse_current_modes("allowed: 4g; preferred: none"),
            Some(CellularTier::Only4g)
        );
    }

    #[test]
    fn parses_mmcli_signal_filters_sentinel_values() {
        let sa_sample = "\
modem.signal.refresh.rate         : 15
modem.signal.lte.rsrp             : -156.00
modem.signal.lte.snr              : -23.00
modem.signal.5g.rsrp              : -101.00
modem.signal.5g.snr               : 3.50
";
        assert_eq!(
            parse_mmcli_signal(sa_sample, Some("5gnr")),
            (Some(15), Some(-101.0), Some(3.5))
        );

        let lte_sample = "\
modem.signal.refresh.rate         : 15
modem.signal.lte.rsrp             : -86.00
modem.signal.lte.snr              : 14.00
modem.signal.5g.rsrp              : --
modem.signal.5g.snr               : --
";
        assert_eq!(
            parse_mmcli_signal(lte_sample, Some("lte")),
            (Some(15), Some(-86.0), Some(14.0))
        );
    }

    #[test]
    fn filters_negative_23_snr_sentinel_even_with_valid_rsrp() {
        let sentinel_sample = "\
modem.signal.refresh.rate         : 15
modem.signal.lte.rsrp             : -110.00
modem.signal.lte.snr              : -23.00
modem.signal.5g.rsrp              : -156.00
modem.signal.5g.snr               : -23.00
";
        assert_eq!(
            parse_mmcli_signal(sentinel_sample, Some("lte+5gnr")),
            (Some(15), Some(-110.0), None)
        );
    }

    #[test]
    fn detects_and_filters_ngran_1_band_mask() {
        let masked_sample = "\
modem.generic.supported-bands.value[1] : eutran-1
modem.generic.supported-bands.value[2] : ngran-1
modem.generic.supported-bands.value[3] : ngran-28
modem.generic.supported-bands.value[4] : ngran-78
modem.generic.current-bands.value[1] : eutran-1
modem.generic.current-bands.value[2] : ngran-28
modem.generic.current-bands.value[3] : ngran-78
modem.generic.current-modes : allowed: 3g, 4g, 5g; preferred: 5g
";
        let info = parse_mmcli_info(masked_sample);
        assert_eq!(info.current_tier, Some(CellularTier::NoN15g));

        let (supported, current) = parse_mmcli_bands(masked_sample);
        assert!(is_n1_masked(&supported, &current));
        assert_eq!(
            bands_without_n1(&supported).as_deref(),
            Some("eutran-1|ngran-28|ngran-78")
        );
        // Must refuse to strip ngran-1 if no other 5G band exists.
        assert_eq!(
            bands_without_n1(&["eutran-1".to_string(), "ngran-1".to_string()]),
            None
        );
    }
}
