//! Dashboard settings persisted via multiplexer.

use crate::multiplexer::Multiplexer;

const SETTING_HIDE_STALE: &str = "hide_stale";
const SETTING_PREVIEW_SIZE: &str = "preview_size";

/// Load hide_stale filter state from multiplexer settings
pub fn load_hide_stale(mux: &dyn Multiplexer) -> bool {
    mux.load_setting(SETTING_HIDE_STALE)
        .map(|s| s.trim() == "true")
        .unwrap_or(false)
}

/// Save hide_stale filter state to multiplexer settings
pub fn save_hide_stale(mux: &dyn Multiplexer, hide_stale: bool) {
    let _ = mux.save_setting(
        SETTING_HIDE_STALE,
        if hide_stale { "true" } else { "false" },
    );
}

/// Load preview size from multiplexer settings.
/// Returns None if not set (so config default can be used).
pub fn load_preview_size(mux: &dyn Multiplexer) -> Option<u8> {
    mux.load_setting(SETTING_PREVIEW_SIZE)
        .and_then(|s| s.trim().parse().ok())
}

/// Save preview size to multiplexer settings
pub fn save_preview_size(mux: &dyn Multiplexer, size: u8) {
    let _ = mux.save_setting(SETTING_PREVIEW_SIZE, &size.to_string());
}
