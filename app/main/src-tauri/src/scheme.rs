use std::path::PathBuf;

/// Raw contents of the Caelestia colour scheme (generated from the wallpaper),
/// or None when it isn't there. Parsed by the UI.
#[tauri::command]
pub fn get_wallpaper_scheme() -> Option<String> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    std::fs::read_to_string(base.join("caelestia/scheme.json")).ok()
}
