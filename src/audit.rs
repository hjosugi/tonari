//! Audit metadata only. This module never receives an input message.
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use serde::Serialize;

const FILE_LIMIT: u64 = 10 * 1024 * 1024;

#[derive(Clone, Serialize)]
pub struct Session {
    pub session_id: String,
    pub client_id: String,
    pub fingerprint: String,
    pub source: IpAddr,
    pub width: u32,
    pub height: u32,
    pub refresh: f64,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Connect,
    MonitorCreate,
    MonitorRemove,
    MirrorStart,
    MirrorStop,
    SleepInhibited,
    SleepInhibitFailed,
    SleepReleased,
    Disconnect,
}

#[derive(Serialize)]
struct Record<'a> {
    event: Event,
    timestamp_ms: u64,
    #[serde(flatten)]
    session: &'a Session,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_count: Option<u64>,
}

impl Record<'_> {
    fn journal(&self) -> String {
        let mut out =
            String::from("SYSLOG_IDENTIFIER=tonari\nPRIORITY=6\nMESSAGE=tonari session audit\n");
        let fields = serde_json::to_value(self).expect("audit metadata");
        for (key, value) in fields.as_object().unwrap() {
            let value = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            // The journal native protocol separates fields with a newline.
            let value = value.replace(['\n', '\r', '\0'], "_");
            out.push_str(&format!("TONARI_{}={value}\n", key.to_ascii_uppercase()));
        }
        out
    }
}

pub struct Audit {
    file: Option<PathBuf>,
}

impl Audit {
    pub fn new(setting: Option<&str>) -> Result<Self> {
        let file = match setting.unwrap_or("journal") {
            "journal" => None,
            "file" => {
                let dir = crate::config::state_dir();
                fs::create_dir_all(&dir)?;
                let path = dir.join("audit.jsonl");
                private_file(&path)?;
                Some(path)
            }
            _ => anyhow::bail!("[server] audit must be journal or file"),
        };
        Ok(Self { file })
    }

    pub fn record(&self, session: &Session, event: Event, count: Option<u64>) {
        let record = Record {
            event,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            session,
            input_count: count,
        };
        let mut line = serde_json::to_vec(&record).expect("audit metadata");
        line.push(b'\n');
        if let Err(e) = UnixDatagram::unbound().and_then(|sock| {
            sock.set_nonblocking(true)?;
            sock.send_to(record.journal().as_bytes(), "/run/systemd/journal/socket")
        }) {
            log::warn!(
                "journal unavailable ({e}): {}",
                String::from_utf8_lossy(&line).trim_end()
            );
        }
        if let Some(path) = &self.file
            && let Err(e) = append(path, &line, FILE_LIMIT)
        {
            log::error!("audit file {}: {e}", path.display());
        }
    }
}

fn private_file(path: &Path) -> Result<fs::File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o077 == 0,
        "expected private audit file (chmod 600 {})",
        path.display()
    );
    Ok(file)
}

fn append(path: &Path, line: &[u8], limit: u64) -> Result<()> {
    let mut file = private_file(path)?;
    if file.metadata()?.len().saturating_add(line.len() as u64) > limit {
        fs::rename(path, path.with_extension("jsonl.1"))?;
        file = private_file(path)?;
    }
    file.write_all(line)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_only() {
        let session = Session {
            session_id: "abc".into(),
            client_id: "test\nFORGED=yes".into(),
            fingerprint: "def".into(),
            source: "127.0.0.1".parse().unwrap(),
            width: 1280,
            height: 720,
            refresh: 60.0,
        };
        let record = Record {
            event: Event::Disconnect,
            session: &session,
            timestamp_ms: 10,
            input_count: Some(13),
        };
        let journal = record.journal();
        assert!(journal.contains("TONARI_INPUT_COUNT=13\n"));
        assert!(!journal.contains("\nFORGED="));
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::json!({
                "session_id": "abc", "client_id": "test\nFORGED=yes", "fingerprint": "def",
                "source": "127.0.0.1", "width": 1280, "height": 720, "refresh": 60.0,
                "event": "disconnect", "timestamp_ms": 10, "input_count": 13
            })
        );
    }

    #[test]
    fn private_rotation() -> Result<()> {
        let dir = std::env::temp_dir().join(crate::net::random_hex(16)?);
        fs::create_dir(&dir)?;
        let path = dir.join("audit.jsonl");
        let old = dir.join("audit.jsonl.1");
        append(&path, b"111\n", 4)?;
        append(&path, b"222\n", 4)?;
        assert_eq!(fs::read(&path)?, b"222\n");
        assert_eq!(fs::read(&old)?, b"111\n");
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(append(&path, b"no", 8).is_err());
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink(&old, &path)?;
        assert!(append(&path, b"no", 8).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
