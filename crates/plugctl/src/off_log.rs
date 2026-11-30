//! When plugctl last switched each plug off, so a later `on` can honour `min_off`.
//!
//! The plugs cannot say this themselves: Kasa reports how long the relay has been on, and 0
//! while it is off. So the time is recorded here, keyed by MAC (and outlet, on a power strip), in a small JSON
//! file. A plug
//! switched off some other way (the app, the button) has no record and is not waited on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{Error, PlugId, Result};

/// A file of [`PlugId`] to the Unix time (milliseconds) it was last switched off by plugctl.
#[derive(Clone, Debug)]
pub struct OffLog {
    path: PathBuf,
}

impl OffLog {
    /// A log kept in `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// `PLUGCTL_OFF_LOG` when set, else `plugctl/off-times.json` in the user's local data
    /// directory (`%LOCALAPPDATA%` on Windows, `~/.local/share` on Linux).
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("PLUGCTL_OFF_LOG") {
            return Some(PathBuf::from(p));
        }
        dirs::data_local_dir().map(|d| d.join("plugctl").join("off-times.json"))
    }

    /// The file this log is kept in.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> BTreeMap<String, u64> {
        // An unreadable or corrupt log only means no waiting; it must never block switching on.
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn write(&self, entries: &BTreeMap<String, u64>) -> Result<()> {
        let fail = |e: &dyn std::fmt::Display| Error::Config {
            path: self.path.display().to_string(),
            message: e.to_string(),
        };
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| fail(&e))?;
        }
        let json = serde_json::to_string_pretty(entries).map_err(|e| fail(&e))?;
        std::fs::write(&self.path, json).map_err(|e| fail(&e))
    }

    /// Records that `id` was switched off now.
    ///
    /// # Errors
    ///
    /// When the file cannot be written.
    pub fn record_off(&self, id: PlugId) -> Result<()> {
        let mut entries = self.read();
        entries.insert(id.to_string(), unix_now());
        self.write(&entries)
    }

    /// Forgets `id`'s off time, once it is back on.
    ///
    /// # Errors
    ///
    /// When the file cannot be written.
    pub fn clear(&self, id: PlugId) -> Result<()> {
        let mut entries = self.read();
        if entries.remove(&id.to_string()).is_some() {
            self.write(&entries)?;
        }
        Ok(())
    }

    /// How long ago plugctl switched `id` off, if it has a record. A record from the future
    /// (the clock went back) counts as just now, so the full minimum is waited.
    #[must_use]
    pub fn off_for(&self, id: PlugId) -> Option<Duration> {
        let at = *self.read().get(&id.to_string())?;
        Some(Duration::from_millis(unix_now().saturating_sub(at)))
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_clears() {
        let path =
            std::env::temp_dir().join(format!("plugctl-off-log-{}.json", std::process::id()));
        let log = OffLog::new(&path);
        let mac: PlugId = "00:00:5E:00:53:01".parse().unwrap();
        assert_eq!(log.off_for(mac), None);
        log.record_off(mac).unwrap();
        assert!(log.off_for(mac).unwrap() < Duration::from_secs(5));
        // An outlet of a strip with that MAC has a record of its own.
        let outlet: PlugId = "00:00:5E:00:53:01#2".parse().unwrap();
        assert_eq!(log.off_for(outlet), None);
        log.clear(mac).unwrap();
        assert_eq!(log.off_for(mac), None);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_corrupt_file_means_no_record() {
        let path =
            std::env::temp_dir().join(format!("plugctl-off-bad-{}.json", std::process::id()));
        std::fs::write(&path, "not json").unwrap();
        let mac: PlugId = "00:00:5E:00:53:01".parse().unwrap();
        assert_eq!(OffLog::new(&path).off_for(mac), None);
        std::fs::remove_file(path).unwrap();
    }
}
