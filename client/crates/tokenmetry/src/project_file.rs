//! `.tokenmetry.toml`: a committed file that names a repository's project id, so a team
//! shares ids without configuring paths. Only the id is read; the file's location never
//! leaves the machine. Repositories set up earlier may hold `.ai-usage-ledger.toml`
//! instead, which is still read but never written.

use crate::config::is_valid_project_id;
use anyhow::{Result, bail};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = ".tokenmetry.toml";
/// The file's former name. In a directory that holds both, `FILE_NAME` decides.
pub const LEGACY_FILE_NAME: &str = ".ai-usage-ledger.toml";
/// A project file holds one short line; anything larger is not one.
const MAX_BYTES: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectFile {
    Project(String),
    /// Present but unusable: unreadable, not TOML, no valid `project`. It still claims the
    /// directory, so usage there stays unallocated instead of falling through to a parent.
    Invalid,
}

/// Reads the project file at `path`; `None` when there is none, which includes a dangling
/// symlink with the name.
pub fn read(path: &Path) -> Option<ProjectFile> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(ProjectFile::Invalid),
    };
    // Never open a FIFO or device that happens to carry the name.
    if !metadata.is_file() {
        return Some(ProjectFile::Invalid);
    }
    let mut text = String::new();
    let read = std::fs::File::open(path).and_then(|file| file.take(MAX_BYTES + 1).read_to_string(&mut text));
    if read.is_err() || text.len() as u64 > MAX_BYTES {
        return Some(ProjectFile::Invalid);
    }
    Some(parse(&text))
}

/// The file's contents; parse errors are not reported, since they quote the file.
pub fn parse(text: &str) -> ProjectFile {
    let id = toml::from_str::<toml::Table>(text)
        .ok()
        .and_then(|table| table.get("project").and_then(toml::Value::as_str).map(str::to_string));
    match id {
        Some(id) if is_valid_project_id(&id) => ProjectFile::Project(id),
        _ => ProjectFile::Invalid,
    }
}

/// The `.tokenmetry.toml` in `dir`. Any entry with that name decides, even a dangling
/// symlink, which is unusable, so the former file in the same directory cannot take over.
pub fn current_in(dir: &Path) -> Option<ProjectFile> {
    let path = dir.join(FILE_NAME);
    let present = std::fs::symlink_metadata(&path).is_ok();
    read(&path).or_else(|| present.then_some(ProjectFile::Invalid))
}

/// The project file in `dir`: `.tokenmetry.toml`, else the former `.ai-usage-ledger.toml`,
/// which keeps its earlier rule that a dangling symlink counts as no file.
pub fn in_dir(dir: &Path) -> Option<ProjectFile> {
    current_in(dir).or_else(|| read(&dir.join(LEGACY_FILE_NAME)))
}

/// Whether removing the former-name entry in `dir` certainly leaves `.tokenmetry.toml` as it
/// is: only when both are plain files. A symlink under either name may depend on the other
/// in ways a path comparison cannot rule out, so it is never called removable.
pub fn legacy_removable(dir: &Path) -> bool {
    let plain = |name: &str| std::fs::symlink_metadata(dir.join(name)).is_ok_and(|metadata| metadata.is_file());
    plain(FILE_NAME) && plain(LEGACY_FILE_NAME)
}

/// The project file nearest to `dir`, searching upward, with the directory that holds it.
/// `dir` should already be resolved, so the search follows the real directory tree.
pub fn nearest(dir: &Path) -> Option<(PathBuf, ProjectFile)> {
    dir.ancestors().find_map(|ancestor| in_dir(ancestor).map(|file| (ancestor.to_path_buf(), file)))
}

pub fn render(id: &str) -> Result<String> {
    if !is_valid_project_id(id) {
        bail!("invalid project id {id:?}: use lowercase letters, digits, '.', '_' or '-', at most 100 characters");
    }
    Ok(format!(
        "# Names this repository's project in Tokenmetry. Safe to commit: it holds only\n\
         # the id, and no path leaves the machine.\n\
         project = \"{id}\"\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_valid_project_id_is_read() {
        assert_eq!(parse("project = \"acme-web\"\n"), ProjectFile::Project("acme-web".into()));
        assert_eq!(parse(&render("acme.web_2").unwrap()), ProjectFile::Project("acme.web_2".into()));
        for invalid in ["project = \"Acme Web\"", "project = 3", "name = \"acme\"", "project = \"acme"] {
            assert_eq!(parse(invalid), ProjectFile::Invalid, "{invalid}");
        }
        assert!(render("../etc").is_err());
    }

    #[test]
    fn the_nearest_file_wins_and_oversized_or_odd_files_are_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let (outer, inner) = (dir.path().join("outer"), dir.path().join("outer/inner/deep"));
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join(FILE_NAME), "project = \"outer\"").unwrap();
        assert_eq!(nearest(&inner), Some((outer.clone(), ProjectFile::Project("outer".into()))));
        assert_eq!(nearest(&inner.join("not-yet-created")).map(|(_, f)| f), Some(ProjectFile::Project("outer".into())));
        std::fs::write(inner.join(FILE_NAME), "x".repeat(MAX_BYTES as usize + 1)).unwrap();
        assert_eq!(nearest(&inner), Some((inner.clone(), ProjectFile::Invalid)));
        std::fs::remove_file(inner.join(FILE_NAME)).unwrap();
        std::fs::create_dir(inner.join(FILE_NAME)).unwrap();
        assert_eq!(read(&inner.join(FILE_NAME)), Some(ProjectFile::Invalid), "a directory is not a project file");
    }

    #[test]
    fn the_former_name_is_read_and_the_current_name_wins_within_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let (outer, inner) = (dir.path().join("outer"), dir.path().join("outer/inner"));
        std::fs::create_dir_all(&inner).unwrap();
        let project = |id: &str| Some(ProjectFile::Project(id.into()));

        std::fs::write(outer.join(LEGACY_FILE_NAME), "project = \"old\"").unwrap();
        assert_eq!(in_dir(&outer), project("old"), "the former name alone still names the project");
        assert_eq!(nearest(&inner), Some((outer.clone(), ProjectFile::Project("old".into()))));

        std::fs::write(outer.join(FILE_NAME), "project = \"new\"").unwrap();
        assert_eq!(in_dir(&outer), project("new"), "with both, the current name decides");
        std::fs::write(outer.join(FILE_NAME), "project = \"Not Valid\"").unwrap();
        assert_eq!(in_dir(&outer), Some(ProjectFile::Invalid), "an unusable current file does not fall back");

        std::fs::write(inner.join(LEGACY_FILE_NAME), "project = \"inner\"").unwrap();
        assert_eq!(nearest(&inner).map(|(_, file)| file), project("inner"), "a nearer directory wins over the name");
        assert_eq!(in_dir(dir.path()), None);
    }

    #[test]
    #[cfg(unix)]
    fn a_dangling_current_name_decides_but_a_dangling_former_name_is_skipped() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (outer, inner) = (dir.path().join("outer"), dir.path().join("outer/inner"));
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join(FILE_NAME), "project = \"outer\"").unwrap();

        symlink("missing.toml", inner.join(LEGACY_FILE_NAME)).unwrap();
        assert_eq!(in_dir(&inner), None, "the former name keeps its rule: a dangling link is no file");
        assert_eq!(nearest(&inner), Some((outer.clone(), ProjectFile::Project("outer".into()))));

        std::fs::remove_file(inner.join(LEGACY_FILE_NAME)).unwrap();
        std::fs::write(inner.join(LEGACY_FILE_NAME), "project = \"old\"").unwrap();
        symlink("missing.toml", inner.join(FILE_NAME)).unwrap();
        assert_eq!(in_dir(&inner), Some(ProjectFile::Invalid), "a dangling current name does not fall back");
        assert_eq!(nearest(&inner.join("sub")).map(|(_, file)| file), Some(ProjectFile::Invalid));
    }

    #[test]
    #[cfg(unix)]
    fn the_former_file_is_removable_only_when_the_current_name_cannot_depend_on_it() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let reset = || {
            for name in [FILE_NAME, LEGACY_FILE_NAME] {
                let _ = std::fs::remove_file(repo.join(name));
            }
        };
        std::fs::write(repo.join(LEGACY_FILE_NAME), "project = \"old\"").unwrap();
        std::fs::write(repo.join(FILE_NAME), "project = \"new\"").unwrap();
        assert!(legacy_removable(repo), "two plain files");

        std::fs::remove_file(repo.join(FILE_NAME)).unwrap();
        symlink(LEGACY_FILE_NAME, repo.join(FILE_NAME)).unwrap();
        assert_eq!(in_dir(repo), Some(ProjectFile::Project("old".into())));
        assert!(!legacy_removable(repo), "the current name links to it");

        reset();
        std::fs::create_dir(repo.join("shared")).unwrap();
        std::fs::write(repo.join("shared/project.toml"), "project = \"shared\"").unwrap();
        symlink("shared", repo.join(LEGACY_FILE_NAME)).unwrap();
        symlink(format!("{LEGACY_FILE_NAME}/project.toml"), repo.join(FILE_NAME)).unwrap();
        assert_eq!(in_dir(repo), Some(ProjectFile::Project("shared".into())));
        assert!(!legacy_removable(repo), "the current name resolves through it");

        reset();
        std::fs::write(repo.join(FILE_NAME), "project = \"new\"").unwrap();
        symlink(FILE_NAME, repo.join(LEGACY_FILE_NAME)).unwrap();
        assert!(!legacy_removable(repo), "a link under the former name is not a file of its own");

        reset();
        std::fs::write(repo.join(LEGACY_FILE_NAME), "project = \"old\"").unwrap();
        std::fs::write(repo.join("elsewhere.toml"), "project = \"new\"").unwrap();
        symlink("elsewhere.toml", repo.join(FILE_NAME)).unwrap();
        assert!(!legacy_removable(repo), "any link under the current name may depend on the former entry");
    }
}
