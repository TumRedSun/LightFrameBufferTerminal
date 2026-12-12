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
    /// TOML: [[rule]] (window rules by command basename / title).
    #[serde(rename = "rule")]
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
    /// Directory for screenshots (bind action "screenshot"). Default ~/Pictures.
    pub screenshot_dir: String,
    /// Border block: width + colours (same as the flat border_* keys).
    pub border: Option<BorderCfg>,
    /// Screencast server (screenshots/streaming for a future TUI discord client).
    pub stream: Option<StreamSection>,
    /// Minimal xdg-desktop-portal replacement: programs ask the socket for a
    /// screenshot/screencast, lft shows a chooser popup (monitor or window),
    /// only the picked source is handed over.  Audio always rides along.
    pub portal: Option<PortalSection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct BorderCfg {
    /// Pane border width in pixels.
    pub width: Option<u32>,
    /// Border colour of unfocused panes, 0xRRGGBB.
    pub color: Option<u32>,
    /// Border colour of the focused pane, 0xRRGGBB.
    pub active: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct StreamSection {
    /// TCP port for the screencast server. 0 = disabled (default).
    pub port: u16,
    /// Bind address. Default 127.0.0.1.
    pub listen: String,
    /// JPEG frame rate cap. Default 30.
    pub fps: u32,
    /// JPEG quality 10..100. Default 80.
    pub jpeg_quality: u32,
    /// Stream raw PCM audio alongside video.
    pub audio: bool,
    /// Command whose stdout is raw PCM s16le 48kHz stereo
    /// (e.g. "pw-record --format=s16le --rate=48000 --channels=2 -").
    pub audio_cmd: String,
    /// Start the server at launch; otherwise use the toggle_stream bind.
    pub autostart: bool,
}

/// [portal] section. Present-but-empty means enabled with defaults.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PortalSection {
    /// Serve the portal socket. Default true.
    pub enabled: bool,
    /// Socket path override. Default $XDG_RUNTIME_DIR/lft-portal.sock.
    pub socket: String,
    /// Stream audio alongside every screencast. Default true.
    pub audio: bool,
    /// JPEG frame rate cap for screencasts. Default 30.
    pub fps: u32,
}

impl Default for PortalSection {
    fn default() -> Self {
        Self {
            enabled: true,
            socket: String::new(),
            audio: true,
            fps: 30,
        }
    }
}

impl PortalSection {
    pub fn fps_eff(&self) -> u32 {
        if self.fps == 0 { 30 } else { self.fps.min(60) }
    }
}

impl StreamSection {
    pub fn listen_addr(&self) -> String {
        let host = if self.listen.is_empty() { "127.0.0.1" } else { &self.listen };
        format!("{}:{}", host, self.port)
    }
    pub fn fps_eff(&self) -> u32 {
        if self.fps == 0 { 30 } else { self.fps.min(60) }
    }
    pub fn quality_eff(&self) -> u32 {
        if self.jpeg_quality == 0 { 80 } else { self.jpeg_quality.clamp(10, 100) }
    }
    pub fn audio_cmd_eff(&self) -> String {
        if self.audio_cmd.is_empty() {
            "pw-record --format=s16le --rate=48000 --channels=2 -".into()
        } else {
            self.audio_cmd.clone()
        }
    }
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
    /// Effective border settings: [border] overrides the flat border_* keys.
    /// Returns (width, unfocused color, focused color).
    pub fn border_resolution(&self) -> (usize, u32, u32) {
        let b = self.border.clone().unwrap_or_default();
        let width = b.width.or(self.border_width).unwrap_or(1);
        let color = b
            .color
            .filter(|&c| c != 0)
            .unwrap_or(if self.border_color != 0 { self.border_color } else { 0x39435c });
        let active = b
            .active
            .filter(|&c| c != 0)
            .unwrap_or(if self.border_focused_color != 0 { self.border_focused_color } else { 0x7aa2f7 });
        (width as usize, color, active)
    }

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
        let t = r#"
[[rule]]
match = "htop"
opacity = 200
monitor = 1
"#;
        let c: Config = toml::from_str(t).unwrap();
        assert!(!c.rules.is_empty());
    }

    #[test]
    fn border_table_overrides_flat_keys() {
        let t = r#"
border_width = 1
border_color = 0x111111
border_focused_color = 0x222222
[border]
width = 4
color = 0x00ff00
active = 0xff0000
"#;
        let c: Config = toml::from_str(t).unwrap();
        let (w, col, act) = c.border_resolution();
        assert_eq!(w, 4);
        assert_eq!(col, 0x00ff00);
        assert_eq!(act, 0xff0000);
    }

    #[test]
    fn border_flat_keys_still_work() {
        let t = r#"
border_width = 7
border_color = 0x111111
border_focused_color = 0x222222
"#;
        let c: Config = toml::from_str(t).unwrap();
        let (w, col, act) = c.border_resolution();
        assert_eq!(w, 7);
        assert_eq!(col, 0x111111);
        assert_eq!(act, 0x222222);
    }

    #[test]
    fn border_defaults() {
        let c: Config = toml::from_str("# nothing").unwrap();
        let (w, col, act) = c.border_resolution();
        assert_eq!(w, 1);
        assert_eq!(col, 0x39435c);
        assert_eq!(act, 0x7aa2f7);
    }

    #[test]
    fn portal_defaults() {
        let c: Config = toml::from_str("# nothing").unwrap();
        let p = c.portal.clone().unwrap_or_default();
        assert!(p.enabled);
        assert!(p.audio);
        assert_eq!(p.fps_eff(), 30);
        let t = r#"
[portal]
enabled = false
socket = '/tmp/x.sock'
"#;
        let c: Config = toml::from_str(t).unwrap();
        let p = c.portal.unwrap();
        assert!(!p.enabled);
        assert_eq!(p.socket, "/tmp/x.sock");
    }

    #[test]
    fn stream_defaults() {
        let t = r#"
[stream]
port = 29500
autostart = true
"#;
        let c: Config = toml::from_str(t).unwrap();
        let s = c.stream.clone().unwrap();
        assert_eq!(s.listen_addr(), "127.0.0.1:29500");
        assert_eq!(s.fps_eff(), 30);
        assert_eq!(s.quality_eff(), 80);
        assert!(s.audio_cmd_eff().contains("pw-record"));
    }
}
