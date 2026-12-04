//! Files the CLI writes on the user's behalf: atomic replacement, timestamped backups and
//! owner-only credentials.

use anyhow::{Context, Result};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

pub const SECRET_MODE: u32 = 0o600;
pub const SECRET_DIR_MODE: u32 = 0o700;
pub const DEFAULT_MODE: u32 = 0o644;

/// Permission bits of an existing file, without following a final symlink's absence.
pub fn mode(path: &Path) -> Option<u32> {
    std::fs::metadata(path).ok().map(|metadata| metadata.permissions().mode() & 0o7777)
}

pub fn read_optional(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn temp_sibling(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().and_then(|n| n.to_str()).context("path has no file name")?;
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    Ok(path.with_file_name(format!(".{name}.tmp-{}-{nanos}", std::process::id())))
}

/// Replaces `path` with `contents` in one rename, so a reader sees the old file or the new
/// one and never a partial write. The new file gets `mode` from its first byte on.
pub fn write_atomic(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let temp = temp_sibling(path)?;
    let written = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp)
            .with_context(|| format!("creating {}", temp.display()))?;
        // The umask may have narrowed the mode; a credential must not end up wider than asked.
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&temp, path).with_context(|| format!("replacing {}", path.display()))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Writes a credential at mode 0600. A directory created for it is owner-only too.
pub fn write_secret(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty() && !p.exists()) {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(SECRET_DIR_MODE)
            .create(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    write_atomic(path, contents, SECRET_MODE)
}

/// Copies an existing file to `<path>.bak-<UTC timestamp>` with its permissions, never
/// overwriting an earlier backup. `None` when there was nothing to back up.
pub fn backup(path: &Path, now: chrono::DateTime<chrono::Utc>) -> Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let stamp = now.format("%Y%m%dT%H%M%SZ");
    let name = path.file_name().and_then(|n| n.to_str()).context("path has no file name")?;
    let target = (0..100)
        .map(|n| match n {
            0 => path.with_file_name(format!("{name}.bak-{stamp}")),
            n => path.with_file_name(format!("{name}.bak-{stamp}-{n}")),
        })
        .find(|candidate| !candidate.exists())
        .context("too many backups with the same timestamp")?;
    std::fs::copy(path, &target).with_context(|| format!("backing up {} to {}", path.display(), target.display()))?;
    Ok(Some(target))
}

/// A symlinked file (a dotfiles checkout, say) is written at its target, so the link stays.
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Writes `contents` over `path`, keeping an existing file's permissions; a new file gets `mode`.
pub fn rewrite(path: &Path, contents: &str, mode_if_new: u32) -> Result<()> {
    let target = resolved(path);
    write_atomic(&target, contents.as_bytes(), mode(&target).unwrap_or(mode_if_new))
}

/// Writes `contents` over `path`, keeping a backup of the previous file and its permissions.
/// Returns the backup's path, if one was made.
pub fn replace_with_backup(path: &Path, contents: &str, now: chrono::DateTime<chrono::Utc>) -> Result<Option<PathBuf>> {
    let backup = backup(&resolved(path), now)?;
    rewrite(path, contents, DEFAULT_MODE)?;
    Ok(backup)
}

/// `path` with a leading home directory written as `~`, for config values a person reads.
pub fn tilde(path: &Path) -> String {
    match std::env::var_os("HOME").map(PathBuf::from) {
        Some(home) if !home.as_os_str().is_empty() => match path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        },
        _ => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_owner_only_whatever_the_umask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("creds/token");
        write_secret(&path, b"secret\n").unwrap();
        assert_eq!(mode(&path), Some(0o600));
        assert_eq!(mode(path.parent().unwrap()), Some(0o700));
        write_secret(&path, b"other\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "other\n");
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temp file left behind");
    }

    #[test]
    fn backups_never_overwrite_each_other_and_keep_the_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "one").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let now = chrono::Utc::now();
        let first = replace_with_backup(&path, "two", now).unwrap().unwrap();
        let second = replace_with_backup(&path, "three", now).unwrap().unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(first).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "two");
        assert_eq!(mode(&path), Some(0o640), "the replaced file keeps its permissions");
        assert_eq!(backup(&dir.path().join("missing"), now).unwrap(), None);
    }

    #[test]
    fn a_symlinked_file_is_replaced_at_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let (target, link) = (dir.path().join("dotfiles-settings.json"), dir.path().join("settings.json"));
        std::fs::write(&target, "one").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        replace_with_backup(&link, "two", chrono::Utc::now()).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "two");
    }
}
