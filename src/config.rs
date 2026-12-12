// SPDX-License-Identifier: GPL-3.0-only
//! Minimal, fully-customisable configuration (TOML).
//!
//! Everything is optional: every field has a sane default so an empty or
//! missing config file still boots a usable terminal.

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub shell: String,
    /// Font files, first entry wins, later entries are fallbacks
    /// (put your Nerd Font second so icons resolve).
    pub fonts: Vec<String>,
    pub font_size: f32,
    pub background_image: String,
    /// RGB hex, e.g. 0x14161a
    pub background_color: u32,
    /// Default pane opacity 0..=255 (255 = opaque).
    pub opacity: u8,
    /// Gap between panes, in font cells.
    pub gap: u32,
    pub master_count: u32,
    /// Commands executed detached after the screen is up.
    pub autostart: Vec<String>,
    pub binds: Vec<Bind>,
    pub rules: Vec<Rule>,
    /// Popup width/height as fraction of the monitor.
    pub popup_size: f32,
    /// Pane border width in pixels. Unset/None = 1; 0 = no borders.
    pub border_width: Option<u32>,
    /// Border colour of unfocused panes, 0xRRGGBB.
    pub border_color: u32,
    /// Border colour of the focused pane, 0xRRGGBB.
    pub border_focused_color: u32,
    /// Workspaces per monitor (like i3/sway). Default 9.
    pub workspaces: u32,
    /// "auto" (default) = try GPU (EGL/GLES2, then GLX) and fall back to CPU,
    /// "on" = GPU only (exit if unavailable), "off" = CPU only.
    pub gpu: String,
    /// Frame rate cap for redraws. Default 60.
    pub max_fps: u32,
    /// CPU raster worker threads; 0 = use all cores (rayon default).
    pub render_threads: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Bind {
    /// e.g. "Ctrl+Alt+T", "Alt+Return", "Super+Q"
    pub key: String,
    /// spawn | kill | focus_left | focus_right | focus_up | focus_down |
    /// popup | toggle_transparency | quit |
    /// focus_monitor | send_to_monitor | focus_workspace | send_to_workspace
    /// (command: next/prev or a 1-based number for monitor/workspace actions)
    pub action: String,
    /// Command for spawn/popup (split on whitespace, no shell parsing).
    pub command: String,
}

impl Default for Bind {
    fn default() -> Self {
        Self {
            key: String::new(),
            action: String::new(),
            command: String::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Rule {
    /// Substring matched against the command basename (or title).
    #[serde(rename = "match")]
    pub r#match: String,
    pub opacity: Option<u8>,
    pub floating: bool,
    pub monitor: u32,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            r#match: String::new(),
            opacity: None,
            floating: false,
            monitor: 0,
        }
    }
}

impl Config {
    pub fn load(path: Option<&str>) -> Config {
        let candidates: Vec<String> = match path {
            Some(p) => vec![p.to_string()],
            None => {
                let mut v = Vec::new();
                if let Ok(x) = std::env::var("LFT_CONFIG") {
                    v.push(x);
                }
                if let Ok(home) = std::env::var("HOME") {
                    v.push(format!("{home}/.config/lft/lft.toml"));
                    v.push(format!("{home}/.lft.toml"));
                }
                v.push("/etc/lft/lft.toml".to_string());
                v
            }
        };
        for c in &candidates {
            if let Ok(text) = std::fs::read_to_string(c) {
                match toml::from_str::<Config>(&text) {
                    Ok(cfg) => return cfg,
                    Err(e) => eprintln!("lft: bad config {c}: {e}"),
                }
            }
        }
        Config::default()
    }

    pub fn shell_or_default(&self) -> String {
        if self.shell.is_empty() {
            "/bin/bash".into()
        } else {
            self.shell.clone()
        }
    }

    pub fn font_size_px(&self) -> f32 {
        // font_size is in points; scale to pixels like fontconfig does.
        if self.font_size > 0.0 {
            self.font_size * 96.0 / 72.0
        } else {
            14.0 * 96.0 / 72.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rule_parse() {
        let t = std::fs::read_to_string("/home/z/tools/test1.toml").unwrap();
        let c: Config = toml::from_str(&t).unwrap();
        eprintln!("RULES: {:?}", c.rules);
        assert!(!c.rules.is_empty());
    }
}
