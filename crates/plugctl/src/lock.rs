//! A per-plug lock, so two jobs on one machine cannot switch the same plug at once.
//!
//! Each plug has a lock file named after its MAC, and each power strip outlet one named after
//! the MAC and the outlet's number, so jobs on different outlets of a strip do not wait on
//! each other. The lock is the operating system's file
//! lock (`LockFileEx` on Windows, `flock` on Unix), which is released when the process ends
//! however it ends, so a crashed job never leaves a plug locked. A second file beside it says
//! who holds the lock: on Windows a locked file cannot be read by anyone else.
//!
//! A `plugctl lock <plug> -- <command>` holds the lock while its command runs, and lists the
//! plug's [`PlugId`] in [`HELD_ENV`] so that the plugctl calls inside the command know it is theirs.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{Error, PlugId, Result};

/// Lists the plugs (comma-separated [`PlugId`]s: a MAC, with `#N` for a strip outlet) that an enclosing `plugctl lock` holds for this process.
pub const HELD_ENV: &str = "PLUGCTL_HELD_LOCKS";

/// How often a waiting lock is retried.
const POLL: Duration = Duration::from_millis(250);

/// Where plug locks are kept, and who takes them.
#[derive(Clone, Debug)]
pub struct Locks {
    dir: PathBuf,
    holder: String,
}

impl Locks {
    /// Locks kept in `dir`, taken in the name of `holder`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, holder: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            holder: holder.into(),
        }
    }

    /// `PLUGCTL_LOCK_DIR` when set, else `plugctl/locks` in the user's local data directory.
    #[must_use]
    pub fn default_dir() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("PLUGCTL_LOCK_DIR") {
            return Some(PathBuf::from(p));
        }
        dirs::data_local_dir().map(|d| d.join("plugctl").join("locks"))
    }

    /// `PLUGCTL_HOLDER` when set, else this process: `pid 1234 on host`.
    #[must_use]
    pub fn default_holder() -> String {
        std::env::var("PLUGCTL_HOLDER")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or_else(|| format!("pid {} on {}", std::process::id(), hostname()))
    }

    /// The directory the lock files are in.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether an enclosing `plugctl lock` already holds `id` for this process.
    #[must_use]
    pub fn held_by_parent(id: PlugId) -> bool {
        std::env::var(HELD_ENV).is_ok_and(|v| lists(&v, id))
    }

    /// Takes `id`'s lock, waiting up to `wait` for another holder to let go. `name` is only for
    /// the error message.
    ///
    /// # Errors
    ///
    /// [`Error::Locked`] when it is still held after `wait`, or [`Error::Config`] when the lock
    /// file cannot be created.
    pub async fn acquire(&self, id: PlugId, name: &str, wait: Duration) -> Result<PlugLock> {
        let fail = |e: &dyn std::fmt::Display| Error::Config {
            path: self.dir.display().to_string(),
            message: format!("plug lock: {e}"),
        };
        std::fs::create_dir_all(&self.dir).map_err(|e| fail(&e))?;
        // ':' is not allowed in Windows file names.
        let mut stem = id.mac.to_string().replace(':', "-");
        if let Some(n) = id.outlet {
            stem = format!("{stem}-outlet{n}");
        }
        let path = self.dir.join(format!("{stem}.lock"));
        let holder_path = self.dir.join(format!("{stem}.holder"));
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| fail(&e))?;
        let deadline = Instant::now() + wait;
        let mut waited = false;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    if !waited {
                        tracing::warn!(plug = name, holder = %read_holder(&holder_path), "waiting for the lock");
                        waited = true;
                    }
                    tokio::time::sleep(POLL).await;
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(Error::Locked {
                        name: name.to_owned(),
                        holder: read_holder(&holder_path),
                    });
                }
                Err(TryLockError::Error(e)) => return Err(fail(&e)),
            }
        }
        let since = humantime::format_rfc3339_seconds(std::time::SystemTime::now());
        // Only for the message another job sees; the lock itself is already held.
        if let Err(e) = std::fs::write(&holder_path, format!("{} since {since}", self.holder)) {
            tracing::warn!(plug = name, "lock holder file: {e}");
        }
        Ok(PlugLock {
            _file: file,
            holder_path,
            waited,
        })
    }
}

/// A held plug lock. Dropping it lets go, like disposing a lock object in .NET.
#[derive(Debug)]
pub struct PlugLock {
    _file: File,
    holder_path: PathBuf,
    waited: bool,
}

impl PlugLock {
    /// Whether another holder had it first, so the plug may have changed meanwhile.
    #[must_use]
    pub fn waited(&self) -> bool {
        self.waited
    }
}

impl Drop for PlugLock {
    fn drop(&mut self) {
        // Removed before the file closes, while the lock is still ours. A crash leaves it
        // behind; the next holder overwrites it.
        let _ = std::fs::remove_file(&self.holder_path);
    }
}

fn lists(held: &str, id: PlugId) -> bool {
    held.split(',')
        .any(|m| m.trim().parse::<PlugId>().is_ok_and(|m| m == id))
}

fn read_holder(path: &Path) -> String {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "another plugctl".into())
}

fn hostname() -> String {
    ["COMPUTERNAME", "HOSTNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this host".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("plugctl-locks-{tag}-{}", std::process::id()))
    }

    #[tokio::test]
    async fn a_second_holder_is_refused_with_the_first_ones_name() {
        let d = dir("refuse");
        let mac: PlugId = "00:00:5E:00:53:01".parse().unwrap();
        let first = Locks::new(&d, "job-a")
            .acquire(mac, "bench", Duration::ZERO)
            .await
            .unwrap();
        let err = Locks::new(&d, "job-b")
            .acquire(mac, "bench", Duration::from_millis(300))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("bench") && msg.contains("job-a since"),
            "{msg}"
        );

        // Another plug is not affected, nor an outlet of a strip with that MAC.
        for other in ["00:00:5E:00:53:02", "00:00:5E:00:53:01#2"] {
            Locks::new(&d, "job-b")
                .acquire(other.parse().unwrap(), "other", Duration::ZERO)
                .await
                .unwrap();
        }

        drop(first);
        let second = Locks::new(&d, "job-b")
            .acquire(mac, "bench", Duration::ZERO)
            .await
            .unwrap();
        assert!(!second.waited());
        drop(second);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn a_waiting_holder_gets_it_when_released() {
        let d = dir("wait");
        let mac: PlugId = "00:00:5E:00:53:01".parse().unwrap();
        let first = Locks::new(&d, "job-a")
            .acquire(mac, "bench", Duration::ZERO)
            .await
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(first);
        });
        let second = Locks::new(&d, "job-b")
            .acquire(mac, "bench", Duration::from_secs(10))
            .await
            .unwrap();
        assert!(second.waited());
        release.await.unwrap();
        drop(second);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn reads_held_plugs() {
        let mac: PlugId = "00:00:5E:00:53:01".parse().unwrap();
        assert!(lists("00:00:5E:00:53:09, 00-00-5e-00-53-01", mac));
        assert!(!lists("00:00:5E:00:53:09", mac));
        assert!(!lists("", mac));
        assert!(!lists("00:00:5E:00:53:01#1", mac));
        let outlet: PlugId = "00:00:5E:00:53:01#1".parse().unwrap();
        assert!(lists("00:00:5E:00:53:09, 00-00-5e-00-53-01#1", outlet));
        assert!(!lists("00:00:5E:00:53:01", outlet));
    }
}
