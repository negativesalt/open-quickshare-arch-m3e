# Open QuickShare (Arch Linux + Material 3 Expressive)

> **AI Disclosure (`ai-generated`):** All modifications in this repository—including the 5 GHz Wi-Fi/hotspot and Android device BWU routing fixes, `iwd` D-Bus activation safeguards, and Material 3 Expressive / dynamic wallpaper color scheme customizations—were AI-generated with human prompting, testing, and verification on Arch Linux.

Based on **[ignotusbucius/open-quickshare](https://github.com/ignotusbucius/open-quickshare)** (originally derived from **[Martichou/rquickshare](https://github.com/Martichou/rquickshare)**), licensed under **GPL-3.0**.

## Included in This Edition
- **Material 3 Expressive & Dynamic Wallpaper Colors:** Material 3 Expressive styling and wallpaper-derived color scheme adjustments.
- **5 GHz Hotspot & Android Device Routing (`inbound.rs`, `outbound.rs`, `hotspot.rs`, `manager.rs`):**
  - Defaults outbound 5 GHz capability appropriately (`peer_5ghz`) and drops `hotspot_guard` / `join_guard` promptly after transfers finish.
  - Routes Android tablets to role-switch hosting while hosting 5 GHz (80 MHz) directly for Android phones, with a 2.4 GHz fallback guard.
- **`iwd` D-Bus Safeguard (`hotspot.rs`):** Checks whether `iwd.service` is active before invoking `iwctl` so a disabled (unmasked) `iwd` unit is not inadvertently D-Bus-activated under a `wpa_supplicant` + `NetworkManager` setup.
