//! Self-updating helpers for `rdsh serve` and `rdsh web`: binary change detection,
//! live web-asset hashing, and in-place `exec` restart.

use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::Result;

/// Build identifier emitted by `build.rs`: `<pkg_version>-<git_short_or_dev>-<build_unix_secs>`.
pub const BUILD_ID: &str = env!("RDSH_BUILD_ID");

/// Deterministic content hash of embedded `web/dist` assets emitted by `build.rs`.
pub const ASSET_HASH: &str = env!("RDSH_ASSET_HASH");

const FNV1A_128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV1A_128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
const ASSET_FILES: &[&str] = &["index.html", "app.js", "app.css", "frame.html", "frame.js"];

fn fnv1a_update(mut h: u128, bytes: &[u8]) -> u128 {
    for &b in bytes {
        h ^= u128::from(b);
        h = h.wrapping_mul(FNV1A_128_PRIME);
    }
    h
}

/// Strips the Linux `" (deleted)"` suffix from `/proc/self/exe` paths so re-execing or spawning
/// after `cargo build` always targets the freshly written binary on disk.
pub fn clean_exe_path(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let bytes = path.as_os_str().as_bytes();
        if let Some(stripped) = bytes.strip_suffix(b" (deleted)") {
            return PathBuf::from(std::ffi::OsString::from_vec(stripped.to_vec()));
        }
    }
    #[cfg(not(unix))]
    {
        if let Some(s) = path.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
            return PathBuf::from(s);
        }
    }
    path.to_path_buf()
}

/// Metadata snapshot of a binary taken at startup to detect rebuilds or atomic replacements.
#[derive(Clone, Debug)]
pub struct ExecutableStamp {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    mtime: Option<SystemTime>,
    len: u64,
}

impl ExecutableStamp {
    /// Captures the current executable's metadata after normalizing any `" (deleted)"` suffix.
    pub fn current_exe() -> std::io::Result<Self> {
        let exe = std::env::current_exe()?;
        Self::capture(&exe)
    }

    /// Captures metadata for `path` (normalized via [`clean_exe_path`]).
    pub fn capture(path: &Path) -> std::io::Result<Self> {
        let path = clean_exe_path(path);
        let meta = fs::metadata(&path)?;
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            path,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
            mtime: meta.modified().ok(),
            len: meta.len(),
        })
    }

    /// Normalized path being watched.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns `true` when the file at [`Self::path`] has been replaced or modified on disk.
    /// Returns `false` on transient errors (such as `ENOENT` mid-rename) or empty/non-regular files.
    pub fn has_changed(&self) -> bool {
        let Ok(meta) = fs::metadata(&self.path) else {
            return false;
        };
        if !meta.is_file() || meta.len() == 0 {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.dev() != self.dev || meta.ino() != self.ino {
                return true;
            }
        }
        meta.len() != self.len || meta.modified().ok() != self.mtime
    }
}

/// Computes the deterministic 128-bit FNV-1a hex hash of the live web assets in `dir`.
pub fn asset_hash_dir(dir: &Path) -> String {
    let mut h = FNV1A_128_OFFSET;
    for name in ASSET_FILES {
        h = fnv1a_update(h, name.as_bytes());
        h = fnv1a_update(h, &[0]);
        if let Ok(bytes) = fs::read(dir.join(name)) {
            h = fnv1a_update(h, &bytes);
        }
        h = fnv1a_update(h, &[0xff]);
    }
    format!("{h:032x}")
}

/// Replaces the current process in-place with `exe` and `args`, preserving PID and terminal.
pub fn exec_self(exe: &Path, args: &[String]) -> Result<std::convert::Infallible> {
    let exe = clean_exe_path(exe);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(&exe).args(args).exec();
        Err(anyhow::Error::new(err).context(format!("re-executing {}", exe.display())))
    }
    #[cfg(not(unix))]
    {
        let _ = (&exe, args);
        anyhow::bail!("in-place restart is only supported on Unix")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_exe_path_strips_deleted_suffix() {
        assert_eq!(
            clean_exe_path(Path::new("/usr/local/bin/rdsh (deleted)")),
            PathBuf::from("/usr/local/bin/rdsh")
        );
        assert_eq!(
            clean_exe_path(Path::new("/usr/local/bin/rdsh")),
            PathBuf::from("/usr/local/bin/rdsh")
        );
        // Only a trailing suffix is stripped.
        assert_eq!(
            clean_exe_path(Path::new("/tmp/foo (deleted)/rdsh")),
            PathBuf::from("/tmp/foo (deleted)/rdsh")
        );
    }

    #[test]
    fn executable_stamp_detects_modifications_and_atomic_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("rdsh");
        fs::write(&bin, b"binary-v1").unwrap();

        let stamp = ExecutableStamp::capture(&bin).unwrap();
        assert!(!stamp.has_changed(), "unchanged binary");

        // Transient ENOENT mid-rename must return false rather than triggering a broken exec.
        fs::remove_file(&bin).unwrap();
        assert!(!stamp.has_changed(), "missing file returns false");

        // Atomic replacement via rename (new inode, even with identical content length).
        let staging = dir.path().join("rdsh.new");
        fs::write(&staging, b"binary-v2").unwrap();
        fs::rename(&staging, &bin).unwrap();
        assert!(stamp.has_changed(), "replaced file detected");

        // Re-capture and test in-place content modification (different length).
        let stamp2 = ExecutableStamp::capture(&bin).unwrap();
        assert!(!stamp2.has_changed());
        fs::write(&bin, b"binary-v3-longer").unwrap();
        assert!(stamp2.has_changed(), "modified file detected");
    }

    #[test]
    fn asset_hash_dir_is_deterministic_and_sensitive_to_changes() {
        let dir = tempfile::tempdir().unwrap();
        for name in ASSET_FILES {
            fs::write(dir.path().join(name), format!("initial-{name}")).unwrap();
        }
        let h1 = asset_hash_dir(dir.path());
        let h2 = asset_hash_dir(dir.path());
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 32);

        fs::write(dir.path().join("app.js"), "console.log('updated');").unwrap();
        let h3 = asset_hash_dir(dir.path());
        assert_ne!(h1, h3, "hash changes when an asset file changes");
    }

    #[test]
    fn embedded_asset_hash_matches_dist_dir() {
        let dist = Path::new(env!("CARGO_MANIFEST_DIR")).join("web/dist");
        assert_eq!(asset_hash_dir(&dist), ASSET_HASH);
        assert!(BUILD_ID.starts_with(env!("CARGO_PKG_VERSION")));
    }
}
