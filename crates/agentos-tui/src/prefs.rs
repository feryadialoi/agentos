//! TUI preference persistence (JSONC, dedicated file).
//!
//! The TUI owns its own small JSONC file so `agentos.jsonc` (which
//! users hand-author with comments) is never rewritten:
//! - workspace: `<workspace>/.agentos/tui.jsonc` (wins)
//! - global:    `~/.config/agentos/tui.jsonc`
//!
//! The `tui` section in `agentos.jsonc` provides *additional defaults*;
//! resolution order (highest first): runtime selection -> workspace
//! tui.jsonc -> global tui.jsonc -> agentos.jsonc `tui` section -> code
//! defaults.

use std::path::{Path, PathBuf};

use agentos::config::TuiSection;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TuiPrefs {
    pub theme: Option<String>,
    pub animations: Option<bool>,
    pub show_status_bar: Option<bool>,
    pub show_tool_details: Option<bool>,
    pub show_agent_panel: Option<bool>,
    /// Sidebar visibility (`None` = automatic at wide widths).
    pub show_sidebar: Option<bool>,
}

impl TuiPrefs {
    /// Merges `other` beneath self (self wins per-field).
    pub fn overlay(self, lower: TuiPrefs) -> TuiPrefs {
        TuiPrefs {
            theme: self.theme.or(lower.theme),
            animations: self.animations.or(lower.animations),
            show_status_bar: self.show_status_bar.or(lower.show_status_bar),
            show_tool_details: self.show_tool_details.or(lower.show_tool_details),
            show_agent_panel: self.show_agent_panel.or(lower.show_agent_panel),
            show_sidebar: self.show_sidebar.or(lower.show_sidebar),
        }
    }

    /// Code defaults for unspecified fields.
    pub fn with_defaults(self) -> Self {
        TuiPrefs {
            theme: self.theme,
            animations: self.animations.or(Some(true)),
            show_status_bar: self.show_status_bar.or(Some(true)),
            show_tool_details: self.show_tool_details.or(Some(true)),
            show_agent_panel: self.show_agent_panel.or(Some(false)),
            show_sidebar: self.show_sidebar.or(None::<bool>),
        }
    }

    pub fn from_section(section: Option<&TuiSection>) -> TuiPrefs {
        TuiPrefs {
            theme: section.and_then(|s| s.theme.clone()),
            animations: section.and_then(|s| s.animations),
            show_status_bar: section.and_then(|s| s.show_status_bar),
            show_tool_details: section.and_then(|s| s.show_tool_details),
            show_agent_panel: section.and_then(|s| s.show_agent_panel),
            show_sidebar: None, // owned by tui.jsonc only
        }
    }
}

/// Loads preferences layered from workspace and global JSONC files.
pub fn load_prefs(workspace: &Path) -> TuiPrefs {
    let global = global_path()
        .filter(|p| p.is_file())
        .and_then(|p| read_prefs(&p))
        .unwrap_or_default();
    let local_path = workspace.join(".agentos").join("tui.jsonc");
    let local = local_path
        .is_file()
        .then(|| read_prefs(&local_path))
        .flatten()
        .unwrap_or_default();
    local.overlay(global)
}

fn global_path() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("agentos")
                .join("tui.jsonc")
        })
}

/// Saves the theme choice to the workspace prefs file, falling back to
/// the global file when workspace isn't writable. Returns where it was
/// written or the io error strings.
pub fn save_theme(workspace: &Path, theme: String) -> Result<Option<PathBuf>, String> {
    let local = workspace.join(".agentos").join("tui.jsonc");
    if let Some(parent) = local.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::debug!("tui prefs: cannot create {}: {e}", parent.display());
        }
    }
    match read_prefs(&local) {
        Some(prefs) => {
            let mut prefs = prefs;
            prefs.theme = Some(theme.clone());
            write_prefs(&local, prefs).map_err(|e| e.to_string())?;
            Ok(Some(local))
        }
        None if !local.is_file() => {
            let fallback_path = global_path().ok_or_else(|| "no HOME available".to_owned())?;
            match write_prefs(
                &local,
                TuiPrefs {
                    theme: Some(theme.clone()),
                    ..Default::default()
                },
            ) {
                Ok(()) => Ok(Some(local)),
                Err(_) => {
                    let mut prefs = global_path()
                        .and_then(|p| read_prefs(&p))
                        .unwrap_or_default();
                    prefs.theme = Some(theme);
                    write_prefs(&fallback_path, prefs).map_err(|e| e.to_string())?;
                    Ok(Some(fallback_path))
                }
            }
        }
        None => {
            // file exists but unreadable; do not overwrite it
            Err(format!("cannot read {}", local.display()))
        }
    }
}

fn read_prefs(path: &Path) -> Option<TuiPrefs> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = json5::from_str(&text).ok()?;
    Some(TuiPrefs {
        theme: value
            .get("theme")
            .and_then(|v| v.as_str())
            .map(String::from),
        animations: value.get("animations").and_then(|v| v.as_bool()),
        show_status_bar: value.get("showStatusBar").and_then(|v| v.as_bool()),
        show_tool_details: value.get("showToolDetails").and_then(|v| v.as_bool()),
        show_agent_panel: value.get("showAgentPanel").and_then(|v| v.as_bool()),
        show_sidebar: value.get("showSidebar").and_then(|v| v.as_bool()),
    })
}

fn write_prefs(path: &Path, prefs: TuiPrefs) -> std::io::Result<()> {
    let mut body = String::from(
        "// AgentOS TUI preferences (owns this file; agentos.jsonc is never rewritten).\n{\n",
    );
    let mut fields: Vec<String> = Vec::new();
    if let Some(theme) = &prefs.theme {
        fields.push(format!("  \"theme\": \"{theme}\""));
    }
    if let Some(v) = prefs.animations {
        fields.push(format!("  \"animations\": {v}"));
    }
    if let Some(v) = prefs.show_status_bar {
        fields.push(format!("  \"showStatusBar\": {v}"));
    }
    if let Some(v) = prefs.show_tool_details {
        fields.push(format!("  \"showToolDetails\": {v}"));
    }
    if let Some(v) = prefs.show_agent_panel {
        fields.push(format!("  \"showAgentPanel\": {v}"));
    }
    if let Some(v) = prefs.show_sidebar {
        fields.push(format!("  \"showSidebar\": {v}"));
    }
    body.push_str(&fields.join(",\n"));
    body.push_str("\n}\n");
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pref_load_defaults_and_overlay() {
        let prefs = TuiPrefs::default().with_defaults();
        assert_eq!(prefs.animations, Some(true));
        assert_eq!(prefs.show_status_bar, Some(true));
        let overlaid = TuiPrefs {
            theme: Some("x".into()),
            ..Default::default()
        }
        .overlay(TuiPrefs {
            theme: Some("y".into()),
            animations: Some(false),
            ..Default::default()
        });
        assert_eq!(overlaid.theme, Some("x".into()));
        assert_eq!(overlaid.animations, Some(false));
    }

    #[test]
    fn writes_and_rereads_theme() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("pro"); // workspace subdir (writable)
        fs::create_dir_all(&ws).unwrap();
        let path = save_theme(&ws, "agentos-dark".into()).unwrap().unwrap();
        assert_eq!(path, ws.join(".agentos").join("tui.jsonc"));
        let prefs = load_prefs(&ws);
        assert_eq!(prefs.theme, Some("agentos-dark".into()));
    }
}
