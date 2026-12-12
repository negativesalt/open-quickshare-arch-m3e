# Open QuickShare — Arch Linux + Material 3 Expressive Fork (`open-quickshare-arch-m3e`)

A customized Arch Linux / Hyprland / Caelestia Shell fork of [`ignotusbucius/open-quickshare`](https://github.com/ignotusbucius/open-quickshare) (based on `v0.19.0` / `rquickshare`), tuned for fast 5 GHz Wi-Fi Direct & LAN transfers, zero-error background operation, and dynamic Material 3 Expressive wallpaper theming across **Dark**, **Light**, and **System** modes.

---

## What's Added in This Fork

### 1. Dynamic Material 3 Expressive Wallpaper Theming (Dark, Light & System)
- Reads Caelestia's live wallpaper palette from `~/.local/state/caelestia/scheme.json` (`get_wallpaper_scheme`).
- Applies exact Caelestia tokens when the app's resolved theme matches `scheme.json`'s active mode.
- When the app is explicitly switched to the opposite mode (e.g., **Light** mode while Caelestia is in **Dark** mode, or vice-versa), derives a full Material 3 tonal palette in CIE `L*C*h` directly from the wallpaper's six palette key colors (`primary`, `secondary`, `tertiary`, `neutral`, `neutralVariant`, `error`) with verified WCAG contrast ratios (`tests/unit/scheme.test.ts`).

### 2. Wi-Fi, Hotspot & Bluetooth Transport Fixes
- **5 GHz Wi-Fi Direct / Hotspot upgrades:** Prefers 5 GHz 80 MHz channels under `NetworkManager` + `wpa_supplicant` (`PREFER_WIFI_ABOVE_BYTES = 0` so file payloads always upgrade to Wi-Fi instead of stalling on slow Bluetooth).
- **Instant cancel & Wi-Fi recovery:** Bounding `disconnection()` (`300 ms`), dropping `JoinGuard` / `HotspotGuard` immediately on local or remote cancel (including mid-write chunk cancels), and adding `--wait 5` to `nmcli connection up` eliminates 16-second post-cancel Wi-Fi hangs.
- **Faster discovery & handshakes:**
  - Prefers live LAN mDNS endpoints (`_FC9F5ED42C8A._tcp`) over `ble://` whenever an unambiguous match exists, and evicts dead LAN entries on `1200 ms` TCP probe failure.
  - Skips the 6-second ghost wait for cached static BR/EDR RFCOMM targets (e.g. Samsung tablets/phones) and reduces outbound `WIFI_LAN` connect timeout from `4 s` to `1500 ms`.
  - Guards BlueZ cache eviction (`remove_stale_bluez_device`) with `is_paired()` / `is_connected()` checks so bonded devices are never unpaired.
  - Fixes `tokio::select!` `RecvError::Closed` spin-loop edge cases and cleanly awaits `mdns-sd` daemon shutdown with zero `ERROR` log spam.

### 3. Seamless Arch + Hyprland + Caelestia Desktop Integration
- **Deterministic tray ID:** Uses `TrayIconBuilder::with_id("open-quickshare")` (`tray-icon tray app open-quickshare`) so Caelestia `bar.tray.iconSubs` can reliably swap in a monochrome SVG tray icon across reboots.
- **Thunar custom action support:** Extends `integration.rs` to manage `~/.config/Thunar/uca.xml` (`Send via Quick Share`) alongside Dolphin and Nautilus.
- **Cloud Linux CI builds:** Automated `ubuntu-24.04` GitHub Actions workflow (`.github/workflows/build-linux-binary.yml`) running `cargo test`, `ts-check`, Vitest, and `pnpm tauri build --no-bundle` to produce a standalone x86-64 Linux binary compatible with rolling Arch Linux.

---

## Installing the Latest Build (Arch Linux x86_64)

### Runtime Dependencies
```bash
sudo pacman -S --needed bluez bluez-utils networkmanager wpa_supplicant dnsmasq webkit2gtk-4.1
```
- Ensure `iwd.service` is masked if using `wpa_supplicant` with NetworkManager (`sudo systemctl mask iwd.service`).
- Ensure only one mDNS responder owns UDP `5353` (if running `avahi-daemon`, set `MulticastDNS=no` in `/etc/systemd/resolved.conf.d/10-no-mdns.conf`).
- Set your wireless regulatory domain in `/etc/conf.d/wireless-regdom` (e.g. `WIRELESS_REGDOM="IN"`) so 5 GHz AP / Wi-Fi Direct channels are unlocked.

### Download & Install
1. Download the latest `open-quickshare-linux-x64.tar.gz` (or `rquickshare` binary) from the [**Releases**](https://github.com/negativesalt/open-quickshare-arch-m3e/releases) page (or download `open-quickshare-linux-x64.zip` from the latest green **Build Linux Release Binary** run under **Actions**).
2. Install with `oqs-install-bin`:
   ```fish
   oqs-install-bin ~/Downloads/open-quickshare-linux-x64.zip
   ```
   Or manually:
   ```bash
   tar -xzf ~/Downloads/open-quickshare-linux-x64.tar.gz -C /tmp
   install -m 755 /tmp/rquickshare ~/.local/opt/open-quickshare-0.17.0/usr/bin/rquickshare
   systemctl --user restart open-quickshare.service
   ```

---

## Building from Source

```bash
cd app/main
pnpm install
pnpm ts-check
pnpm vitest run tests/unit/scheme.test.ts
pnpm vite:build
cargo test --manifest-path ../../core_lib/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml
pnpm tauri build --no-bundle
```
The compiled binary is written to `app/main/src-tauri/target/release/rquickshare`.

---

## Upstream Credits
Built on [`ignotusbucius/open-quickshare`](https://github.com/ignotusbucius/open-quickshare) and [`Martichou/rquickshare`](https://github.com/Martichou/rquickshare).
