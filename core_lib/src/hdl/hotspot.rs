//! Hosting a Wi-Fi network for the send-side bandwidth upgrade (dynamic role
//! switch): when the phone and PC share no LAN, the phone asks the *sender* to
//! host the upgraded medium — exactly what Quick Share for Windows does. We
//! bring up a NetworkManager hotspot (`shared` mode gives us DHCP/NAT at the
//! gateway address), hand its credentials to the phone over the BLE channel,
//! and tear it down when the transfer ends.
use std::net::Ipv4Addr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rand::RngExt;
use tokio::process::Command;
use tokio::sync::{Mutex, OwnedMutexGuard};

static WIFI_LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();

/// Acquires exclusive ownership of the temporary Wi-Fi profile / connection on
/// `wlan0` so overlapping transfers cannot abort each other's upgrades.
async fn acquire_wifi_lock() -> Result<OwnedMutexGuard<()>, anyhow::Error> {
    let lock = WIFI_LOCK.get_or_init(|| Arc::new(Mutex::new(()))).clone();
    tokio::time::timeout(Duration::from_secs(5), lock.lock_owned())
        .await
        .map_err(|_| anyhow::anyhow!("Wi-Fi interface is busy with another transfer"))
}

/// Returns `true` while another Quick Share transfer owns `wlan0` for a
/// temporary hotspot or Wi-Fi Direct join (prevents concurrent sessions from
/// treating `10.42.0.1` as a shared `WIFI_LAN` interface).
pub fn is_wifi_busy() -> bool {
    WIFI_LOCK.get().is_some_and(|m| m.try_lock().is_err())
}

const CON_NAME: &str = "packet-qs-hotspot";
/// Fixed listener port on the hotspot, so a firewall rule can be added once:
/// `sudo firewall-cmd --zone=nm-shared --add-port=61812/tcp`
pub const HOTSPOT_TCP_PORT: u16 = 61812;

fn restore_prior_connection(con_name: &str, prior: Option<&str>) {
    // Best-effort: `delete` also deactivates an active connection.
    let _ = std::process::Command::new("nmcli")
        .args(["connection", "delete", con_name])
        .output();
    if let Some(prior) = prior {
        let _ = std::process::Command::new("nmcli")
            .args(["--wait", "5", "connection", "up", prior])
            .output();
    }
}

/// A live hotspot; dropping it tears the network down and restores the
/// previous Wi-Fi connection.
pub struct HotspotGuard {
    pub ssid: String,
    pub password: String,
    pub gateway: Ipv4Addr,
    pub frequency: i32,
    prior: Option<String>,
    _lock: OwnedMutexGuard<()>,
}

impl std::fmt::Debug for HotspotGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the password.
        f.debug_struct("HotspotGuard")
            .field("ssid", &self.ssid)
            .field("gateway", &self.gateway)
            .field("frequency", &self.frequency)
            .finish_non_exhaustive()
    }
}

impl Drop for HotspotGuard {
    fn drop(&mut self) {
        restore_prior_connection(CON_NAME, self.prior.as_deref());
        info!("Hotspot: '{}' torn down", self.ssid);
    }
}

const JOIN_CON_NAME: &str = "packet-qs-join";

/// A temporary membership of a peer-hosted network (the phone's Wi-Fi Direct
/// group / hotspot); dropping it leaves that network and restores the previous
/// Wi-Fi connection.
pub struct JoinGuard {
    ssid: String,
    prior: Option<String>,
    _lock: OwnedMutexGuard<()>,
}

impl std::fmt::Debug for JoinGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinGuard")
            .field("ssid", &self.ssid)
            .finish_non_exhaustive()
    }
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        restore_prior_connection(JOIN_CON_NAME, self.prior.as_deref());
        info!("Join: left '{}'", self.ssid);
    }
}

async fn wifi_interface() -> Result<String, anyhow::Error> {
    let devs = nmcli(&["-t", "-f", "DEVICE,TYPE", "device"]).await?;
    devs.lines()
        .find_map(|l| l.strip_suffix(":wifi").map(str::to_owned))
        .ok_or_else(|| anyhow::anyhow!("no Wi-Fi interface"))
}

async fn active_wifi_connection(ifname: &str) -> Option<String> {
    let suffix = format!(":{ifname}");
    nmcli(&["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"])
        .await
        .ok()
        .and_then(|out| {
            out.lines()
                .find_map(|l| l.strip_suffix(suffix.as_str()).map(unescape_nmcli_field))
                .filter(|name| name != CON_NAME && name != JOIN_CON_NAME)
        })
}

fn unescape_nmcli_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Returns `true` when NetworkManager is delegating Wi-Fi to `iwd` rather than
/// `wpa_supplicant`. Checks `systemctl is-active iwd` before running `iwctl`
/// so probing never D-Bus-activates an idle `iwd.service`.
async fn uses_iwd_backend(ifname: &str) -> bool {
    let iwd_active = Command::new("systemctl")
        .args(["is-active", "--quiet", "iwd"])
        .status()
        .await
        .is_ok_and(|s| s.success());
    if !iwd_active {
        return false;
    }
    let iwctl_ok = Command::new("iwctl")
        .args(["station", ifname, "show"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());
    if !iwctl_ok {
        return false;
    }
    let wpa_active = Command::new("systemctl")
        .args(["is-active", "--quiet", "wpa_supplicant"])
        .status()
        .await
        .is_ok_and(|s| s.success());
    !wpa_active
}

/// Parses `iwctl station <ifname> show` output to determine whether `iwd`
/// is currently executing a scan sweep.
fn parse_iwctl_scanning(raw: &str) -> bool {
    raw.lines().any(|line| {
        let mut cols = line.split_whitespace();
        while let Some(tok) = cols.next() {
            if tok.ends_with("Scanning") {
                return cols.next() == Some("yes");
            }
        }
        false
    })
}

/// Returns `true` while `iwd` reports `Scanning yes` on `ifname`.
async fn iwd_is_scanning(ifname: &str) -> bool {
    let Ok(out) = Command::new("iwctl")
        .args(["station", ifname, "show"])
        .output()
        .await
    else {
        return false;
    };
    out.status.success() && parse_iwctl_scanning(&String::from_utf8_lossy(&out.stdout))
}

/// Kicks off an asynchronous `iwd` station scan without blocking on the
/// full multi-band sweep (which can take several seconds while connected).
fn trigger_iwd_scan(ifname: &str) {
    let ifname = ifname.to_owned();
    tokio::spawn(async move {
        if let Ok(mut child) = Command::new("iwctl")
            .args(["station", &ifname, "scan"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            let _ = child.wait().await;
        }
    });
}

async fn wifi_list_contains(ifname: &str, ssid: &str) -> bool {
    let Ok(out) = nmcli(&["-g", "SSID", "device", "wifi", "list", "ifname", ifname]).await else {
        return false;
    };
    out.lines().any(|line| unescape_nmcli_field(line) == ssid)
}

/// Polls NetworkManager's scan list up to `max_wait` (wall-clock bounded) while
/// triggering `iwd` or `nmcli` scans when idle.
async fn scan_for_ssid(ifname: &str, ssid: &str, max_wait: Duration, use_iwd: bool) -> bool {
    let start = tokio::time::Instant::now();
    if wifi_list_contains(ifname, ssid).await {
        return true;
    }
    let deadline = start + max_wait;
    let mut last_scan = start - Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if last_scan.elapsed() >= Duration::from_secs(2) {
            if use_iwd {
                if !iwd_is_scanning(ifname).await {
                    // Directly trigger iwd only when idle so we never drop or
                    // ignore a freshly finished background scan.
                    trigger_iwd_scan(ifname);
                    last_scan = tokio::time::Instant::now();
                }
            } else {
                // Best-effort: NetworkManager rejects back-to-back scans, which is harmless.
                let _ = nmcli(&["device", "wifi", "rescan", "ifname", ifname]).await;
                last_scan = tokio::time::Instant::now();
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(200))).await;
        if wifi_list_contains(ifname, ssid).await {
            info!(
                "Join: found '{ssid}' in scan list after {:.1}s",
                start.elapsed().as_secs_f32()
            );
            return true;
        }
    }
    false
}

fn validate_join_credentials(ssid: &str, password: &str) -> Result<(), anyhow::Error> {
    if ssid.trim().is_empty() || password.is_empty() {
        anyhow::bail!("cannot join Wi-Fi network without an SSID and password");
    }
    Ok(())
}

/// Maps a 2.4 GHz or 5 GHz center frequency (in MHz) to NetworkManager's
/// `802-11-wireless.band` (`"bg"` or `"a"`) and channel number.
/// Returns `None` for unknown or out-of-range frequencies so callers fall back
/// to an unlocked scan.
fn freq_to_band_channel(freq_mhz: i32) -> Option<(&'static str, u32)> {
    if freq_mhz == 2484 {
        return Some(("bg", 14));
    }
    if (2412..=2472).contains(&freq_mhz) && (freq_mhz - 2407) % 5 == 0 {
        return Some(("bg", ((freq_mhz - 2407) / 5) as u32));
    }
    if (5160..=5885).contains(&freq_mhz) && (freq_mhz - 5000) % 5 == 0 {
        return Some(("a", ((freq_mhz - 5000) / 5) as u32));
    }
    None
}

/// Joins a peer-hosted Wi-Fi network (the phone's Wi-Fi Direct group appears
/// as a WPA2 AP) and waits for an address. Takes the Wi-Fi interface off its
/// current network for the duration; the guard restores it on drop.
pub async fn join_wifi(ssid: &str, password: &str) -> Result<JoinGuard, anyhow::Error> {
    join_wifi_hinted(ssid, password, None, None).await
}

/// Like [`join_wifi`], but accepts optional `frequency` (MHz, 2.4 GHz or 5 GHz)
/// and `gateway` hints from Android's `UPGRADE_PATH_AVAILABLE` offer to lock
/// the first join attempt to the exact channel and skip DHCP on Android's
/// fixed `192.168.49.1/24` Wi-Fi Direct subnet.
pub async fn join_wifi_hinted(
    ssid: &str,
    password: &str,
    frequency: Option<i32>,
    gateway: Option<&str>,
) -> Result<JoinGuard, anyhow::Error> {
    validate_join_credentials(ssid, password)?;
    let wifi_guard = acquire_wifi_lock().await?;
    let started = tokio::time::Instant::now();
    let ifname = wifi_interface().await?;
    let use_iwd = uses_iwd_backend(&ifname).await;
    let prior = active_wifi_connection(&ifname).await;
    let guard = JoinGuard {
        ssid: ssid.to_string(),
        prior,
        _lock: wifi_guard,
    };
    let band_chan = frequency.and_then(freq_to_band_channel);
    let use_static_p2p_ip = gateway == Some("192.168.49.1");

    // NetworkManager's iwd backend refuses hidden=yes AP spoofing once the real
    // broadcast beacon lands ("IWD agent request for a wrong network object"),
    // and only activates non-hidden profiles after the SSID appears in scan
    // results. Under wpa_supplicant, hidden=yes sets scan_ssid=1 for a direct
    // probe; when we already know the exact 2.4/5 GHz channel, skip the 800ms
    // pre-connect scan sleep and probe that single channel immediately.
    let mut found = if wifi_list_contains(&ifname, ssid).await {
        true
    } else {
        if guard.prior.is_some() {
            info!("Join: '{ssid}' not in cached scan; disconnecting {ifname} to scan");
            let _ = nmcli(&["device", "disconnect", &ifname]).await;
        }
        if !use_iwd && band_chan.is_some() {
            false
        } else {
            let scan_budget = if use_iwd {
                Duration::from_secs(16)
            } else {
                Duration::from_millis(800)
            };
            scan_for_ssid(&ifname, ssid, scan_budget, use_iwd).await
        }
    };

    if use_iwd && !found {
        drop(guard);
        anyhow::bail!(
            "SSID '{ssid}' not found in scan results within {:.1}s (use_iwd=true)",
            started.elapsed().as_secs_f32()
        );
    }

    let mut last_err = None;
    for attempt in 1..=2u8 {
        let _ = nmcli(&["connection", "delete", JOIN_CON_NAME]).await;
        // Never set hidden=yes on iwd: Android Direct/Hotspot APs broadcast
        // their SSID, and hidden=yes creates a synthetic AP object that fails
        // iwd authentication when the real beacon arrives mid-connect.
        let use_hidden = !found && !use_iwd;
        let hidden = if use_hidden { "yes" } else { "no" };
        let user_perm = std::env::var("USER")
            .ok()
            .filter(|u| !u.is_empty())
            .map(|u| format!("user:{u}"));
        let chan_str = band_chan.map(|(_, ch)| ch.to_string());
        let mut add_args = vec![
            "connection",
            "add",
            "save",
            "no",
            "type",
            "wifi",
            "con-name",
            JOIN_CON_NAME,
            "ifname",
            &ifname,
            "ssid",
            ssid,
            "wifi-sec.key-mgmt",
            "wpa-psk",
            "wifi-sec.psk",
            password,
            "802-11-wireless.hidden",
            hidden,
            "802-11-wireless.powersave",
            "2",
            "connection.autoconnect",
            "no",
            "ipv6.method",
            "disabled",
        ];
        if attempt == 1 {
            if let (Some((band, _)), Some(ref ch)) = (band_chan, chan_str.as_ref()) {
                add_args.push("802-11-wireless.band");
                add_args.push(band);
                add_args.push("802-11-wireless.channel");
                add_args.push(ch.as_str());
            }
            if use_static_p2p_ip {
                // Android Wi-Fi Direct Group Owner is fixed at 192.168.49.1/24;
                // assigning a static client address skips the DHCP handshake on
                // attempt 1 (attempt 2 falls back to DHCP if needed).
                add_args.extend_from_slice(&[
                    "ipv4.method",
                    "manual",
                    "ipv4.addresses",
                    "192.168.49.250/24",
                    "ipv4.never-default",
                    "yes",
                ]);
            }
        }
        if use_hidden {
            if let Some(ref perm) = user_perm {
                // Non-default permissions stop nm-iwd-manager from mirroring a
                // temporary hidden profile into /var/lib/iwd/ as a KnownNetwork.
                add_args.push("connection.permissions");
                add_args.push(perm.as_str());
            }
        }
        nmcli(&add_args).await?;

        let up_res = tokio::time::timeout(
            Duration::from_secs(10),
            nmcli(&["--wait", "8", "connection", "up", JOIN_CON_NAME]),
        )
        .await;
        match up_res {
            Ok(Ok(_)) => {
                last_err = None;
                break;
            }
            Ok(Err(e)) => {
                warn!(
                    "Join: attempt {attempt} to activate '{ssid}' (found={found}, use_iwd={use_iwd}) failed after {:.1}s: {e}",
                    started.elapsed().as_secs_f32()
                );
                last_err = Some(e);
            }
            Err(_) => {
                let timeout_err = anyhow::anyhow!("connection activation timed out after 10s");
                warn!(
                    "Join: attempt {attempt} to activate '{ssid}' timed out after {:.1}s",
                    started.elapsed().as_secs_f32()
                );
                last_err = Some(timeout_err);
            }
        }
        if attempt < 2 && started.elapsed() < Duration::from_secs(14) {
            found = scan_for_ssid(&ifname, ssid, Duration::from_secs(2), use_iwd).await;
            if use_iwd && !found {
                break;
            }
        } else {
            break;
        }
    }
    if let Some(e) = last_err {
        drop(guard); // deletes profile and restores the prior connection
        anyhow::bail!("couldn't join '{ssid}': {e}");
    }

    // Confirm an IPv4 address (DHCP from the phone) and log the Wi-Fi link rate.
    for _ in 0..60 {
        if let Ok(out) = nmcli(&["-g", "IP4.ADDRESS", "device", "show", &ifname]).await {
            if out
                .split('/')
                .next()
                .and_then(|s| s.trim().parse::<Ipv4Addr>().ok())
                .is_some()
            {
                let link = Command::new("iw")
                    .args(["dev", &ifname, "link"])
                    .output()
                    .await
                    .ok()
                    .map(|o| {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .filter(|l| {
                                l.contains("freq:")
                                    || l.contains("signal:")
                                    || l.contains("bitrate:")
                            })
                            .map(str::trim)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                if link.is_empty() {
                    info!("Join: on '{ssid}'");
                } else {
                    info!("Join: on '{ssid}' ({link})");
                }
                return Ok(guard);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(guard);
    anyhow::bail!("joined '{ssid}' but got no address")
}

async fn nmcli(args: &[&str]) -> Result<String, anyhow::Error> {
    let out = Command::new("nmcli").args(args).output().await?;
    if !out.status.success() {
        // Arguments can contain the temporary Wi-Fi passphrase.
        anyhow::bail!(
            "nmcli failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Brings up a WPA2 hotspot on the Wi-Fi interface and returns its live
/// credentials. Single-channel radios are taken off their current network for
/// the duration; NetworkManager reconnects them after teardown.
pub async fn start_hotspot(peer_supports_5ghz: bool) -> Result<HotspotGuard, anyhow::Error> {
    let wifi_guard = acquire_wifi_lock().await?;
    let ifname = wifi_interface().await?;
    let prior = active_wifi_connection(&ifname).await;

    // Scoped: ThreadRng is !Send and must not live across an await.
    let (ssid, password) = {
        let mut rng = rand::rng();
        let suffix: String = (0..2)
            .map(|_| rng.sample(rand::distr::Alphanumeric) as char)
            .collect();
        let password: String = (0..12)
            .map(|_| rng.sample(rand::distr::Alphanumeric) as char)
            .collect();
        // P2P-style name; the phone treats it as the group to join.
        (format!("DIRECT-{suffix}-packet"), password)
    };

    // Prefer a wide, non-DFS 5 GHz channel. Some backends ignore the
    // requested band, so announce the actual channel from the radio.
    let _ = nmcli(&["connection", "delete", CON_NAME]).await;
    // 5 GHz only when both sides can use it: the phone says so in its
    // MediumMetadata.supports_5_ghz, and our radio must be allowed to start
    // an AP on channel 36. Otherwise go straight to 2.4 GHz.
    let fast = if !peer_supports_5ghz {
        Err(anyhow::anyhow!("peer did not report 5 GHz support"))
    } else if !wifi_caps().can_host_5ghz {
        Err(anyhow::anyhow!(
            "this radio cannot host on 5 GHz channel 36"
        ))
    } else {
        activate_fast_hotspot(&ifname, &ssid, &password).await
    };
    let operating_channel = match fast {
        Ok(()) => read_channel(&ifname).await,
        Err(e) => {
            debug!("Hotspot: 5 GHz activation unavailable ({e})");
            None
        }
    };
    let operating_channel = if let Some(channel) = operating_channel {
        Some(channel)
    } else {
        let _ = nmcli(&["connection", "delete", CON_NAME]).await;
        if let Err(e) = nmcli(&[
            "--wait", "10", "device", "wifi", "hotspot", "ifname", &ifname, "con-name", CON_NAME,
            "ssid", &ssid, "band", "bg", "channel", "6", "password", &password,
        ])
        .await
        {
            restore_prior_connection(CON_NAME, prior.as_deref());
            return Err(e);
        }
        read_channel(&ifname).await
    };

    // Our address on the hotspot (the DHCP gateway) appears once activation
    // completes.
    let mut gateway = None;
    for _ in 0..40 {
        if let Ok(out) = nmcli(&["-g", "IP4.ADDRESS", "connection", "show", CON_NAME]).await {
            if let Some(ip) = out
                .split('/')
                .next()
                .and_then(|s| s.trim().parse::<Ipv4Addr>().ok())
            {
                gateway = Some(ip);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let Some(gateway) = gateway else {
        restore_prior_connection(CON_NAME, prior.as_deref());
        anyhow::bail!("hotspot came up without an IPv4 gateway");
    };

    let (frequency, width) = operating_channel.unwrap_or((2437, 0));
    info!(
        "Hotspot: '{ssid}' up on {ifname}, gateway {gateway}, frequency {frequency} MHz, width {width} MHz"
    );

    Ok(HotspotGuard {
        ssid,
        password,
        gateway,
        frequency,
        prior,
        _lock: wifi_guard,
    })
}

async fn activate_fast_hotspot_with_width(
    ifname: &str,
    ssid: &str,
    password: &str,
    width: Option<&str>,
) -> anyhow::Result<()> {
    let mut args = vec![
        "connection",
        "add",
        "save",
        "no",
        "type",
        "wifi",
        "ifname",
        ifname,
        "con-name",
        CON_NAME,
        "ssid",
        ssid,
        "connection.autoconnect",
        "no",
        "802-11-wireless.mode",
        "ap",
        "802-11-wireless.band",
        "a",
        "802-11-wireless.channel",
        "36",
    ];
    if let Some(w) = width {
        args.push("802-11-wireless.channel-width");
        args.push(w);
    }
    args.extend_from_slice(&[
        "802-11-wireless-security.key-mgmt",
        "wpa-psk",
        "802-11-wireless-security.psk",
        password,
        "ipv4.method",
        "shared",
        "ipv6.method",
        "disabled",
    ]);
    nmcli(&args).await?;
    nmcli(&[
        "--wait",
        "10",
        "connection",
        "up",
        CON_NAME,
        "ifname",
        ifname,
    ])
    .await?;
    Ok(())
}

async fn activate_fast_hotspot(ifname: &str, ssid: &str, password: &str) -> anyhow::Result<()> {
    if activate_fast_hotspot_with_width(ifname, ssid, password, Some("80"))
        .await
        .is_ok()
    {
        return Ok(());
    }
    // Retry 5 GHz 80 MHz once after brief radio settle
    let _ = nmcli(&["connection", "delete", CON_NAME]).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    if activate_fast_hotspot_with_width(ifname, ssid, password, Some("80"))
        .await
        .is_ok()
    {
        return Ok(());
    }
    let _ = nmcli(&["connection", "delete", CON_NAME]).await;
    activate_fast_hotspot_with_width(ifname, ssid, password, None).await
}

async fn read_channel(ifname: &str) -> Option<(i32, i32)> {
    for _ in 0..4 {
        if let Ok(out) = Command::new("iw")
            .args(["dev", ifname, "info"])
            .output()
            .await
        {
            let info = String::from_utf8_lossy(&out.stdout);
            if let Some(line) = info
                .lines()
                .find(|line| line.trim_start().starts_with("channel "))
            {
                let frequency = line
                    .split_once('(')
                    .and_then(|(_, s)| s.split_whitespace().next());
                let width = line
                    .split_once("width: ")
                    .and_then(|(_, s)| s.split_whitespace().next());
                if let Some(frequency) = frequency.and_then(|v| v.parse().ok()) {
                    return Some((frequency, width.and_then(|v| v.parse().ok()).unwrap_or(0)));
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    None
}

/// What the local Wi-Fi radio can do, read from `iw list`.
#[derive(Clone, Copy)]
pub struct WifiCaps {
    /// Any enabled 5 GHz channel (what MediumMetadata.supports_5_ghz reports).
    pub supports_5ghz: bool,
    /// Channel 36 (5180 MHz) enabled and not "no IR", so an AP may start there.
    pub can_host_5ghz: bool,
}

/// Queries `iw list` and caches once `can_host_5ghz` is enabled so regulatory
/// domain updates after startup are picked up instead of pinned to `false`.
pub fn wifi_caps() -> WifiCaps {
    static CAPS: std::sync::Mutex<Option<WifiCaps>> = std::sync::Mutex::new(None);
    if let Ok(guard) = CAPS.lock() {
        if let Some(cached) = *guard {
            if cached.can_host_5ghz {
                return cached;
            }
        }
    }
    let out = std::process::Command::new("iw")
        .arg("list")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut caps = WifiCaps {
        supports_5ghz: false,
        can_host_5ghz: false,
    };
    for line in out.lines() {
        let line = line.trim_start();
        let Some(rest) = line.strip_prefix("* ") else {
            continue;
        };
        let Some(mhz) = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.split('.').next())
            .and_then(|v| v.parse::<u32>().ok())
        else {
            continue;
        };
        if !rest.contains(" MHz") || !(4900..5900).contains(&mhz) || rest.contains("disabled") {
            continue;
        }
        caps.supports_5ghz = true;
        if mhz == 5180 && !rest.contains("no IR") && !rest.contains("passive") {
            caps.can_host_5ghz = true;
        }
    }
    if let Ok(mut guard) = CAPS.lock() {
        let changed = guard.is_none_or(|prev| prev.can_host_5ghz != caps.can_host_5ghz);
        if changed {
            info!(
                "Wi-Fi radio: 5 GHz {}, can host on 5 GHz {}",
                caps.supports_5ghz, caps.can_host_5ghz
            );
        }
        *guard = Some(caps);
    }
    caps
}

/// Returns `true` when `wpa_supplicant` is managing `wlan0` and channel 36 (5 GHz)
/// is available for AP mode.
pub async fn can_host_5ghz_ap() -> bool {
    if !wifi_caps().can_host_5ghz {
        return false;
    }
    let Ok(ifname) = wifi_interface().await else {
        return false;
    };
    !uses_iwd_backend(&ifname).await
}

#[cfg(test)]
mod tests {
    use super::{
        freq_to_band_channel, parse_iwctl_scanning, unescape_nmcli_field, validate_join_credentials,
    };

    #[test]
    fn maps_24ghz_and_5ghz_frequencies_to_nm_band_channel() {
        assert_eq!(freq_to_band_channel(2412), Some(("bg", 1)));
        assert_eq!(freq_to_band_channel(2437), Some(("bg", 6)));
        assert_eq!(freq_to_band_channel(2462), Some(("bg", 11)));
        assert_eq!(freq_to_band_channel(2484), Some(("bg", 14)));
        assert_eq!(freq_to_band_channel(5180), Some(("a", 36)));
        assert_eq!(freq_to_band_channel(5745), Some(("a", 149)));
        assert_eq!(freq_to_band_channel(5765), Some(("a", 153)));
        assert_eq!(freq_to_band_channel(0), None);
        assert_eq!(freq_to_band_channel(6115), None);
    }

    #[test]
    fn unescapes_nmcli_terse_colons() {
        assert_eq!(unescape_nmcli_field(r"My\:SSID\\Name"), r"My:SSID\Name");
        assert_eq!(unescape_nmcli_field("DIRECT-52-5685C2"), "DIRECT-52-5685C2");
    }

    #[test]
    fn rejects_empty_join_credentials() {
        assert!(validate_join_credentials("", "secret").is_err());
        assert!(validate_join_credentials("   ", "secret").is_err());
        assert!(validate_join_credentials("DIRECT-70", "").is_err());
        assert!(validate_join_credentials("DIRECT-70", "secret").is_ok());
    }

    #[test]
    fn parses_iwctl_scanning_state() {
        assert!(!parse_iwctl_scanning(
            "\x1b[0m            Scanning              no\n"
        ));
        assert!(parse_iwctl_scanning(
            "            Scanning              yes   \n"
        ));
        assert!(!parse_iwctl_scanning(
            "            State                 disconnected\n"
        ));
    }
}
