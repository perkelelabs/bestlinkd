mod nm;
mod probe;
mod shaper;
mod state;

use std::env;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::nm::{ModemInfo, UplinkSnapshot};
use crate::probe::ProbeConfig;
use crate::shaper::{
    ShaperAction, ShaperController, ShaperMode, ShaperSample, ShaperStatus,
};
use crate::state::{
    CellularSignal, CellularTier, Config, Link, LinkAvailability, Mode, ProbePlan, ProbeResult,
    StateMachine, TickInput, WwanAction, summarize_probe,
};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

struct SharedState {
    sm: StateMachine,
    uplinks: UplinkSnapshot,
    modem: ModemInfo,
    shaper: ShaperStatus,
    applied_wifi_metric: Option<u32>,
    applied_wifi_dns: Option<i32>,
    applied_wifi_v6_never_default: Option<bool>,
    applied_wifi_conn: Option<String>,
    pending_manual_tier: Option<CellularTier>,
    dry_run: bool,
    started_at: Instant,
    wake_seq: u64,
}

fn socket_path() -> PathBuf {
    if let Ok(dir) = env::var("XDG_RUNTIME_DIR")
        && !dir.is_empty() {
            return PathBuf::from(dir).join("bestlinkd.sock");
        }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/bestlinkd-{uid}.sock"))
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");

    let res = match cmd {
        "run" => cmd_run(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "mode" => cmd_mode(&args[1..]),
        "cellular" => cmd_cellular(&args[1..]),
        "shaper" => cmd_shaper(&args[1..]),
        "probe" => cmd_probe(),
        "help" | "-h" | "--help" => {
            print_usage();
            Ok(())
        }
        other => {
            eprintln!("Unknown command: {other}\n");
            print_usage();
            std::process::exit(2);
        }
    };

    if let Err(err) = res {
        eprintln!("bestlinkd: {err}");
        std::process::exit(1);
    }
}

fn print_usage() {
    println!(
        "\
bestlinkd - Quality-aware Wi-Fi / 5G uplink steering daemon

Usage:
  bestlinkd run [--interval <sec>] [--dry-run]   Run the steering daemon
  bestlinkd status [--json]                      Show live daemon status
  bestlinkd mode <auto|wifi|wwan>                Set steering mode
  bestlinkd cellular <5g|5g-no-n1|4g-pref|4g>    Set cellular radio tier
  bestlinkd shaper <on|off>                      Toggle WWAN CAKE shaper
  bestlinkd probe                                One-shot live probe of Wi-Fi and WWAN
  bestlinkd help                                 Show this help"
    );
}

fn cmd_probe() -> Result<(), String> {
    let uplinks = nm::discover_uplinks().map_err(|e| e.to_string())?;
    let cfg = ProbeConfig::default();

    let (wifi_res, wwan_res) = thread::scope(|s| {
        let w_handle = uplinks.wifi.as_ref().map(|dev| {
            let iface = dev.ip_iface.clone();
            let c = cfg.clone();
            s.spawn(move || probe::probe_interface(&iface, &c, true))
        });
        let c_handle = uplinks.wwan.as_ref().map(|dev| {
            let iface = dev.ip_iface.clone();
            let c = cfg.clone();
            s.spawn(move || probe::probe_interface(&iface, &c, false))
        });

        let w = w_handle.map(|h| h.join().expect("wifi probe thread panicked"));
        let c = c_handle.map(|h| h.join().expect("wwan probe thread panicked"));
        (w, c)
    });

    match (&uplinks.wifi, wifi_res) {
        (Some(dev), Some(Ok(p))) => {
            println!(
                "Wi-Fi  {} ({}) metric={:?} -> {} [http={}, dns={}, score={:.1}]",
                dev.ip_iface,
                dev.connection,
                dev.route_metric,
                summarize_probe(&p),
                p.http.as_str(),
                p.dns.as_str(),
                p.penalty_score()
            );
        }
        (Some(dev), Some(Err(e))) => {
            println!("Wi-Fi  {} ({}) -> probe error: {e}", dev.ip_iface, dev.connection);
        }
        _ => println!("Wi-Fi  disconnected"),
    }

    match (&uplinks.wwan, wwan_res) {
        (Some(dev), Some(Ok(p))) => {
            let modem = nm::query_modem_info(false);
            let tech = modem.access_tech.as_deref().unwrap_or("unknown");
            let sig = format_cellular_signal(&modem.signal);
            let sig_part = if sig.is_empty() {
                String::new()
            } else {
                format!(" signal=({sig})")
            };
            println!(
                "WWAN   {} ({}) tech={} metric={:?} roaming={}{} -> {} [http={}, dns={}, score={:.1}]",
                dev.ip_iface,
                dev.connection,
                tech,
                dev.route_metric,
                modem.roaming,
                sig_part,
                summarize_probe(&p),
                p.http.as_str(),
                p.dns.as_str(),
                p.penalty_score()
            );
        }
        (Some(dev), Some(Err(e))) => {
            println!("WWAN   {} ({}) -> probe error: {e}", dev.ip_iface, dev.connection);
        }
        _ => println!("WWAN   disconnected"),
    }

    Ok(())
}

fn send_ipc(cmd: &str) -> Result<String, String> {
    let path = socket_path();
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        format!(
            "cannot connect to daemon socket {}: {e} (is bestlinkd running?)",
            path.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
    writeln!(stream, "{cmd}").map_err(|e| e.to_string())?;
    stream.shutdown(std::net::Shutdown::Write).ok();

    let mut out = String::new();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => out.push_str(&line),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(out)
}

fn cmd_status(args: &[String]) -> Result<(), String> {
    let json = args.iter().any(|a| a == "--json");
    let resp = send_ipc(if json { "status-json" } else { "status" })?;
    print!("{resp}");
    Ok(())
}

fn cmd_mode(args: &[String]) -> Result<(), String> {
    let Some(val) = args.first() else {
        return Err("missing mode (expected: auto, wifi, or wwan)".to_string());
    };
    let Some(mode) = Mode::parse(val) else {
        return Err(format!("invalid mode '{val}' (expected: auto, wifi, or wwan)"));
    };
    let resp = send_ipc(&format!("mode {}", mode.as_str()))?;
    print!("{resp}");
    Ok(())
}

fn cmd_cellular(args: &[String]) -> Result<(), String> {
    let Some(val) = args.first() else {
        return Err("missing cellular tier (expected: 5g, 5g-no-n1, 4g-pref, or 4g)".to_string());
    };
    let Some(tier) = CellularTier::parse(val) else {
        return Err(format!(
            "invalid cellular tier '{val}' (expected: 5g, 5g-no-n1, 4g-pref, or 4g)"
        ));
    };
    let resp = send_ipc(&format!("cellular {}", tier.as_str()))?;
    print!("{resp}");
    Ok(())
}

fn cmd_shaper(args: &[String]) -> Result<(), String> {
    let Some(val) = args.first() else {
        return Err("missing shaper state (expected: on or off)".to_string());
    };
    let Some(mode) = ShaperMode::parse(val) else {
        return Err(format!("invalid shaper state '{val}' (expected: on or off)"));
    };
    let resp = send_ipc(&format!("shaper {}", mode.as_str()))?;
    print!("{resp}");
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let mut interval_sec: u64 = 3;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--interval" => {
                i += 1;
                let v = args.get(i).ok_or("--interval requires a value")?;
                interval_sec = v
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --interval value: {v}"))?
                    .max(2);
            }
            "--dry-run" => dry_run = true,
            other => return Err(format!("unknown run option: {other}")),
        }
        i += 1;
    }

    unsafe {
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
    }

    let sock_path = socket_path();
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("set_nonblocking failed: {e}"))?;

    let shared = Arc::new((
        Mutex::new(SharedState {
            sm: StateMachine::new(Config::default()),
            uplinks: UplinkSnapshot::default(),
            modem: ModemInfo::default(),
            shaper: ShaperStatus::default(),
            applied_wifi_metric: None,
            applied_wifi_dns: None,
            applied_wifi_v6_never_default: None,
            applied_wifi_conn: None,
            pending_manual_tier: None,
            dry_run,
            started_at: Instant::now(),
            wake_seq: 0,
        }),
        Condvar::new(),
    ));

    let has_net_admin = if dry_run {
        false
    } else {
        shaper::raise_net_admin_ambient()
    };
    if !dry_run && !has_net_admin {
        eprintln!(
            "[bestlinkd] CAKE shaper disabled (missing CAP_NET_ADMIN; run setcap cap_net_admin=ep ~/.local/bin/bestlinkd)"
        );
        shared.0.lock().unwrap().shaper.error = Some("missing CAP_NET_ADMIN".to_string());
    }

    let ipc_shared = Arc::clone(&shared);
    let ipc_thread = thread::spawn(move || run_ipc_loop(listener, ipc_shared));

    let shaper_shared = Arc::clone(&shared);
    let shaper_thread = thread::spawn(move || run_shaper_loop(shaper_shared, has_net_admin));

    eprintln!(
        "[bestlinkd] started (interval={}s, dry_run={}, socket={})",
        interval_sec,
        dry_run,
        sock_path.display()
    );

    let probe_interval = Duration::from_secs(interval_sec);
    let mut round: u64 = 0;
    let mut last_modem_check = Instant::now() - Duration::from_secs(120);

    while !SHUTDOWN.load(Ordering::SeqCst) {
        round = round.wrapping_add(1);

        // Execute any manual cellular tier request queued via IPC first.
        let manual_tier = {
            let mut guard = shared.0.lock().unwrap();
            guard.pending_manual_tier.take()
        };
        if let Some(tier) = manual_tier {
            execute_wwan_action(WwanAction::SetTier(tier), None, dry_run);
            last_modem_check = Instant::now() - Duration::from_secs(120);
        }

        let uplinks = match nm::discover_uplinks() {
            Ok(u) => u,
            Err(e) => {
                eprintln!("[bestlinkd] nmcli discovery error: {e}");
                let sig = current_route_signature();
                sleep_or_wake(&shared, probe_interval, &sig);
                continue;
            }
        };

        let avail = LinkAvailability {
            wifi_up: uplinks.wifi.as_ref().is_some_and(|w| w.route_metric.is_some()),
            wwan_up: uplinks.wwan.as_ref().is_some_and(|c| c.route_metric.is_some()),
        };

        // Refresh cellular roaming, access tech, current modes, and RSRP/SINR periodically.
        // Poll faster while actively confirming a cellular heal so each round gets fresh RF metrics.
        let modem_poll_interval = {
            let guard = shared.0.lock().unwrap();
            if guard.sm.wwan_heal_streak > 0 {
                Duration::from_secs(2)
            } else if guard.sm.active == Some(Link::Wwan) {
                Duration::from_secs(15)
            } else {
                Duration::from_secs(30)
            }
        };
        if uplinks.wwan.is_none() {
            let mut guard = shared.0.lock().unwrap();
            if guard.modem != ModemInfo::default() {
                guard.modem = ModemInfo::default();
                guard.sm.update_wwan_signal(CellularSignal::default());
            }
        } else if last_modem_check.elapsed() >= modem_poll_interval {
            let info = nm::query_modem_info(true);
            last_modem_check = Instant::now();
            let mut guard = shared.0.lock().unwrap();
            let now_ms = guard.started_at.elapsed().as_millis() as u64;
            if guard.sm.cfg.wwan_roaming != info.roaming {
                eprintln!("[bestlinkd] wwan roaming={}", info.roaming);
                guard.sm.cfg.wwan_roaming = info.roaming;
            }
            if let Some(detected_tier) = info.current_tier {
                let prev = guard.sm.cellular_tier;
                guard.sm.sync_cellular_tier(detected_tier, now_ms);
                if guard.sm.cellular_tier != prev {
                    eprintln!(
                        "[bestlinkd] synced initial cellular tier from modem: {}",
                        guard.sm.cellular_tier.as_str()
                    );
                }
            }
            guard.sm.update_wwan_signal(info.signal);
            guard.modem = info;
        }

        let (plan, cfg_snapshot) = {
            let guard = shared.0.lock().unwrap();
            (guard.sm.probe_plan(avail), guard.sm.cfg.clone())
        };

        let check_http_wifi = match plan {
            ProbePlan::Both => true,
            ProbePlan::WifiOnly => round % 4 == 1,
            ProbePlan::WwanOnly | ProbePlan::Idle => false,
        };

        let (wifi_probe, wwan_probe) = match plan {
            ProbePlan::Idle => (None, None),
            ProbePlan::WifiOnly => {
                let wifi_iface = uplinks.wifi.as_ref().map(|d| d.ip_iface.as_str());
                let w_res = wifi_iface.and_then(|iface| {
                    let pcfg = ProbeConfig {
                        check_http: check_http_wifi,
                        ..ProbeConfig::default()
                    };
                    probe::probe_interface(iface, &pcfg, true).ok()
                });

                // Check-before-switch: if Wi-Fi just came back degraded, immediately probe
                // WWAN in the same tick so we know whether WWAN is actually better!
                let c_res = if let Some(ref w) = w_res {
                    if w.is_degraded(&cfg_snapshot) {
                        uplinks.wwan.as_ref().and_then(|dev| {
                            probe::probe_interface(&dev.ip_iface, &ProbeConfig::default(), false).ok()
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };

                (w_res, c_res)
            }
            ProbePlan::WwanOnly => {
                let c_res = uplinks.wwan.as_ref().and_then(|dev| {
                    let pcfg = ProbeConfig {
                        check_http: round % 3 == 1,
                        ..ProbeConfig::default()
                    };
                    probe::probe_interface(&dev.ip_iface, &pcfg, false).ok()
                });
                (None, c_res)
            }
            ProbePlan::Both => {
                let wifi_iface = uplinks.wifi.as_ref().map(|d| d.ip_iface.clone());
                let wwan_iface = uplinks.wwan.as_ref().map(|d| d.ip_iface.clone());
                let (w_res, c_res) = thread::scope(|s| {
                    let wh = wifi_iface.map(|iface| {
                        s.spawn(move || {
                            probe::probe_interface(&iface, &ProbeConfig::default(), true).ok()
                        })
                    });
                    let ch = wwan_iface.map(|iface| {
                        s.spawn(move || {
                            probe::probe_interface(&iface, &ProbeConfig::default(), false).ok()
                        })
                    });
                    (
                        wh.and_then(|h| h.join().ok().flatten()),
                        ch.and_then(|h| h.join().ok().flatten()),
                    )
                });
                (w_res, c_res)
            }
        };

        let (decision, desired_steering, wwan_conn_name) = {
            let mut guard = shared.0.lock().unwrap();
            let now_ms = guard.started_at.elapsed().as_millis() as u64;
            let dec = guard.sm.step(TickInput {
                now_ms,
                avail,
                wifi: wifi_probe,
                wwan: wwan_probe,
            });
            guard.uplinks = uplinks.clone();

            if let Some(ref wifi_dev) = uplinks.wifi
                && guard.applied_wifi_conn.as_deref() != Some(wifi_dev.connection.as_str())
            {
                guard.applied_wifi_metric = None;
                guard.applied_wifi_dns = None;
                guard.applied_wifi_v6_never_default = None;
                guard.applied_wifi_conn = Some(wifi_dev.connection.clone());
            }

            let steering = if let Some(ref wifi_dev) = uplinks.wifi {
                StateMachine::compute_desired_wifi_steering(
                    dec.target_link,
                    wifi_dev.route_metric,
                    wifi_dev.route_metric_v6,
                    uplinks.wwan.as_ref().and_then(|d| d.route_metric),
                    uplinks.wwan.as_ref().and_then(|d| d.route_metric_v6),
                    dec.switched,
                    guard.applied_wifi_metric,
                    guard.applied_wifi_dns,
                    guard.applied_wifi_v6_never_default,
                )
                .map(|plan| (wifi_dev.nm_device.clone(), plan))
            } else {
                None
            };
            let wwan_conn = uplinks.wwan.as_ref().map(|d| d.connection.clone());
            (dec, steering, wwan_conn)
        };

        if decision.switched {
            eprintln!(
                "[bestlinkd] switch -> {} ({})",
                decision.target_link.map(Link::as_str).unwrap_or("none"),
                decision.reason
            );
            if decision.target_link == Some(Link::Wwan) {
                // Immediately refresh cellular signal metrics when taking WWAN active.
                last_modem_check = Instant::now() - Duration::from_secs(60);
            }
        }

        if let Some((wifi_nm_dev, plan)) = desired_steering {
            let v6_note = match plan.ipv6_never_default {
                Some(true) => ", ipv6-never-default=yes",
                Some(false) => ", ipv6-never-default=no",
                None => "",
            };
            if dry_run {
                eprintln!(
                    "[bestlinkd] [dry-run] would steer {wifi_nm_dev}: metric={}, dns-priority={}{v6_note}",
                    plan.metric, plan.dns_priority
                );
                let mut guard = shared.0.lock().unwrap();
                guard.applied_wifi_metric = Some(plan.metric);
                guard.applied_wifi_dns = Some(plan.dns_priority);
                if let Some(v6) = plan.ipv6_never_default {
                    guard.applied_wifi_v6_never_default = Some(v6);
                }
            } else {
                match nm::apply_wifi_steering(
                    &wifi_nm_dev,
                    plan.metric,
                    plan.dns_priority,
                    plan.ipv6_never_default,
                ) {
                    Ok(v6_applied) => {
                        let applied_v6_note = if v6_applied { v6_note } else { "" };
                        eprintln!(
                            "[bestlinkd] applied {wifi_nm_dev}: metric={}, dns-priority={}{applied_v6_note}",
                            plan.metric, plan.dns_priority
                        );
                        let mut guard = shared.0.lock().unwrap();
                        guard.applied_wifi_metric = Some(plan.metric);
                        guard.applied_wifi_dns = Some(plan.dns_priority);
                        if v6_applied && let Some(v6) = plan.ipv6_never_default {
                            guard.applied_wifi_v6_never_default = Some(v6);
                        }
                    }
                    Err(e) => {
                        eprintln!("[bestlinkd] failed to apply steering on {wifi_nm_dev}: {e}");
                    }
                }
            }
        }

        if !dry_run
            && decision.switched
            && decision.target_link == Some(Link::Wifi)
            && uplinks
                .wifi
                .as_ref()
                .and_then(|w| w.route_metric)
                .is_some_and(|m| m >= 20_000)
        {
            nm::trigger_nm_connectivity_check();
        }

        if decision.wwan_action != WwanAction::None {
            eprintln!("[bestlinkd] {}", decision.reason);
            execute_wwan_action(decision.wwan_action, wwan_conn_name.as_deref(), dry_run);
            // Force a fresh modem tech check after settling.
            last_modem_check = Instant::now() - Duration::from_secs(20);
        }

        let sleep_dur = {
            let guard = shared.0.lock().unwrap();
            if decision.switched && decision.target_link == Some(Link::Wwan) {
                // Just switched onto WWAN: probe and inspect fresh RF signal right away.
                Duration::from_secs(1)
            } else if (guard.sm.active == Some(Link::Wifi) && guard.sm.wifi_bad_streak > 0)
                || guard.sm.wwan_heal_streak > 0
            {
                Duration::from_secs(2).min(probe_interval)
            } else if decision.next_probe == ProbePlan::WwanOnly && guard.sm.wwan_heal_streak == 0 {
                // Gentle 8s heartbeat when stably on cellular-only; speeds up immediately if a bad round occurs.
                Duration::from_secs(8).max(probe_interval)
            } else {
                probe_interval
            }
        };

        let route_sig = current_route_signature();
        sleep_or_wake(&shared, sleep_dur, &route_sig);
    }

    eprintln!("[bestlinkd] shutting down");
    if !dry_run {
        let restore_dev = {
            let guard = shared.0.lock().unwrap();
            if guard.applied_wifi_v6_never_default == Some(true) {
                guard.uplinks.wifi.as_ref().map(|w| w.nm_device.clone())
            } else {
                None
            }
        };
        if let Some(wifi_nm_dev) = restore_dev
            && let Err(e) = nm::restore_wifi_ipv6_default(&wifi_nm_dev)
        {
            eprintln!("[bestlinkd] failed to restore ipv6.never-default on {wifi_nm_dev}: {e}");
        }
    }
    nm::disable_modem_signal_polling();
    let _ = shaper_thread.join();
    let _ = ipc_thread.join();
    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

fn run_shaper_loop(shared: Arc<(Mutex<SharedState>, Condvar)>, has_net_admin: bool) {
    if !has_net_admin {
        return;
    }

    let mut active_mode = ShaperMode::On;
    let mut ctrl = ShaperController::new(active_mode.config());
    let mut configured_iface: Option<String> = None;
    let mut prev_counters: Option<(u64, u64, Instant)> = None;
    let start = Instant::now();

    while !SHUTDOWN.load(Ordering::SeqCst) {
        let (wwan_iface, desired_mode) = {
            let g = shared.0.lock().unwrap();
            let iface = g
                .uplinks
                .wwan
                .as_ref()
                .filter(|d| d.route_metric.is_some())
                .map(|d| d.ip_iface.clone());
            (iface, g.shaper.mode)
        };

        if desired_mode == ShaperMode::Off {
            if let Some(old) = configured_iface.take() {
                shaper::teardown_cake(&old);
                eprintln!("[bestlinkd] CAKE shaper disabled on {old}");
            }
            active_mode = ShaperMode::Off;
            prev_counters = None;
            {
                let mut g = shared.0.lock().unwrap();
                g.shaper.enabled = false;
                g.shaper.active_iface = None;
                g.shaper.error = None;
            }
            thread::sleep(Duration::from_millis(300));
            continue;
        }

        let Some(iface) = wwan_iface else {
            if let Some(old) = configured_iface.take() {
                shaper::teardown_cake(&old);
                eprintln!("[bestlinkd] CAKE shaper torn down on {old}");
            }
            prev_counters = None;
            {
                let mut g = shared.0.lock().unwrap();
                g.shaper.enabled = false;
                g.shaper.active_iface = None;
            }
            thread::sleep(Duration::from_millis(500));
            continue;
        };

        if configured_iface.as_deref() != Some(iface.as_str()) || active_mode != desired_mode {
            let is_new_iface = configured_iface.as_deref() != Some(iface.as_str());
            if is_new_iface && let Some(old) = configured_iface.take() {
                shaper::teardown_cake(&old);
            }
            active_mode = desired_mode;
            ctrl = ShaperController::new(active_mode.config());
            match shaper::setup_cake(&iface, ctrl.dl_kbps, ctrl.ul_kbps) {
                Ok(()) => {
                    eprintln!(
                        "[bestlinkd] CAKE shaper active on {iface} (mode={}, base DL={} Mbps, UL={} Mbps, bloat={}ms)",
                        active_mode.as_str(),
                        ctrl.dl_kbps / 1000,
                        ctrl.ul_kbps / 1000,
                        ctrl.cfg.delay_threshold_ms as u32
                    );
                    configured_iface = Some(iface.clone());
                    prev_counters = probe::read_iface_byte_counters(&iface)
                        .map(|(rx, tx)| (rx, tx, Instant::now()));
                    let mut g = shared.0.lock().unwrap();
                    g.shaper = ShaperStatus {
                        mode: active_mode,
                        enabled: true,
                        active_iface: Some(iface.clone()),
                        dl_kbps: ctrl.dl_kbps,
                        ul_kbps: ctrl.ul_kbps,
                        max_dl_kbps: ctrl.cfg.max_dl_kbps,
                        max_ul_kbps: ctrl.cfg.max_ul_kbps,
                        delay_threshold_ms: ctrl.effective_delay_threshold_ms(),
                        baseline_rtt_ms: ctrl.baseline_rtt_ms,
                        last_rtt_ms: ctrl.last_rtt_ms,
                        cuts: ctrl.cuts,
                        ramps: ctrl.ramps,
                        error: None,
                    };
                }
                Err(e) => {
                    eprintln!("[bestlinkd] CAKE setup failed on {iface}: {e}");
                    shared.0.lock().unwrap().shaper.error = Some(e);
                    thread::sleep(Duration::from_secs(5));
                    continue;
                }
            }
        }

        let now_inst = Instant::now();
        let (rx_mbps, tx_mbps) = match (prev_counters, probe::read_iface_byte_counters(&iface)) {
            (Some((prx, ptx, pt)), Some((rx, tx))) => {
                let dt_s = now_inst.duration_since(pt).as_secs_f64().max(0.05);
                let rx_m = (rx.saturating_sub(prx) as f64) * 8.0 / (dt_s * 1_000_000.0);
                let tx_m = (tx.saturating_sub(ptx) as f64) * 8.0 / (dt_s * 1_000_000.0);
                prev_counters = Some((rx, tx, now_inst));
                (rx_m, tx_m)
            }
            (_, Some((rx, tx))) => {
                prev_counters = Some((rx, tx, now_inst));
                (0.0, 0.0)
            }
            _ => (0.0, 0.0),
        };

        let loaded = ctrl.is_loaded(rx_mbps, tx_mbps);
        let rtt_ms = if loaded || ctrl.baseline_rtt_ms.is_none() {
            match probe::probe_single_icmp_rtt(&iface, Duration::from_millis(300)) {
                Ok(rtt) => rtt,
                Err(_) => None,
            }
        } else {
            None
        };

        let action = ctrl.step(ShaperSample {
            now_ms: start.elapsed().as_millis() as u64,
            rtt_ms,
            rx_mbps,
            tx_mbps,
        });

        if let ShaperAction::SetRates { dl_kbps, ul_kbps } = action
            && let Err(e) = shaper::update_cake_rates(&iface, dl_kbps, ul_kbps)
        {
            eprintln!("[bestlinkd] CAKE rate update failed on {iface}: {e}");
            configured_iface = None;
            shared.0.lock().unwrap().shaper.error = Some(e);
        }

        {
            let mut g = shared.0.lock().unwrap();
            g.shaper.enabled = configured_iface.is_some();
            g.shaper.active_iface = configured_iface.clone();
            g.shaper.dl_kbps = ctrl.dl_kbps;
            g.shaper.ul_kbps = ctrl.ul_kbps;
            g.shaper.max_dl_kbps = ctrl.cfg.max_dl_kbps;
            g.shaper.max_ul_kbps = ctrl.cfg.max_ul_kbps;
            g.shaper.delay_threshold_ms = ctrl.effective_delay_threshold_ms();
            g.shaper.baseline_rtt_ms = ctrl.baseline_rtt_ms;
            g.shaper.last_rtt_ms = ctrl.last_rtt_ms;
            g.shaper.cuts = ctrl.cuts;
            g.shaper.ramps = ctrl.ramps;
        }

        let sleep_ms = if loaded { 250 } else { 1000 };
        let deadline = Instant::now() + Duration::from_millis(sleep_ms);
        while !SHUTDOWN.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
    }

    if let Some(iface) = configured_iface {
        shaper::teardown_cake(&iface);
        eprintln!("[bestlinkd] CAKE shaper torn down on {iface}");
    }
}

fn execute_wwan_action(action: WwanAction, wwan_conn_name: Option<&str>, dry_run: bool) {
    match action {
        WwanAction::None => {}
        WwanAction::SetTier(tier) => {
            if dry_run {
                eprintln!("[bestlinkd] [dry-run] would set cellular tier -> {}", tier.as_str());
                return;
            }
            match nm::apply_cellular_tier(tier) {
                Ok(()) => eprintln!("[bestlinkd] applied cellular tier -> {}", tier.as_str()),
                Err(e) => eprintln!("[bestlinkd] cellular tier switch failed: {e}"),
            }
        }
        WwanAction::ReconnectBearer => {
            let Some(conn) = wwan_conn_name else {
                eprintln!("[bestlinkd] cannot reconnect bearer: no active wwan connection name");
                return;
            };
            if dry_run {
                eprintln!("[bestlinkd] [dry-run] would reconnect wwan connection '{conn}'");
                return;
            }
            match nm::reconnect_wwan_connection(conn) {
                Ok(()) => eprintln!("[bestlinkd] reconnected wwan connection '{conn}'"),
                Err(e) => eprintln!("[bestlinkd] wwan reconnect failed: {e}"),
            }
        }
    }
}

/// Compact sorted list of interfaces that currently have an IPv4 default route in `/proc/net/route`.
/// Reading `/proc/net/route` takes microseconds (no subprocesses), letting the daemon wake up
/// within ~500 ms whenever Wi-Fi or WWAN appears or disappears.
fn current_route_signature() -> Vec<String> {
    let Ok(map) = nm::read_default_route_metrics() else {
        return Vec::new();
    };
    let mut keys: Vec<String> = map.into_keys().collect();
    keys.sort();
    keys
}

fn sleep_or_wake(
    shared: &Arc<(Mutex<SharedState>, Condvar)>,
    dur: Duration,
    initial_routes: &[String],
) {
    let (lock, cvar) = &**shared;
    let guard = lock.lock().unwrap();
    let start_seq = guard.wake_seq;
    let deadline = Instant::now() + dur;
    let mut g = guard;
    while !SHUTDOWN.load(Ordering::SeqCst) && g.wake_seq == start_seq {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(400));
        let (ng, _) = cvar.wait_timeout(g, step).unwrap();
        g = ng;
        if current_route_signature().as_slice() != initial_routes {
            break;
        }
    }
}

fn run_ipc_loop(listener: UnixListener, shared: Arc<(Mutex<SharedState>, Condvar)>) {
    while !SHUTDOWN.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => handle_ipc_client(stream, &shared),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn handle_ipc_client(mut stream: UnixStream, shared: &Arc<(Mutex<SharedState>, Condvar)>) {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok();

    let mut line = String::new();
    {
        let mut reader = BufReader::new(&stream);
        if reader.read_line(&mut line).is_err() {
            return;
        }
    }
    let cmd = line.trim();
    let (lock, cvar) = &**shared;

    let response = if cmd == "status" {
        let g = lock.lock().unwrap();
        format_human_status(&g)
    } else if cmd == "status-json" {
        let g = lock.lock().unwrap();
        format_json_status(&g)
    } else if let Some(rest) = cmd.strip_prefix("mode ") {
        if let Some(m) = Mode::parse(rest) {
            let mut g = lock.lock().unwrap();
            g.sm.set_mode(m);
            g.wake_seq = g.wake_seq.wrapping_add(1);
            cvar.notify_all();
            format!("mode set to {}\n", m.as_str())
        } else {
            format!("error: invalid mode '{rest}'\n")
        }
    } else if let Some(rest) = cmd.strip_prefix("cellular ") {
        if let Some(tier) = CellularTier::parse(rest) {
            let mut g = lock.lock().unwrap();
            let now_ms = g.started_at.elapsed().as_millis() as u64;
            g.sm.set_cellular_tier(tier, now_ms);
            g.pending_manual_tier = Some(tier);
            g.wake_seq = g.wake_seq.wrapping_add(1);
            cvar.notify_all();
            format!("cellular tier set to {}\n", tier.as_str())
        } else {
            format!("error: invalid cellular tier '{rest}'\n")
        }
    } else if let Some(rest) = cmd.strip_prefix("shaper ") {
        if let Some(mode) = ShaperMode::parse(rest) {
            let mut g = lock.lock().unwrap();
            g.shaper.mode = mode;
            format!("shaper mode set to {}\n", mode.as_str())
        } else {
            format!("error: invalid shaper state '{rest}' (expected: on or off)\n")
        }
    } else {
        format!("error: unknown command '{cmd}'\n")
    };

    let _ = stream.write_all(response.as_bytes());
}

fn format_human_status(st: &SharedState) -> String {
    let active = st.sm.active.map(Link::as_str).unwrap_or("none");
    let mut s = String::new();
    s.push_str(&format!(
        "active:   {active} (mode: {}, switches: {}, heals: {}, uptime: {}s{})\n",
        st.sm.mode.as_str(),
        st.sm.switch_count,
        st.sm.wwan_heal_count,
        st.started_at.elapsed().as_secs(),
        if st.dry_run { ", dry-run" } else { "" }
    ));
    s.push_str(&format!("reason:   {}\n", st.sm.last_reason));

    match &st.uplinks.wifi {
        Some(dev) => {
            let probe_s = st
                .sm
                .last_wifi
                .as_ref()
                .map(summarize_probe)
                .unwrap_or_else(|| "not probed".to_string());
            s.push_str(&format!(
                "wifi:     {} ({}) metric={:?} | {probe_s}\n",
                dev.ip_iface, dev.connection, dev.route_metric
            ));
        }
        None => s.push_str("wifi:     disconnected\n"),
    }

    match &st.uplinks.wwan {
        Some(dev) => {
            let probe_s = st
                .sm
                .last_wwan
                .as_ref()
                .map(summarize_probe)
                .unwrap_or_else(|| "not probed (idle)".to_string());
            let tech = st.modem.access_tech.as_deref().unwrap_or("unknown");
            let sig = format_cellular_signal(&st.modem.signal);
            let sig_part = if sig.is_empty() {
                String::new()
            } else {
                format!(" signal=({sig})")
            };
            s.push_str(&format!(
                "wwan:     {} ({}) tech={} tier={} metric={:?} roaming={}{} | {probe_s}\n",
                dev.ip_iface,
                dev.connection,
                tech,
                st.sm.cellular_tier.as_str(),
                dev.route_metric,
                st.sm.cfg.wwan_roaming,
                sig_part
            ));
        }
        None => s.push_str("wwan:     disconnected\n"),
    }

    if st.shaper.enabled {
        let base_s = st
            .shaper
            .baseline_rtt_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "n/a".to_string());
        let last_s = st
            .shaper
            .last_rtt_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "n/a".to_string());
        s.push_str(&format!(
            "shaper:   CAKE ({}) on {} | DL={} Mbps UL={} Mbps | bloat={}ms | base_rtt={base_s} last_rtt={last_s} | cuts={} ramps={}\n",
            st.shaper.mode.as_str(),
            st.shaper.active_iface.as_deref().unwrap_or("wwan0"),
            st.shaper.dl_kbps / 1000,
            st.shaper.ul_kbps / 1000,
            st.shaper.delay_threshold_ms as u32,
            st.shaper.cuts,
            st.shaper.ramps,
        ));
    } else if st.shaper.mode == ShaperMode::Off {
        s.push_str("shaper:   off (raw fq_codel)\n");
    } else if let Some(ref err) = st.shaper.error {
        s.push_str(&format!("shaper:   disabled ({err})\n"));
    }

    s
}

fn format_cellular_signal(sig: &crate::state::CellularSignal) -> String {
    let mut parts = Vec::new();
    if let Some(pct) = sig.quality_pct {
        parts.push(format!("{pct}%"));
    }
    if let Some(rsrp) = sig.rsrp_dbm {
        parts.push(format!("{rsrp:.0}dBm"));
    }
    if let Some(sinr) = sig.sinr_db {
        parts.push(format!("{sinr:.1}dB"));
    }
    parts.join(", ")
}

fn format_json_status(st: &SharedState) -> String {
    let active = match st.sm.active {
        Some(l) => format!("\"{}\"", l.as_str()),
        None => "null".to_string(),
    };
    let wifi_json = format_probe_json(st.sm.last_wifi.as_ref());
    let wwan_json = format_probe_json(st.sm.last_wwan.as_ref());
    let wifi_conn = st
        .uplinks
        .wifi
        .as_ref()
        .map(|d| format!("\"{}\"", json_escape(&d.connection)))
        .unwrap_or_else(|| "null".to_string());
    let wwan_conn = st
        .uplinks
        .wwan
        .as_ref()
        .map(|d| format!("\"{}\"", json_escape(&d.connection)))
        .unwrap_or_else(|| "null".to_string());
    let wifi_metric = st
        .uplinks
        .wifi
        .as_ref()
        .and_then(|d| d.route_metric)
        .map(|m| m.to_string())
        .unwrap_or_else(|| "null".to_string());
    let wwan_metric = st
        .uplinks
        .wwan
        .as_ref()
        .and_then(|d| d.route_metric)
        .map(|m| m.to_string())
        .unwrap_or_else(|| "null".to_string());
    let wwan_tech = st
        .modem
        .access_tech
        .as_ref()
        .map(|t| format!("\"{}\"", json_escape(t)))
        .unwrap_or_else(|| "null".to_string());
    let wwan_sig_pct = st
        .modem
        .signal
        .quality_pct
        .map(|v| v.to_string())
        .unwrap_or_else(|| "null".to_string());
    let wwan_rsrp = st
        .modem
        .signal
        .rsrp_dbm
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "null".to_string());
    let wwan_sinr = st
        .modem
        .signal
        .sinr_db
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "null".to_string());

    let shaper_iface = st
        .shaper
        .active_iface
        .as_ref()
        .map(|s| format!("\"{}\"", json_escape(s)))
        .unwrap_or_else(|| "null".to_string());
    let shaper_base_rtt = st
        .shaper
        .baseline_rtt_ms
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "null".to_string());
    let shaper_last_rtt = st
        .shaper
        .last_rtt_ms
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "null".to_string());
    let shaper_err = st
        .shaper
        .error
        .as_ref()
        .map(|e| format!("\"{}\"", json_escape(e)))
        .unwrap_or_else(|| "null".to_string());
    let shaper_json = format!(
        "{{\"mode\":\"{}\",\"enabled\":{},\"iface\":{shaper_iface},\"dl_mbps\":{},\"ul_mbps\":{},\"max_dl_mbps\":{},\"max_ul_mbps\":{},\"delay_threshold_ms\":{},\"baseline_rtt_ms\":{shaper_base_rtt},\"last_rtt_ms\":{shaper_last_rtt},\"cuts\":{},\"ramps\":{},\"error\":{shaper_err}}}",
        st.shaper.mode.as_str(),
        st.shaper.enabled,
        st.shaper.dl_kbps / 1000,
        st.shaper.ul_kbps / 1000,
        st.shaper.max_dl_kbps / 1000,
        st.shaper.max_ul_kbps / 1000,
        st.shaper.delay_threshold_ms as u32,
        st.shaper.cuts,
        st.shaper.ramps,
    );

    format!(
        "{{\"active\":{active},\"mode\":\"{}\",\"switches\":{},\"wwan_heals\":{},\"cellular_tier\":\"{}\",\"uptime_s\":{},\"dry_run\":{},\"roaming\":{},\"reason\":\"{}\",\"wifi\":{{\"connection\":{wifi_conn},\"metric\":{wifi_metric},\"probe\":{wifi_json}}},\"wwan\":{{\"connection\":{wwan_conn},\"tech\":{wwan_tech},\"tier\":\"{}\",\"signal_pct\":{wwan_sig_pct},\"rsrp_dbm\":{wwan_rsrp},\"sinr_db\":{wwan_sinr},\"metric\":{wwan_metric},\"probe\":{wwan_json}}},\"shaper\":{shaper_json}}}\n",
        st.sm.mode.as_str(),
        st.sm.switch_count,
        st.sm.wwan_heal_count,
        st.sm.cellular_tier.as_str(),
        st.started_at.elapsed().as_secs(),
        st.dry_run,
        st.sm.cfg.wwan_roaming,
        json_escape(&st.sm.last_reason),
        st.sm.cellular_tier.as_str(),
    )
}

fn format_probe_json(p: Option<&ProbeResult>) -> String {
    let Some(p) = p else {
        return "null".to_string();
    };
    let rtt = p
        .median_rtt_ms
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "null".to_string());
    let jitter = p
        .jitter_ms
        .map(|v| format!("{v:.2}"))
        .unwrap_or_else(|| "null".to_string());
    let rssi = p
        .rssi_dbm
        .map(|v| v.to_string())
        .unwrap_or_else(|| "null".to_string());
    format!(
        "{{\"loss_pct\":{:.1},\"median_rtt_ms\":{rtt},\"jitter_ms\":{jitter},\"http\":\"{}\",\"dns\":\"{}\",\"rssi_dbm\":{rssi}}}",
        p.loss_pct,
        p.http.as_str(),
        p.dns.as_str()
    )
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}
