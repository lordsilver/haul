//! Files in the data directory: the queue, what Haul learned about hosts, and
//! the lock that keeps a second instance from loading and rewriting the same
//! queue.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Path, PathBuf},
};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{engine::StartError, item::Item};

pub(crate) const QUEUE: &str = "queue.json";
pub(crate) const HOSTS: &str = "hosts.json";
/// The queue as it was at the last start that read it whole.
pub(crate) const QUEUE_BACKUP: &str = "queue.bak.json";
/// Present while downloads are paused, so a restart keeps them paused.
const PAUSED: &str = "paused";
const LOCK: &str = "haul.lock";

pub(crate) fn load_paused(dir: &Path) -> bool {
    dir.join(PAUSED).exists()
}

pub(crate) fn save_paused(dir: &Path, paused: bool) -> io::Result<()> {
    let path = dir.join(PAUSED);
    if paused {
        std::fs::write(path, b"")
    } else {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Holds the data directory for this process until the file is dropped.
pub(crate) fn lock(dir: &Path) -> Result<File, StartError> {
    let path = dir.join(LOCK);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|source| StartError::Io {
            path: path.clone(),
            source,
        })?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(StartError::Locked(dir.to_path_buf())),
        Err(TryLockError::Error(source)) => Err(StartError::Io { path, source }),
    }
}

fn read<T: DeserializeOwned + Default>(path: PathBuf) -> Result<T, StartError> {
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| StartError::Corrupt {
            path,
            message: e.to_string(),
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(source) => Err(StartError::Io { path, source }),
    }
}

/// The queue, and a copy of it as it was read ([`QUEUE_BACKUP`]): a queue
/// damaged later then has a way back that is not an empty one.
pub(crate) fn load_queue(dir: &Path) -> Result<IndexMap<String, Item>, StartError> {
    let queue = read(dir.join(QUEUE))?;
    if dir.join(QUEUE).exists()
        && let Err(e) = std::fs::copy(dir.join(QUEUE), dir.join(QUEUE_BACKUP))
    {
        tracing::warn!("keeping a copy of the queue: {e}");
    }
    Ok(queue)
}

/// What Haul learned about a host, kept across restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SavedHost {
    /// Smoothed bytes per second of one stream.
    pub speed: u64,
    /// When `speed` was last measured, in seconds since 1970.
    pub measured: u64,
    pub ok: u32,
    pub fails: u32,
    pub bytes: u64,
    /// What it gives when it isn't limiting the address, in bytes per second.
    pub normal: u64,
    /// When a redial was found not to help with it, in seconds since 1970; 0
    /// when none was.
    pub redial_useless_at: u64,
}

/// The hosts file is only a head start, so a damaged one is set aside.
pub(crate) fn load_hosts(dir: &Path) -> BTreeMap<String, SavedHost> {
    read(dir.join(HOSTS)).unwrap_or_else(|e| {
        tracing::warn!("starting without the saved host speeds: {e}");
        BTreeMap::new()
    })
}

/// Replaces `path` through a temporary file, synced before the rename, so a
/// crash leaves the old file or the new one, never half of one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_mode(path, bytes, false)
}

/// As [`write_atomic`], creating the file with `0600` permissions on Unix for
/// files that hold credentials or tokens.
pub(crate) fn write_atomic_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_mode(path, bytes, true)
}

fn write_atomic_mode(path: &Path, bytes: &[u8], private: bool) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut f = opts.open(&tmp)?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)
}
