//! WezTerm backend implementation for the Multiplexer trait.
//!
//! This module provides WezTermBackend, which wraps all WezTerm-specific operations
//! and exposes them through the Multiplexer trait interface.

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::cmd::Cmd;
use crate::config::{Config, PaneConfig};

use super::handshake::UnixPipeHandshake;
use super::types::*;
use super::util;
use super::{Multiplexer, PaneHandshake};

/// WezTerm pane information from `wezterm cli list --format json`
#[derive(Debug, Deserialize)]
struct WezTermPane {
    // The following fields are required for JSON deserialization from `wezterm cli list`
    // but are not used after parsing. The allow(dead_code) suppresses false positives.
    #[allow(dead_code)]
    window_id: u64,
    tab_id: u64,
    pane_id: u64,
    workspace: String,
    /// Terminal title (set by running process via escape sequences)
    title: String,
    /// Explicit tab title (we set this for window names)
    tab_title: String,
    /// Working directory in format "file://hostname/path"
    cwd: String,
    #[allow(dead_code)]
    tty_name: Option<String>,
    #[allow(dead_code)]
    is_active: bool,
    #[allow(dead_code)]
    is_zoomed: bool,
    #[allow(dead_code)]
    cursor_x: u64,
    #[allow(dead_code)]
    cursor_y: u64,
}

impl WezTermPane {
    /// Parse cwd from "file://hostname/path" format to PathBuf
    fn cwd_path(&self) -> PathBuf {
        // Format: "file://hostname/path" or "file:///path" (empty hostname)
        self.cwd
            .strip_prefix("file://")
            .and_then(|s| {
                // Find first / after hostname
                s.find('/').map(|idx| PathBuf::from(&s[idx..]))
            })
            .unwrap_or_else(|| {
                // Fallback: try parsing as plain path
                PathBuf::from(&self.cwd)
            })
    }
}

/// Persistent registry for WezTerm pane status tracking.
///
/// WezTerm doesn't have per-pane metadata storage like tmux's @workmux_* options,
/// so we use a file-based registry. Reads and writes are best-effort (silently
/// ignore errors) since this is just status tracking, not critical data.
///
/// **Design principle**: WezTerm CLI is the source of truth for what panes exist.
/// This registry ONLY stores status data (icon, timestamp, exit detection title)
/// that can't be obtained from the CLI. Discovery of workmux-managed panes uses
/// the `tab_title` prefix ("wm-") from the CLI.
#[derive(Debug, Serialize, Deserialize, Default)]
struct Registry {
    /// Per-pane status entries (keyed by pane_id)
    /// Only stores status data - pane existence comes from WezTerm CLI
    #[serde(default)]
    pane_status: HashMap<String, PaneStatus>,
    /// Global settings (like dashboard preferences)
    #[serde(default)]
    settings: HashMap<String, String>,
}

/// Status data for a single pane. Only stores info that can't come from WezTerm CLI.
#[derive(Debug, Serialize, Deserialize, Clone)]
struct PaneStatus {
    /// Current status icon (set by agent hooks)
    #[serde(default)]
    icon: Option<String>,
    /// Unix timestamp when status was last set
    #[serde(default)]
    status_ts: Option<u64>,
    /// Terminal title when status was set (for exit detection)
    #[serde(default)]
    stored_title: Option<String>,
}

impl Registry {
    /// Get the path to the registry file.
    fn path() -> PathBuf {
        // Try XDG_DATA_HOME first, then ~/.local/share, then /tmp as last resort
        std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .ok()
            .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("workmux/wezterm-registry.json")
    }

    /// Load registry from disk, returning empty registry on any error.
    fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    /// Save registry to disk. Silently ignores errors (best-effort).
    ///
    /// Uses atomic write (temp file + rename) to prevent corruption from
    /// interrupted writes.
    fn save(&self) {
        let path = Self::path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let temp_path = path.with_extension("tmp");
            if std::fs::write(&temp_path, &json).is_ok() {
                let _ = std::fs::rename(&temp_path, &path);
            }
        }
    }
}

/// WezTerm backend implementation.
#[derive(Debug, Default)]
pub struct WezTermBackend;

impl WezTermBackend {
    /// Create a new WezTermBackend instance.
    pub fn new() -> Self {
        Self
    }

    /// Query all panes from WezTerm.
    fn list_panes(&self) -> Result<Vec<WezTermPane>> {
        let output = Cmd::new("wezterm")
            .args(&["cli", "list", "--format", "json"])
            .run_and_capture_stdout()
            .context("Failed to list WezTerm panes")?;

        let panes: Vec<WezTermPane> =
            serde_json::from_str(&output).context("Failed to parse WezTerm pane list")?;

        Ok(panes)
    }

    /// Get info for a specific pane.
    fn get_pane_info(&self, pane_id: &str) -> Result<WezTermPane> {
        let panes = self.list_panes()?;
        panes
            .into_iter()
            .find(|p| p.pane_id.to_string() == pane_id)
            .ok_or_else(|| anyhow!("Pane {} not found", pane_id))
    }

    /// Get the current workspace name from the environment.
    ///
    /// Returns the workspace of the current pane (from WEZTERM_PANE env var).
    /// Returns None if not running inside WezTerm or if the pane can't be found.
    fn current_workspace(&self) -> Option<String> {
        let pane_id = std::env::var("WEZTERM_PANE").ok()?;
        let panes = self.list_panes().ok()?;
        panes
            .iter()
            .find(|p| p.pane_id.to_string() == pane_id)
            .map(|p| p.workspace.clone())
    }

    /// Set the tab title for a pane.
    fn set_tab_title(&self, pane_id: &str, title: &str) -> Result<()> {
        Cmd::new("wezterm")
            .args(&["cli", "set-tab-title", "--pane-id", pane_id, title])
            .run()
            .context("Failed to set tab title")?;
        Ok(())
    }

    /// Sets the "working" status on a pane.
    fn set_pane_working_status(&self, pane_id: &str, config: &Config) -> Result<()> {
        let icon = config.status_icons.working();

        // Ensure the status format is applied so the icon shows up
        if config.status_format.unwrap_or(true) {
            let _ = self.ensure_status_format(pane_id);
        }

        self.set_status(pane_id, icon, false)?;
        Ok(())
    }

    /// Split a pane with a shell script, passing arguments correctly to WezTerm.
    /// This avoids the quoting issues with wrapper_command by passing sh, -c, and script separately.
    fn split_pane_with_script(
        &self,
        target_pane_id: &str,
        direction: SplitDirection,
        cwd: &Path,
        size: Option<u16>,
        percentage: Option<u8>,
        script: &str,
    ) -> Result<String> {
        let direction_arg = match direction {
            SplitDirection::Horizontal => "--horizontal",
            SplitDirection::Vertical => "--top-level",
        };

        let cwd_str = cwd.to_string_lossy();
        let mut args = vec![
            "cli",
            "split-pane",
            "--pane-id",
            target_pane_id,
            "--cwd",
            &*cwd_str,
            direction_arg,
        ];

        let percent_arg;
        if let Some(p) = percentage {
            percent_arg = format!("{}", p);
            args.push("--percent");
            args.push(&percent_arg);
        }
        let _ = size; // WezTerm doesn't support absolute sizes via CLI

        // Pass sh -c <script> as separate arguments
        args.push("--");
        args.push("sh");
        args.push("-c");
        args.push(script);

        let output = Cmd::new("wezterm")
            .args(&args)
            .run_and_capture_stdout()
            .context("Failed to split WezTerm pane with script")?;

        Ok(output.trim().to_string())
    }

    /// Respawn a pane with a shell script, passing arguments correctly to WezTerm.
    fn respawn_pane_with_script(&self, pane_id: &str, cwd: &Path, script: &str) -> Result<String> {
        let panes = self.list_panes()?;
        let current_ws = self.current_workspace();

        let target = panes
            .iter()
            .find(|p| {
                p.pane_id.to_string() == pane_id
                    && current_ws.as_ref().is_none_or(|ws| &p.workspace == ws)
            })
            .ok_or_else(|| anyhow!("Pane {} not found", pane_id))?;

        let tab_id = target.tab_id;
        let original_tab_title = target.tab_title.clone();

        // Find a sibling pane in the same tab
        let sibling = panes.iter().find(|p| {
            p.tab_id == tab_id
                && p.pane_id.to_string() != pane_id
                && current_ws.as_ref().is_none_or(|ws| &p.workspace == ws)
        });

        if let Some(sib) = sibling {
            // Has sibling: kill target, split from sibling with script
            Cmd::new("wezterm")
                .args(&["cli", "kill-pane", "--pane-id", pane_id])
                .run()?;

            let new_pane_id = self.split_pane_with_script(
                &sib.pane_id.to_string(),
                SplitDirection::Horizontal,
                cwd,
                None,
                None,
                script,
            )?;

            Ok(new_pane_id)
        } else {
            // Only pane in tab: spawn new tab with script, kill old
            let cwd_str = cwd.to_string_lossy();

            // Pass sh -c <script> as separate arguments
            let output = Cmd::new("wezterm")
                .args(&["cli", "spawn", "--cwd", &*cwd_str, "--", "sh", "-c", script])
                .run_and_capture_stdout()
                .context("Failed to spawn new tab with script")?;

            let new_pane_id = output.trim().to_string();

            // Set tab title to preserve window name
            self.set_tab_title(&new_pane_id, &original_tab_title)?;

            // Kill old pane
            let _ = Cmd::new("wezterm")
                .args(&["cli", "kill-pane", "--pane-id", pane_id])
                .run();

            Ok(new_pane_id)
        }
    }
}

impl Multiplexer for WezTermBackend {
    fn name(&self) -> &'static str {
        "wezterm"
    }

    // === Server/Session ===

    fn is_running(&self) -> Result<bool> {
        Cmd::new("wezterm").args(&["cli", "list"]).run_as_check()
    }

    fn current_pane_id(&self) -> Option<String> {
        std::env::var("WEZTERM_PANE").ok()
    }

    fn get_client_active_pane_path(&self) -> Result<PathBuf> {
        let pane_id = std::env::var("WEZTERM_PANE")
            .context("Not running inside WezTerm (WEZTERM_PANE not set)")?;

        let panes = self.list_panes()?;
        let current = panes
            .iter()
            .find(|p| p.pane_id.to_string() == pane_id)
            .ok_or_else(|| anyhow!("Current pane {} not found", pane_id))?;

        let path = current.cwd_path();
        if path.as_os_str().is_empty() {
            return Err(anyhow!("Empty path returned from WezTerm"));
        }

        Ok(path)
    }

    // === Window/Tab Management ===

    fn create_window(&self, params: CreateWindowParams) -> Result<String> {
        let full_name = util::prefixed(params.prefix, params.name);
        let cwd_str = params.cwd.to_string_lossy();

        // Note: WezTerm doesn't support "insert after" - tabs appear at end
        // params.after_window is ignored (different from tmux)
        // spawn without --new-window creates a new tab in the current window
        let output = Cmd::new("wezterm")
            .args(&["cli", "spawn", "--cwd", &*cwd_str])
            .run_and_capture_stdout()
            .context("Failed to create WezTerm tab")?;

        let pane_id = output.trim().to_string();

        // CRITICAL: Set tab_title for persistent window naming
        self.set_tab_title(&pane_id, &full_name)?;

        Ok(pane_id)
    }

    fn kill_window(&self, full_name: &str) -> Result<()> {
        let panes = self.list_panes()?;
        let current_ws = self.current_workspace();

        // Find all panes in tabs matching this tab_title (filtered by workspace)
        let tab_panes: Vec<_> = panes
            .iter()
            .filter(|p| {
                p.tab_title == full_name && current_ws.as_ref().is_none_or(|ws| &p.workspace == ws)
            })
            .collect();

        if tab_panes.is_empty() {
            return Ok(()); // Already gone
        }

        // Prune status entries for these panes (best-effort cleanup)
        let mut registry = Registry::load();
        for pane in &tab_panes {
            registry.pane_status.remove(&pane.pane_id.to_string());
        }
        registry.save();

        // Kill in reverse order (last pane first)
        for pane in tab_panes.iter().rev() {
            let _ = Cmd::new("wezterm")
                .args(&["cli", "kill-pane", "--pane-id", &pane.pane_id.to_string()])
                .run();
        }
        Ok(())
    }

    fn schedule_window_close(&self, full_name: &str, delay: Duration) -> Result<()> {
        let panes = self.list_panes()?;
        let current_ws = self.current_workspace();

        let tab_panes: Vec<_> = panes
            .iter()
            .filter(|p| {
                p.tab_title == full_name && current_ws.as_ref().is_none_or(|ws| &p.workspace == ws)
            })
            .collect();

        if tab_panes.is_empty() {
            return Ok(());
        }

        // Build kill commands for all panes (reverse order)
        let kill_cmds: String = tab_panes
            .iter()
            .rev()
            .map(|p| format!("wezterm cli kill-pane --pane-id {}", p.pane_id))
            .collect::<Vec<_>>()
            .join("; ");

        let script = format!(
            "nohup sh -c 'sleep {}; {}' >/dev/null 2>&1 &",
            delay.as_secs_f64(),
            kill_cmds
        );

        Cmd::new("sh").args(&["-c", &script]).run()?;
        Ok(())
    }

    fn select_window(&self, prefix: &str, name: &str) -> Result<()> {
        let full_name = util::prefixed(prefix, name);
        let panes = self.list_panes()?;
        let current_ws = self.current_workspace();

        // Find tab by tab_title (filtered by workspace)
        let target = panes
            .iter()
            .find(|p| {
                p.tab_title == full_name && current_ws.as_ref().is_none_or(|ws| &p.workspace == ws)
            })
            .ok_or_else(|| anyhow!("Window '{}' not found", full_name))?;

        Cmd::new("wezterm")
            .args(&[
                "cli",
                "activate-tab",
                "--tab-id",
                &target.tab_id.to_string(),
            ])
            .run()
            .context("Failed to activate tab")?;
        Ok(())
    }

    fn window_exists(&self, prefix: &str, name: &str) -> Result<bool> {
        let full_name = util::prefixed(prefix, name);
        self.window_exists_by_full_name(&full_name)
    }

    fn window_exists_by_full_name(&self, full_name: &str) -> Result<bool> {
        let names = self.get_all_window_names()?;
        Ok(names.contains(full_name))
    }

    fn current_window_name(&self) -> Result<Option<String>> {
        let pane_id = match std::env::var("WEZTERM_PANE") {
            Ok(id) => id,
            Err(_) => return Ok(None),
        };

        let panes = self.list_panes()?;
        let current = panes.iter().find(|p| p.pane_id.to_string() == pane_id);

        Ok(current.map(|p| p.tab_title.clone()))
    }

    fn get_all_window_names(&self) -> Result<HashSet<String>> {
        let panes = self.list_panes()?;
        let current_ws = self.current_workspace();

        // Collect unique tab_titles (our window names), filtered by current workspace
        // If we can't determine the workspace (not in WezTerm), show all
        let names: HashSet<String> = panes
            .iter()
            .filter(|p| current_ws.as_ref().is_none_or(|ws| &p.workspace == ws))
            .map(|p| p.tab_title.clone())
            .collect();

        Ok(names)
    }

    fn filter_active_windows(&self, windows: &[String]) -> Result<Vec<String>> {
        let all_current = self.get_all_window_names()?;

        Ok(windows
            .iter()
            .filter(|w| all_current.contains(*w))
            .cloned()
            .collect())
    }

    fn find_last_window_with_prefix(&self, _prefix: &str) -> Result<Option<String>> {
        // WezTerm doesn't support tab insertion ordering via CLI
        // Return None - new tabs will appear at end
        Ok(None)
    }

    fn find_last_window_with_base_handle(
        &self,
        _prefix: &str,
        _base_handle: &str,
    ) -> Result<Option<String>> {
        // WezTerm doesn't support tab insertion ordering via CLI
        Ok(None)
    }

    fn wait_until_windows_closed(&self, full_window_names: &[String]) -> Result<()> {
        if full_window_names.is_empty() {
            return Ok(());
        }

        let targets: HashSet<String> = full_window_names.iter().cloned().collect();

        if targets.len() == 1 {
            println!("Waiting for window '{}' to close...", full_window_names[0]);
        } else {
            println!("Waiting for {} windows to close...", targets.len());
        }

        loop {
            if !self.is_running()? {
                return Ok(());
            }

            let current_windows = self.get_all_window_names()?;

            let any_exists = targets
                .iter()
                .any(|target| current_windows.contains(target));

            if !any_exists {
                return Ok(());
            }

            thread::sleep(Duration::from_millis(500));
        }
    }

    fn navigate_and_close_window(
        &self,
        prefix: &str,
        target_name: &str,
        source_name: &str,
        delay: Duration,
        trash_path: Option<&Path>,
    ) -> Result<()> {
        let source_full = util::prefixed(prefix, source_name);

        // WezTerm doesn't support atomic multi-operation scripts like tmux run-shell,
        // so we perform these as separate operations.

        // 1. Schedule the source window to close after delay
        self.schedule_window_close(&source_full, delay)?;

        // 2. Navigate to the target window
        self.select_window(prefix, target_name)?;

        // 3. Handle trash deletion separately (spawn background process)
        if let Some(trash_path) = trash_path {
            let delay_secs = format!("{:.3}", delay.as_secs_f64());
            let script = format!(
                "nohup sh -c 'sleep {}; rm -rf {}' >/dev/null 2>&1 &",
                delay_secs,
                util::shell_escape(&trash_path.to_string_lossy()),
            );
            let _ = Cmd::new("sh").args(&["-c", &script]).run();
        }

        Ok(())
    }

    // === Pane Management ===

    fn split_pane(&self, params: SplitPaneParams) -> Result<String> {
        let direction_arg = match params.direction {
            SplitDirection::Horizontal => "--horizontal",
            SplitDirection::Vertical => "--top-level",
        };

        let cwd_str = params.cwd.to_string_lossy();
        let mut args = vec![
            "cli",
            "split-pane",
            "--pane-id",
            params.target_pane_id,
            "--cwd",
            &*cwd_str,
            direction_arg,
        ];

        // Handle size (percentage preferred)
        let percent_arg;
        if let Some(p) = params.percentage {
            percent_arg = format!("{}", p);
            args.push("--percent");
            args.push(&percent_arg);
        }
        // Note: WezTerm split-pane doesn't support absolute cell sizes via CLI

        // WezTerm expects command and args separately after --
        // If cmd starts with "sh -c ", split it properly
        let cmd_parts: Vec<String>;
        if let Some(c) = params.command {
            if let Some(script) = c.strip_prefix("sh -c ") {
                // Remove surrounding quotes from the script
                let script = script.trim_matches('\'');
                cmd_parts = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
            } else {
                cmd_parts = vec![c.to_string()];
            }
            args.push("--");
            for part in &cmd_parts {
                args.push(part);
            }
        }

        let output = Cmd::new("wezterm")
            .args(&args)
            .run_and_capture_stdout()
            .context("Failed to split WezTerm pane")?;

        Ok(output.trim().to_string())
    }

    fn select_pane(&self, pane_id: &str) -> Result<()> {
        Cmd::new("wezterm")
            .args(&["cli", "activate-pane", "--pane-id", pane_id])
            .run()
            .context("Failed to select pane")?;
        Ok(())
    }

    fn switch_to_pane(&self, pane_id: &str) -> Result<()> {
        // Check if we need to switch workspaces first
        let panes = self.list_panes()?;
        if let Some(target) = panes.iter().find(|p| p.pane_id.to_string() == pane_id) {
            let target_workspace = &target.workspace;
            if let Some(current) = self.current_workspace() {
                if &current != target_workspace {
                    // Cross-workspace switch: send escape sequence to trigger Lua handler
                    // Use tab_title (stable across mux contexts) instead of pane_id
                    send_pane_switch_signal(target_workspace, &target.tab_title);
                    return Ok(());
                }
            }
        }

        // Same workspace: use CLI directly
        self.select_pane(pane_id)
    }

    fn respawn_pane(&self, pane_id: &str, cwd: &Path, cmd: Option<&str>) -> Result<String> {
        let panes = self.list_panes()?;
        let target = panes
            .iter()
            .find(|p| p.pane_id.to_string() == pane_id)
            .ok_or_else(|| anyhow!("Pane {} not found", pane_id))?;

        let tab_id = target.tab_id;
        let original_tab_title = target.tab_title.clone();

        // Find a sibling pane in the same tab (to split from after kill)
        let sibling = panes
            .iter()
            .find(|p| p.tab_id == tab_id && p.pane_id.to_string() != pane_id);

        if let Some(sib) = sibling {
            // Has sibling: kill target, split from sibling
            Cmd::new("wezterm")
                .args(&["cli", "kill-pane", "--pane-id", pane_id])
                .run()?;

            let new_pane_id = self.split_pane(SplitPaneParams {
                target_pane_id: &sib.pane_id.to_string(),
                direction: SplitDirection::Horizontal,
                cwd,
                size: None,
                percentage: None,
                command: cmd,
            })?;

            Ok(new_pane_id)
        } else {
            // Only pane in tab: spawn new tab, kill old
            let cwd_str = cwd.to_string_lossy();
            let mut args = vec!["cli", "spawn", "--cwd", &*cwd_str];

            // WezTerm expects command and args separately after --
            // If cmd starts with "sh -c ", split it properly
            let cmd_parts: Vec<String>;
            if let Some(c) = cmd {
                if let Some(script) = c.strip_prefix("sh -c ") {
                    // Remove surrounding quotes from the script
                    let script = script.trim_matches('\'');
                    cmd_parts = vec!["sh".to_string(), "-c".to_string(), script.to_string()];
                } else {
                    cmd_parts = vec![c.to_string()];
                }
                args.push("--");
                for part in &cmd_parts {
                    args.push(part);
                }
            }

            let output = Cmd::new("wezterm")
                .args(&args)
                .run_and_capture_stdout()
                .context("Failed to spawn new tab")?;

            let new_pane_id = output.trim().to_string();

            // Set tab title to preserve window name
            self.set_tab_title(&new_pane_id, &original_tab_title)?;

            // Kill old pane (tab will close but new tab exists)
            let _ = Cmd::new("wezterm")
                .args(&["cli", "kill-pane", "--pane-id", pane_id])
                .run();

            Ok(new_pane_id)
        }
    }

    fn capture_pane(&self, pane_id: &str, lines: u16) -> Option<String> {
        // Note: We don't use --escapes to avoid partial escape sequences like (B
        // appearing in the preview. Plain text is cleaner for dashboard display.
        let output = Cmd::new("wezterm")
            .args(&["cli", "get-text", "--pane-id", pane_id])
            .run_and_capture_stdout()
            .ok()?;

        // get-text returns all scrollback; take last N lines
        let all_lines: Vec<&str> = output.lines().collect();
        let start = all_lines.len().saturating_sub(lines as usize);
        Some(all_lines[start..].join("\n"))
    }

    fn get_pane_current_command(&self, pane_id: &str) -> Result<String> {
        // WezTerm doesn't expose foreground process name via CLI
        // Use the terminal title as a proxy
        let panes = self.list_panes()?;
        let pane = panes
            .iter()
            .find(|p| p.pane_id.to_string() == pane_id)
            .ok_or_else(|| anyhow!("Pane {} not found", pane_id))?;

        Ok(pane.title.clone())
    }

    // === Text I/O ===

    fn send_keys(&self, pane_id: &str, command: &str) -> Result<()> {
        // WezTerm send-text sends literal text
        Cmd::new("wezterm")
            .args(&[
                "cli",
                "send-text",
                "--pane-id",
                pane_id,
                "--no-paste",
                command,
            ])
            .run()?;

        // Send Enter
        Cmd::new("wezterm")
            .args(&["cli", "send-text", "--pane-id", pane_id, "--no-paste", "\r"])
            .run()?;

        Ok(())
    }

    fn send_keys_to_agent(&self, pane_id: &str, command: &str, agent: Option<&str>) -> Result<()> {
        if util::is_claude_agent(agent) && command.starts_with('!') {
            // Send ! first
            Cmd::new("wezterm")
                .args(&["cli", "send-text", "--pane-id", pane_id, "--no-paste", "!"])
                .run()
                .context("Failed to send ! to pane")?;

            // Small delay to let Claude register the !
            thread::sleep(Duration::from_millis(50));

            // Send the rest of the command (without the !)
            Cmd::new("wezterm")
                .args(&[
                    "cli",
                    "send-text",
                    "--pane-id",
                    pane_id,
                    "--no-paste",
                    &command[1..],
                ])
                .run()
                .context("Failed to send keys to pane")?;

            // Send Enter
            Cmd::new("wezterm")
                .args(&["cli", "send-text", "--pane-id", pane_id, "--no-paste", "\r"])
                .run()
                .context("Failed to send Enter key to pane")?;

            Ok(())
        } else {
            self.send_keys(pane_id, command)
        }
    }

    fn send_key(&self, pane_id: &str, key: &str) -> Result<()> {
        Cmd::new("wezterm")
            .args(&["cli", "send-text", "--pane-id", pane_id, "--no-paste", key])
            .run()
            .context("Failed to send key to pane")?;
        Ok(())
    }

    fn paste_multiline(&self, pane_id: &str, content: &str) -> Result<()> {
        // Without --no-paste, WezTerm uses bracketed paste
        Cmd::new("wezterm")
            .args(&["cli", "send-text", "--pane-id", pane_id, content])
            .run()?;

        // Send Enter to submit
        Cmd::new("wezterm")
            .args(&["cli", "send-text", "--pane-id", pane_id, "--no-paste", "\r"])
            .run()?;

        Ok(())
    }

    // === Shell ===

    fn get_default_shell(&self) -> Result<String> {
        // WezTerm doesn't have a config query CLI
        // Use $SHELL or fall back to /bin/bash
        std::env::var("SHELL").or_else(|_| Ok("/bin/bash".to_string()))
    }

    fn create_handshake(&self) -> Result<Box<dyn PaneHandshake>> {
        Ok(Box::new(UnixPipeHandshake::new()?))
    }

    // === Status ===

    fn set_status(&self, pane_id: &str, icon: &str, exit_detection: bool) -> Result<()> {
        let mut registry = Registry::load();

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Get current terminal title for exit detection if needed
        let stored_title = if exit_detection {
            self.get_pane_info(pane_id)
                .ok()
                .map(|info| info.title.clone())
        } else {
            None
        };

        // Update or create status entry
        // NOTE: We do NOT modify tab_title here - it's our stable identifier
        // Status is only stored in registry, displayed in dashboard
        registry.pane_status.insert(
            pane_id.to_string(),
            PaneStatus {
                icon: Some(icon.to_string()),
                status_ts: Some(now),
                stored_title,
            },
        );

        registry.save();
        Ok(())
    }

    fn clear_status(&self, pane_id: &str) -> Result<()> {
        let mut registry = Registry::load();

        // Simply remove the status entry - no need to modify tab_title
        // tab_title remains our stable identifier (e.g., "wm-feature-name")
        registry.pane_status.remove(pane_id);
        registry.save();

        Ok(())
    }

    fn get_all_agent_panes(&self) -> Result<Vec<AgentPane>> {
        // NEW DESIGN: WezTerm CLI is the source of truth for what panes exist.
        // Discovery is via tab_title prefix ("wm-"), not registry.
        // Registry only stores status data (icon, timestamp, exit detection).
        let live_panes = self.list_panes()?;
        let mut registry = Registry::load();
        let current_ws = self.current_workspace();

        // Workmux prefix - tabs we manage have tab_title starting with this
        const WM_PREFIX: &str = "wm-";

        // Track which pane_ids we see live, for pruning stale registry entries
        let live_ids: HashSet<String> = live_panes.iter().map(|p| p.pane_id.to_string()).collect();

        let mut agents = vec![];
        for pane in &live_panes {
            // Discovery: only include panes with workmux tab_title prefix
            if !pane.tab_title.starts_with(WM_PREFIX) {
                continue;
            }

            // Filter by current workspace if known
            if let Some(ref ws) = current_ws
                && &pane.workspace != ws
            {
                continue;
            }

            let pane_id_str = pane.pane_id.to_string();

            // Lookup optional status from registry
            let status = registry.pane_status.get(&pane_id_str);

            // Exit detection: if title changed from command to shell prompt
            if let Some(st) = status
                && let Some(stored_title) = &st.stored_title
                && title_indicates_shell_prompt(&pane.title)
                && !title_indicates_shell_prompt(stored_title)
            {
                // Agent exited - skip this pane
                continue;
            }

            agents.push(AgentPane {
                session: pane.workspace.clone(),
                window_name: pane.tab_title.clone(),
                pane_id: pane_id_str,
                path: pane.cwd_path(),
                pane_title: if pane.title.is_empty() {
                    None
                } else {
                    Some(pane.title.clone())
                },
                status: status.and_then(|s| s.icon.clone()),
                status_ts: status.and_then(|s| s.status_ts),
            });
        }

        // Prune stale registry entries (pane_ids no longer in live panes)
        // This is safe because registry only stores status data, not critical info
        let before_count = registry.pane_status.len();
        registry.pane_status.retain(|id, _| live_ids.contains(id));
        if registry.pane_status.len() < before_count {
            registry.save();
        }

        Ok(agents)
    }

    fn ensure_status_format(&self, _pane_id: &str) -> Result<()> {
        // No-op for WezTerm - status is stored in registry and displayed in dashboard
        Ok(())
    }

    // === Settings ===

    fn load_setting(&self, key: &str) -> Option<String> {
        Registry::load().settings.get(key).cloned()
    }

    fn save_setting(&self, key: &str, value: &str) -> Result<()> {
        let mut registry = Registry::load();
        registry.settings.insert(key.to_string(), value.to_string());
        registry.save();
        Ok(())
    }

    // === Multi-Session/Workspace Support ===

    fn current_session(&self) -> Option<String> {
        self.current_workspace()
    }

    fn get_all_agent_panes_all_sessions(&self) -> Result<Vec<AgentPane>> {
        // `wezterm cli list` returns ALL panes across ALL workspaces.
        // Same as get_all_agent_panes() but without the workspace filter.
        let live_panes = self.list_panes()?;
        let mut registry = Registry::load();

        // Workmux prefix - tabs we manage have tab_title starting with this
        const WM_PREFIX: &str = "wm-";

        // Track which pane_ids we see live, for pruning stale registry entries
        let live_ids: HashSet<String> = live_panes.iter().map(|p| p.pane_id.to_string()).collect();

        let mut agents = vec![];
        for pane in &live_panes {
            // Discovery: only include panes with workmux tab_title prefix
            if !pane.tab_title.starts_with(WM_PREFIX) {
                continue;
            }

            // NOTE: No workspace filter here - include all workspaces

            let pane_id_str = pane.pane_id.to_string();

            // Lookup optional status from registry
            let status = registry.pane_status.get(&pane_id_str);

            // Exit detection: if title changed from command to shell prompt
            if let Some(st) = status
                && let Some(stored_title) = &st.stored_title
                && title_indicates_shell_prompt(&pane.title)
                && !title_indicates_shell_prompt(stored_title)
            {
                // Agent exited - skip this pane
                continue;
            }

            agents.push(AgentPane {
                session: pane.workspace.clone(),
                window_name: pane.tab_title.clone(),
                pane_id: pane_id_str,
                path: pane.cwd_path(),
                pane_title: if pane.title.is_empty() {
                    None
                } else {
                    Some(pane.title.clone())
                },
                status: status.and_then(|s| s.icon.clone()),
                status_ts: status.and_then(|s| s.status_ts),
            });
        }

        // Prune stale registry entries (pane_ids no longer in live panes)
        let before_count = registry.pane_status.len();
        registry.pane_status.retain(|id, _| live_ids.contains(id));
        if registry.pane_status.len() < before_count {
            registry.save();
        }

        Ok(agents)
    }

    fn get_all_window_names_all_sessions(&self) -> Result<HashSet<String>> {
        // `wezterm cli list` returns ALL panes across ALL workspaces.
        // Just collect unique tab_titles.
        let panes = self.list_panes()?;
        let names: HashSet<String> = panes.iter().map(|p| p.tab_title.clone()).collect();
        Ok(names)
    }

    // === Pane Setup ===

    fn setup_panes(
        &self,
        initial_pane_id: &str,
        panes: &[PaneConfig],
        working_dir: &Path,
        options: PaneSetupOptions<'_>,
        config: &Config,
        task_agent: Option<&str>,
    ) -> Result<PaneSetupResult> {
        if panes.is_empty() {
            return Ok(PaneSetupResult {
                focus_pane_id: initial_pane_id.to_string(),
            });
        }

        let mut focus_pane_id: Option<String> = None;
        let mut pane_ids: Vec<String> = vec![initial_pane_id.to_string()];
        let mut current_pane_id = initial_pane_id.to_string();
        let effective_agent = task_agent.or(config.agent.as_deref());
        let shell = self.get_default_shell()?;

        // Handle the first pane (initial pane from window creation)
        if let Some(pane_config) = panes.first() {
            let command_to_run = if pane_config.command.as_deref() == Some("<agent>") {
                effective_agent.map(|agent_cmd| agent_cmd.to_string())
            } else {
                pane_config.command.clone()
            };

            let adjusted_command = if options.run_commands {
                command_to_run.as_ref().map(|cmd| {
                    util::adjust_command(
                        cmd,
                        options.prompt_file_path,
                        working_dir,
                        effective_agent,
                        &shell,
                    )
                })
            } else {
                None
            };

            if let Some(cmd_str) = adjusted_command.as_ref().map(|c| c.as_ref()) {
                let handshake = self.create_handshake()?;
                let (script, _shell_path) = handshake.script_and_shell(&shell);

                // respawn returns the new pane_id
                // Pass script components directly for WezTerm's argument parsing
                current_pane_id =
                    self.respawn_pane_with_script(&current_pane_id, working_dir, &script)?;
                pane_ids[0] = current_pane_id.clone();

                handshake.wait()?;
                self.send_keys(&current_pane_id, cmd_str)?;

                if let Some(Cow::Owned(_)) = &adjusted_command
                    && util::agent_needs_auto_status(effective_agent)
                {
                    let _ = self.set_pane_working_status(&current_pane_id, config);
                }
            }
            if pane_config.focus {
                focus_pane_id = Some(current_pane_id.clone());
            }
        }

        // Create additional panes by splitting
        for pane_config in panes.iter().skip(1) {
            if let Some(ref direction) = pane_config.split {
                let target_pane_idx = pane_config.target.unwrap_or(pane_ids.len() - 1);
                let target_pane_id = pane_ids
                    .get(target_pane_idx)
                    .ok_or_else(|| anyhow!("Invalid target pane index: {}", target_pane_idx))?;

                let command_to_run = if pane_config.command.as_deref() == Some("<agent>") {
                    effective_agent.map(|agent_cmd| agent_cmd.to_string())
                } else {
                    pane_config.command.clone()
                };

                let adjusted_command = if options.run_commands {
                    command_to_run.as_ref().map(|cmd| {
                        util::adjust_command(
                            cmd,
                            options.prompt_file_path,
                            working_dir,
                            effective_agent,
                            &shell,
                        )
                    })
                } else {
                    None
                };

                let mux_direction = match direction {
                    crate::config::SplitDirection::Horizontal => SplitDirection::Horizontal,
                    crate::config::SplitDirection::Vertical => SplitDirection::Vertical,
                };

                let new_pane_id =
                    if let Some(cmd_str) = adjusted_command.as_ref().map(|c| c.as_ref()) {
                        let handshake = self.create_handshake()?;
                        let (script, _shell_path) = handshake.script_and_shell(&shell);

                        let pane_id = self.split_pane_with_script(
                            target_pane_id,
                            mux_direction,
                            working_dir,
                            pane_config.size,
                            pane_config.percentage,
                            &script,
                        )?;

                        handshake.wait()?;
                        self.send_keys(&pane_id, cmd_str)?;

                        if let Some(Cow::Owned(_)) = &adjusted_command
                            && util::agent_needs_auto_status(effective_agent)
                        {
                            let _ = self.set_pane_working_status(&pane_id, config);
                        }

                        pane_id
                    } else {
                        self.split_pane(SplitPaneParams {
                            target_pane_id,
                            direction: mux_direction,
                            cwd: working_dir,
                            size: pane_config.size,
                            percentage: pane_config.percentage,
                            command: None,
                        })?
                    };

                if pane_config.focus {
                    focus_pane_id = Some(new_pane_id.clone());
                }
                pane_ids.push(new_pane_id);
            }
        }

        // No registration needed - panes are discovered via tab_title prefix from WezTerm CLI

        Ok(PaneSetupResult {
            focus_pane_id: focus_pane_id.unwrap_or_else(|| pane_ids[0].clone()),
        })
    }
}

/// Send escape sequence to trigger cross-workspace pane switch via WezTerm's user-var-changed event.
///
/// This requires the user to have a Lua handler in their wezterm.lua.
/// The value is a JSON payload with workspace and tab_title.
/// See `workmux wezterm lua-config` for the required handler.
///
/// Without this handler, the escape sequence is silently ignored.
fn send_pane_switch_signal(workspace: &str, tab_title: &str) {
    use base64::Engine;
    use std::io::Write;

    // Send JSON with workspace and tab_title (stable across mux contexts)
    let payload = format!(r#"{{"workspace":"{}","tab_title":"{}"}}"#, workspace, tab_title);
    let encoded = base64::engine::general_purpose::STANDARD.encode(&payload);
    // OSC 1337 ; SetUserVar=name=base64_value BEL
    print!(
        "\x1b]1337;SetUserVar=workmux-switch-pane={}\x07",
        encoded
    );
    // Flush to ensure it's sent immediately
    let _ = std::io::stdout().flush();
}

// Heuristic: title looks like shell prompt (cwd patterns).
fn title_indicates_shell_prompt(title: &str) -> bool {
    let t = title.trim();
    t == "~"
        || t.starts_with("~/")
        || t.starts_with('/')
        || t.contains(':') // Common prompt patterns like "user@host:~"
        || t.ends_with('$')
        || t.ends_with('#')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_title_indicates_shell_prompt() {
        assert!(title_indicates_shell_prompt("~"));
        assert!(title_indicates_shell_prompt("~/projects"));
        assert!(title_indicates_shell_prompt("/home/user"));
        assert!(title_indicates_shell_prompt("user@host:~"));
        assert!(title_indicates_shell_prompt("$"));
        assert!(title_indicates_shell_prompt("user@host ~ $"));

        // Not shell prompts
        assert!(!title_indicates_shell_prompt("claude"));
        assert!(!title_indicates_shell_prompt("vim main.rs"));
        assert!(!title_indicates_shell_prompt("node index.js"));
    }

    #[test]
    fn test_cwd_path_parsing() {
        let pane = WezTermPane {
            window_id: 0,
            tab_id: 0,
            pane_id: 0,
            workspace: "default".to_string(),
            title: "".to_string(),
            tab_title: "test".to_string(),
            cwd: "file://hostname/home/user/project".to_string(),
            tty_name: None,
            is_active: true,
            is_zoomed: false,
            cursor_x: 0,
            cursor_y: 0,
        };

        assert_eq!(pane.cwd_path(), PathBuf::from("/home/user/project"));
    }

    #[test]
    fn test_cwd_path_parsing_empty_hostname() {
        let pane = WezTermPane {
            window_id: 0,
            tab_id: 0,
            pane_id: 0,
            workspace: "default".to_string(),
            title: "".to_string(),
            tab_title: "test".to_string(),
            cwd: "file:///home/user/project".to_string(),
            tty_name: None,
            is_active: true,
            is_zoomed: false,
            cursor_x: 0,
            cursor_y: 0,
        };

        assert_eq!(pane.cwd_path(), PathBuf::from("/home/user/project"));
    }

    #[test]
    fn test_pane_status_serialization() {
        let status = PaneStatus {
            icon: Some("🔵".to_string()),
            status_ts: Some(1234567891),
            stored_title: Some("claude".to_string()),
        };

        let json = serde_json::to_string(&status).unwrap();
        let parsed: PaneStatus = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.icon, Some("🔵".to_string()));
        assert_eq!(parsed.status_ts, Some(1234567891));
        assert_eq!(parsed.stored_title, Some("claude".to_string()));
    }

    #[test]
    fn test_pane_status_deserialization_with_defaults() {
        // Test that entries with only some fields can be deserialized
        let json = r#"{
            "icon": "🔵"
        }"#;

        let status: PaneStatus = serde_json::from_str(json).unwrap();

        assert_eq!(status.icon, Some("🔵".to_string()));
        assert_eq!(status.status_ts, None);
        assert_eq!(status.stored_title, None);
    }

    #[test]
    fn test_registry_serialization() {
        let mut registry = Registry::default();

        registry.pane_status.insert(
            "42".to_string(),
            PaneStatus {
                icon: Some("🔵".to_string()),
                status_ts: Some(1234567890),
                stored_title: Some("claude".to_string()),
            },
        );

        registry
            .settings
            .insert("dashboard_view".to_string(), "compact".to_string());

        let json = serde_json::to_string_pretty(&registry).unwrap();
        let parsed: Registry = serde_json::from_str(&json).unwrap();

        assert!(parsed.pane_status.contains_key("42"));
        assert_eq!(parsed.pane_status["42"].icon, Some("🔵".to_string()));
        assert_eq!(
            parsed.settings.get("dashboard_view"),
            Some(&"compact".to_string())
        );
    }

    #[test]
    fn test_registry_empty_deserialization() {
        // New schema uses pane_status, but should handle empty gracefully
        let json = r#"{"pane_status": {}, "settings": {}}"#;
        let registry: Registry = serde_json::from_str(json).unwrap();

        assert!(registry.pane_status.is_empty());
        assert!(registry.settings.is_empty());
    }

    #[test]
    fn test_registry_default() {
        let registry = Registry::default();

        assert!(registry.pane_status.is_empty());
        assert!(registry.settings.is_empty());
    }

    #[test]
    fn test_registry_migration_from_old_schema() {
        // Test that old registry with "panes" key deserializes to empty pane_status
        // (migration happens naturally - old data is ignored, new entries use new schema)
        let json = r#"{"panes": {"42": {"window_name": "wm-old"}}, "settings": {}}"#;
        let registry: Registry = serde_json::from_str(json).unwrap();

        // Old "panes" key is ignored, pane_status is empty
        assert!(registry.pane_status.is_empty());
        assert!(registry.settings.is_empty());
    }
}
