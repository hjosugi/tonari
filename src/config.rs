//! A small INI-style config file and the per-client id.
//!
//! `~/.config/tonari/config`:
//!
//! ```ini
//! [client]
//! host = my-desktop
//!
//! [server]
//! allow = 192.168.1.0/24
//! bitrate = 30000
//! ```
//!
//! Command line flags win over the file.

use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Default, Debug)]
pub struct Config {
    values: HashMap<(String, String), String>,
}

impl Config {
    pub fn path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".config"));
        base.join("tonari").join("config")
    }

    pub fn load() -> anyhow::Result<Config> {
        match std::fs::read_to_string(Self::path()) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn parse(text: &str) -> Config {
        let mut values = HashMap::new();
        let mut section = String::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
                section = name.trim().to_string();
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim().trim_matches('"').to_string();
                values.insert((section.clone(), k.trim().to_string()), v);
            }
        }
        Config { values }
    }

    // View preferences never override the server, pairing, or TLS policy.
    pub fn with_view(mut self, host: &str, port: u16) -> anyhow::Result<Self> {
        match std::fs::read_to_string(view_path(host, port)) {
            Ok(text) => self.merge_view(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(self)
    }

    fn merge_view(&mut self, text: &str) {
        for ((section, key), value) in Self::parse(text).values {
            if section == "client"
                && matches!(
                    key.as_str(),
                    "size"
                        | "refresh"
                        | "monitor"
                        | "position"
                        | "relative_to"
                        | "mirror_monitors"
                        | "cursor"
                        | "mirror"
                        | "windowed"
                        | "edge_switch"
                        | "edge_position"
                        | "protect_corners"
                        | "view_only"
                        | "grab_shortcuts"
                        | "local_cursor"
                        | "reconnect"
                        | "clipboard"
                        | "stats"
                        | "repair"
                        | "adaptive_bitrate"
                        | "max_bitrate"
                )
            {
                self.values.insert((section, key), value);
            }
        }
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.values
            .get(&(section.to_string(), key.to_string()))
            .map(String::as_str)
    }

    pub fn get_parsed<T: std::str::FromStr>(
        &self,
        section: &str,
        key: &str,
    ) -> anyhow::Result<Option<T>>
    where
        T::Err: std::fmt::Display,
    {
        match self.get(section, key) {
            None => Ok(None),
            Some(v) => v.parse().map(Some).map_err(|e| {
                anyhow::anyhow!("{}: [{section}] {key} = {v}: {e}", Self::path().display())
            }),
        }
    }

    pub fn get_list(&self, section: &str, key: &str) -> Vec<String> {
        self.get(section, key)
            .map(|v| {
                v.split([',', ' '])
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

pub fn view_path(host: &str, port: u16) -> PathBuf {
    let name = gtk4::glib::uri_escape_string(host, None::<&str>, false);
    state_dir().join(format!("view-{name}-{port}.ini"))
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/state"));
    base.join("tonari")
}

/// Stable id for this client, so a reconnect gets its monitor back.
pub fn client_id() -> anyhow::Result<String> {
    let path = state_dir().join("client-id");
    if let Ok(id) = std::fs::read_to_string(&path) {
        let id = id.trim();
        if !id.is_empty()
            && id.len() <= 58
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Ok(id.to_string());
        }
    }
    let id = crate::net::random_hex(16)?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, &id);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_is_scoped_to_presentation_and_input() {
        assert_eq!(
            view_path("../../test", 1).parent(),
            Some(state_dir().as_path())
        );
        let mut c = Config::parse("[client]\nsize=1280x720\nrefresh=90\n[server]\nclipboard=false");
        c.merge_view("[client]\nrefresh=auto\nmonitor=1\ncursor=local");
        assert_eq!(c.get("client", "refresh"), Some("auto"));
        assert_eq!(c.get("client", "monitor"), Some("1"));
        c.merge_view("[client]\nmirror_monitors=DP-1@0,HDMI-1@1\nrelative_to=DP-1\n[server]\nallow_displays=true");
        assert_eq!(c.get("client", "mirror_monitors"), Some("DP-1@0,HDMI-1@1"));
        assert_eq!(c.get("client", "relative_to"), Some("DP-1"));
        assert_eq!(c.get("server", "allow_displays"), None);
        assert_eq!(c.get("client", "cursor"), Some("local"));
        c.merge_view("[client]\nsize=auto\nreconnect=false\nrepair=false\nadaptive_bitrate=false\nmax_bitrate=8000\nview_only=true\nprotect_corners=false\nhost=other\n[server]\nclipboard=true\n[peers]\nlocalhost=x");
        assert_eq!(c.get("client", "size"), Some("auto"));
        assert_eq!(c.get("client", "reconnect"), Some("false"));
        assert_eq!(c.get("client", "adaptive_bitrate"), Some("false"));
        assert_eq!(c.get("client", "repair"), Some("false"));
        assert_eq!(c.get("client", "max_bitrate"), Some("8000"));
        assert_eq!(c.get("client", "view_only"), Some("true"));
        assert_eq!(c.get("client", "protect_corners"), Some("false"));
        assert_eq!(c.get("server", "clipboard"), Some("false"));
        assert_eq!(c.get("client", "host"), None);
        assert_eq!(c.get("peers", "localhost"), None);
    }

    #[test]
    fn parse() {
        let c = Config::parse(
            "# comment\nhost = top\n[client]\nhost = e14\nport=7300\n\n[server]\nallow = 10.0.0.0/8, 192.168.0.0/16\nbitrate = \"30000\"\n",
        );
        assert_eq!(c.get("", "host"), Some("top"));
        assert_eq!(c.get("client", "host"), Some("e14"));
        assert_eq!(c.get_parsed::<u16>("client", "port").unwrap(), Some(7300));
        assert_eq!(
            c.get_parsed::<u32>("server", "bitrate").unwrap(),
            Some(30000)
        );
        assert_eq!(
            c.get_list("server", "allow"),
            vec!["10.0.0.0/8", "192.168.0.0/16"]
        );
        assert!(c.get_parsed::<u16>("client", "host").is_err());
        assert_eq!(c.get("server", "missing"), None);
    }
}
