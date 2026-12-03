//! Shared application layer used by the CLI and the desktop app.

pub mod secrets;
pub mod service;
pub mod share;

use anyhow::{Context, Result};
use djcast_core::Config;
use djcast_nowplaying::NowPlayingConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The whole `djcast.toml`: streaming settings plus `[nowplaying]` and server profiles.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(flatten)]
    pub stream: Config,
    pub nowplaying: NowPlayingConfig,
    /// Name of the profile copied into `[server]` / `[encoder]` when going live.
    pub active_profile: String,
    pub profiles: Vec<ServerProfile>,
    /// UI language: "auto" (follow the system), or a language code such as "en", "ro".
    pub language: String,
    /// Desktop app behaviour (start-up, window, updates).
    pub app: AppPrefs,
    /// Discord messages and the public listen address.
    pub share: share::ShareConfig,
    /// The file this was loaded from still contains passwords in plain text.
    #[serde(skip)]
    pub plaintext_passwords_on_disk: bool,
}

/// Desktop app preferences (`[app]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPrefs {
    /// When started with the system (autostart), stay hidden in the tray.
    pub start_minimized: bool,
    /// The window's close button hides the app to the tray instead of quitting.
    /// (While live it always hides, so a stream is never cut by accident.)
    pub close_to_tray: bool,
    /// Go live automatically when the app starts (24/7 stations).
    pub auto_live: bool,
    /// Check for updates when the app starts.
    pub check_updates: bool,
    /// Colour theme: "system" (follows Windows), "light" or "dark".
    pub theme: String,
}

impl Default for AppPrefs {
    fn default() -> Self {
        Self { start_minimized: true, close_to_tray: false, auto_live: false, check_updates: true, theme: "system".into() }
    }
}

/// A saved server destination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerProfile {
    pub name: String,
    pub server: djcast_core::config::ServerConfig,
    /// Stream format: MP3, AAC or Opus.
    pub codec: djcast_core::config::Codec,
    pub bitrate: u32,
    /// Stream to this server when going live (several profiles can be live at once).
    pub live: bool,
}

impl Default for ServerProfile {
    fn default() -> Self {
        Self { name: "Default".into(), server: Default::default(), codec: Default::default(), bitrate: 192, live: false }
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {} (create one with `djcast init`)", path.display()))?;
        let mut cfg: Self = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.plaintext_passwords_on_disk = !cfg.stream.server.password.is_empty()
            || cfg.profiles.iter().any(|p| !p.server.password.is_empty());
        cfg.plaintext_passwords_on_disk |= !cfg.share.discord_webhook.is_empty();
        if cfg.share.discord_webhook.is_empty()
            && let Some(w) = secrets::get_named(secrets::DISCORD_WEBHOOK)
        {
            cfg.share.discord_webhook = w;
        }
        // Passwords not in the file come from the OS credential store.
        for p in &mut cfg.profiles {
            if p.server.password.is_empty()
                && let Some(pw) = secrets::get(&p.name)
            {
                p.server.password = pw;
            }
        }
        cfg.normalize();
        Ok(cfg)
    }

    /// Remove stored passwords of profiles that no longer exist (deleted or renamed).
    pub fn forget_removed_profiles(old: &AppConfig, new: &AppConfig) {
        for p in &old.profiles {
            if !new.profiles.iter().any(|n| n.name == p.name) {
                secrets::delete(&p.name);
            }
        }
    }

    /// Make sure there is at least one profile and the active one exists, then copy the
    /// active profile into the streaming settings. Older configs without profiles get a
    /// "Default" profile made from their `[server]` section.
    pub fn normalize(&mut self) {
        if self.profiles.is_empty() {
            self.profiles.push(ServerProfile {
                name: "Default".into(),
                server: self.stream.server.clone(),
                codec: self.stream.encoder.codec,
                bitrate: self.stream.encoder.bitrate,
                live: true,
            });
        }
        if !self.profiles.iter().any(|p| p.name == self.active_profile) {
            self.active_profile = self.profiles[0].name.clone();
        }
        let p = self.profiles.iter().find(|p| p.name == self.active_profile).unwrap();
        self.stream.server = p.server.clone();
        self.stream.encoder.codec = p.codec;
        self.stream.encoder.bitrate = p.bitrate;
    }

    /// The stream settings to capture with. "One program" with no name takes the DJ program
    /// the titles come from when it runs, so sound and titles match; otherwise it stays empty,
    /// which captures the first DJ program that runs (rekordbox before Serato DJ, as the
    /// automatic now-playing source does).
    pub fn capture_stream(&self) -> Config {
        use djcast_nowplaying::{SourceKind, procs};
        let mut stream = self.stream.clone();
        let audio = &mut stream.audio;
        if audio.mode == djcast_core::config::CaptureMode::Process && audio.device.trim().is_empty() {
            let program = match self.nowplaying.source {
                SourceKind::RekordboxLive => Some("rekordbox"),
                SourceKind::Serato => Some("Serato DJ"),
                SourceKind::Djay => Some(djcast_nowplaying::auto::DjApp::Djay.program()),
                _ => None,
            };
            if let Some(p) = program.filter(|p| procs::program_running(&procs::running(), p)) {
                audio.device = p.into();
            }
        }
        stream
    }

    /// The servers to stream to: every profile marked live, or the active profile if
    /// none is marked. The active profile comes first (it is the one recorded).
    pub fn live_outputs(&self) -> Vec<djcast_core::Output> {
        let mut live: Vec<&ServerProfile> = self.profiles.iter().filter(|p| p.live).collect();
        if live.is_empty() {
            live = self.profiles.iter().filter(|p| p.name == self.active_profile).collect();
        }
        live.sort_by_key(|p| p.name != self.active_profile);
        live.into_iter()
            .map(|p| djcast_core::Output {
                name: p.name.clone(),
                server: p.server.clone(),
                codec: p.codec,
                bitrate: p.bitrate,
            })
            .collect()
    }

    /// Load, or return defaults when the file does not exist yet.
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            let mut cfg = Self::default();
            cfg.normalize();
            Ok(cfg)
        }
    }

    /// Write the config. Where available, passwords go to the OS credential store and
    /// are left out of the file; if storing one fails it stays in the file (with a warning).
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = self.clone();
        if secrets::available() {
            for p in &mut out.profiles {
                if p.server.password.is_empty() {
                    secrets::delete(&p.name);
                    continue;
                }
                match secrets::set(&p.name, &p.server.password) {
                    Ok(()) => p.server.password.clear(),
                    Err(e) => log::warn!(
                        "could not store the password of \"{}\" in the credential store ({e}); keeping it in the config file",
                        p.name
                    ),
                }
            }
            let hook = out.share.discord_webhook.trim().to_string();
            if hook.is_empty() {
                secrets::delete_named(secrets::DISCORD_WEBHOOK);
            } else {
                match secrets::set_named(secrets::DISCORD_WEBHOOK, &hook) {
                    Ok(()) => out.share.discord_webhook.clear(),
                    Err(e) => log::warn!("could not store the Discord webhook in the credential store ({e})"),
                }
            }
            // `[server]` mirrors the active profile.
            if let Some(active) = out.profiles.iter().find(|p| p.name == out.active_profile) {
                out.stream.server.password = active.server.password.clone();
            }
        }
        std::fs::write(path, toml::to_string_pretty(&out)?).with_context(|| format!("writing {}", path.display()))
    }
}

/// Per-user config location: `%APPDATA%\djcast\djcast.toml` (Windows),
/// `~/Library/Application Support/djcast/djcast.toml` (macOS).
/// `DJCAST_CONFIG` overrides it.
pub fn user_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("DJCAST_CONFIG") {
        return PathBuf::from(p);
    }
    dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("djcast").join("djcast.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_config_gets_default_profile_and_profiles_round_trip() {
        let old = "[server]\nhost = \"radio.example\"\nport = 9000\n[encoder]\nbitrate = 256\n";
        let mut cfg: AppConfig = toml::from_str(old).unwrap();
        cfg.normalize();
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles[0].server.host, "radio.example");
        assert_eq!(cfg.profiles[0].bitrate, 256);

        cfg.profiles.push(ServerProfile { name: "Backup".into(), bitrate: 128, ..Default::default() });
        // Only the migrated profile is live; the new one is not.
        assert_eq!(cfg.live_outputs().iter().map(|o| o.name.as_str()).collect::<Vec<_>>(), ["Default"]);
        cfg.profiles[1].live = true;
        let names: Vec<_> = cfg.live_outputs().into_iter().map(|o| o.name).collect();
        assert_eq!(names, ["Default", "Backup"]);
        cfg.active_profile = "Backup".into();
        cfg.normalize();
        assert_eq!(cfg.stream.server.host, "localhost");
        assert_eq!(cfg.stream.encoder.bitrate, 128);

        let back: AppConfig = toml::from_str(&toml::to_string_pretty(&cfg).unwrap()).unwrap();
        assert_eq!(back.profiles, cfg.profiles);
        assert_eq!(back.active_profile, "Backup");
    }
}
