//! Decides which project an event belongs to. Uncertain cases stay unallocated.

use crate::config::{Project, is_valid_project_id};
use crate::event::Attribution;
use crate::project_file::{self, ProjectFile};
use std::path::{Component, Path, PathBuf};

/// Where `path` really points on this machine: its longest existing prefix with symlinks
/// and `..` resolved, plus the remaining plain components. `None` when that cannot be
/// known: a relative path, a `..` below a directory that does not exist here, or a prefix
/// that exists but cannot be resolved (a dangling symlink, a symlink loop, no permission).
pub fn resolve_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let components: Vec<Component> = path.components().collect();
    // Shorten the prefix only past components that are genuinely missing; any other
    // resolution failure stops the search, since the literal path may point elsewhere.
    let (base, rest) = (1..=components.len()).rev().find_map(|split| {
        let (head, rest) = components.split_at(split);
        let head: PathBuf = head.iter().collect();
        match std::fs::canonicalize(&head) {
            Ok(base) => Some(Some((base, rest))),
            Err(_) if is_missing(&head) => None,
            Err(_) => Some(None),
        }
    })??;
    rest.iter().try_fold(base, |mut resolved, component| match component {
        Component::Normal(part) => {
            resolved.push(part);
            Some(resolved)
        }
        Component::CurDir => Some(resolved),
        _ => None,
    })
}

/// True only when nothing exists at `path` itself, not even a dangling symlink.
fn is_missing(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// The project of `dir`: the most specific of the configured roots and the nearest
/// `.tokenmetry.toml` above it (or the former `.ai-usage-ledger.toml`; see
/// [`project_file::in_dir`]). Paths are resolved first, so `..` segments and symlinks
/// cannot place a directory inside a root it is not actually under. On equal depth the
/// configured root wins; a nearer project file that is invalid leaves `dir` unallocated.
pub fn project_for_dir(projects: &[Project], dir: &Path) -> Option<String> {
    let dir = resolve_path(dir)?;
    let configured = projects
        .iter()
        .filter_map(|project| {
            project
                .paths
                .iter()
                .filter_map(|root| resolve_path(root))
                .filter(|root| dir.starts_with(root))
                .map(|root| root.components().count())
                .max()
                .map(|depth| (depth, project))
        })
        .max_by_key(|(depth, _)| *depth);
    let file = project_file::nearest(&dir).map(|(at, file)| (at.components().count(), file));
    match (configured, file) {
        (Some((root, project)), Some((file, _))) if root >= file => Some(project.id.clone()),
        (_, Some((_, ProjectFile::Project(id)))) => Some(id),
        (_, Some((_, ProjectFile::Invalid))) => None,
        (configured, None) => configured.map(|(_, project)| project.id.clone()),
    }
}

/// A client-named project is accepted when it is a well-formed id; the ledger's project
/// catalog, not this machine's config, decides what it is called. Malformed names are
/// ignored, and their values are not logged: they are client-supplied.
fn well_formed(id: &str) -> Option<String> {
    is_valid_project_id(id).then(|| id.to_string())
}

/// What an event said about its workspace. Only `Absent` lets the launch header stand in:
/// malformed path data may hide a directory outside the launch project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportedPaths {
    Absent,
    Paths(Vec<String>),
    Malformed,
}

/// Decides an event's project. In order: an explicit `project.id` resource attribute, the
/// workspace paths the client reported, then the project of the directory the client was
/// launched in (`launch_project`, sent by the OTLP headers helper).
pub fn resolve(
    projects: &[Project],
    explicit: Option<&str>,
    launch_project: Option<&str>,
    workspace_paths: &ReportedPaths,
) -> (Option<String>, Attribution) {
    if let Some(id) = explicit {
        if let Some(id) = well_formed(id) {
            return (Some(id), Attribution::ResourceAttribute);
        }
        tracing::warn!("event names a malformed project id; trying workspace paths");
    }
    let workspace_paths = match workspace_paths {
        ReportedPaths::Paths(paths) => paths,
        ReportedPaths::Malformed => return (None, Attribution::Unallocated),
        ReportedPaths::Absent => {
            return match launch_project.map(|id| well_formed(id).ok_or(())) {
                Some(Ok(id)) => (Some(id), Attribution::WorkspacePath),
                Some(Err(())) => {
                    tracing::warn!("export names a malformed launch project id; leaving it unallocated");
                    (None, Attribution::Unallocated)
                }
                None => (None, Attribution::Unallocated),
            };
        }
    };
    // Every path must resolve, and to the same project; one unknown path leaves the event unallocated.
    let resolved: Option<Vec<String>> =
        workspace_paths.iter().map(|path| project_for_dir(projects, Path::new(path))).collect();
    match resolved.as_deref() {
        Some([first, rest @ ..]) if rest.iter().all(|other| other == first) => {
            (Some(first.clone()), Attribution::WorkspacePath)
        }
        _ => (None, Attribution::Unallocated),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn paths(paths: &[&str]) -> ReportedPaths {
        ReportedPaths::Paths(paths.iter().map(|p| p.to_string()).collect())
    }

    fn projects() -> Vec<Project> {
        vec![
            Project { id: "outer".into(), paths: vec![PathBuf::from("/src/acme")] },
            Project { id: "inner".into(), paths: vec![PathBuf::from("/src/acme/billing")] },
            Project { id: "other".into(), paths: vec![PathBuf::from("/src/other")] },
        ]
    }

    #[test]
    fn explicit_configured_project_wins() {
        let (id, how) = resolve(&projects(), Some("other"), None, &paths(&["/src/acme"]));
        assert_eq!((id.as_deref(), how), (Some("other"), Attribution::ResourceAttribute));
    }

    #[test]
    fn malformed_explicit_project_falls_back_to_paths() {
        let (id, how) = resolve(&projects(), Some("Not A Project"), None, &paths(&["/src/acme/web"]));
        assert_eq!((id.as_deref(), how), (Some("outer"), Attribution::WorkspacePath));
        let (id, how) = resolve(&projects(), Some("from-a-project-file"), None, &paths(&["/src/acme/web"]));
        assert_eq!(
            (id.as_deref(), how),
            (Some("from-a-project-file"), Attribution::ResourceAttribute),
            "the catalog decides"
        );
    }

    #[test]
    fn most_specific_root_wins_and_component_boundaries_are_respected() {
        assert_eq!(project_for_dir(&projects(), Path::new("/src/acme/billing/api")).as_deref(), Some("inner"));
        assert!(project_for_dir(&projects(), Path::new("/src/acme-fork")).is_none());
    }

    #[test]
    fn parent_segments_cannot_escape_into_a_project() {
        assert!(project_for_dir(&projects(), Path::new("/src/acme/../other")).is_none(), "unresolvable here");
        assert!(project_for_dir(&projects(), Path::new("src/acme")).is_none(), "relative paths are not placed");
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_are_followed_to_the_real_project() {
        let dir = tempfile::tempdir().unwrap();
        let (acme, other) = (dir.path().join("acme"), dir.path().join("other"));
        std::fs::create_dir_all(acme.join("web")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, acme.join("link")).unwrap();
        let projects = vec![
            Project { id: "acme".into(), paths: vec![acme.clone()] },
            Project { id: "other".into(), paths: vec![other.clone()] },
        ];
        let at = |path: PathBuf| project_for_dir(&projects, &path);
        assert_eq!(at(acme.join("web")), Some("acme".to_string()));
        assert_eq!(at(acme.join("link")), Some("other".to_string()), "a symlink inside acme pointing at other");
        assert_eq!(at(acme.join("link/not-yet-created")), Some("other".to_string()), "missing tail under a symlink");
        assert_eq!(at(acme.join("web/../../other")), Some("other".to_string()), "existing parents resolve physically");
        assert_eq!(at(acme.join("link/..")), None, "the physical parent of other is outside both projects");
    }

    #[test]
    #[cfg(unix)]
    fn unresolvable_symlinks_stay_unallocated() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let acme = dir.path().join("acme");
        std::fs::create_dir_all(&acme).unwrap();
        symlink(dir.path().join("outside/missing"), acme.join("dangling")).unwrap();
        symlink(acme.join("loop-b"), acme.join("loop-a")).unwrap();
        symlink(acme.join("loop-a"), acme.join("loop-b")).unwrap();
        let projects = vec![Project { id: "acme".into(), paths: vec![acme.clone()] }];
        let at = |path: PathBuf| project_for_dir(&projects, &path);
        assert_eq!(at(acme.join("not-yet-created/work")), Some("acme".to_string()), "genuinely missing tails are fine");
        assert_eq!(at(acme.join("dangling")), None, "a dangling symlink may point anywhere");
        assert_eq!(at(acme.join("dangling/work")), None, "nor may anything below it");
        assert_eq!(at(acme.join("loop-a/work")), None, "a symlink loop has no real location");
    }

    #[test]
    #[cfg(unix)]
    fn inaccessible_prefixes_stay_unallocated() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (acme, locked) = (dir.path().join("acme"), dir.path().join("acme/locked"));
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let projects = vec![Project { id: "acme".into(), paths: vec![acme.clone()] }];
        let readable_anyway = std::fs::read_dir(&locked).is_ok(); // e.g. running as root
        let placed = project_for_dir(&projects, &locked.join("inner/work"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !readable_anyway {
            assert_eq!(placed, None, "what lies below an unreadable directory is unknown");
        }
    }

    #[test]
    fn project_files_and_configured_roots_compete_on_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (mono, app, vendored) = (root.join("mono"), root.join("mono/app"), root.join("mono/app/vendor/lib"));
        std::fs::create_dir_all(&vendored).unwrap();
        std::fs::write(app.join(project_file::FILE_NAME), "project = \"app\"\n").unwrap();
        let configured = vec![Project { id: "mono".into(), paths: vec![mono.clone()] }];
        let at = |path: &Path| project_for_dir(&configured, path);
        assert_eq!(at(&mono), Some("mono".into()), "above the file the configured root applies");
        assert_eq!(at(&app.join("src")), Some("app".into()), "a deeper project file wins");
        assert_eq!(at(&app.join("not-yet-created")), Some("app".into()));
        assert_eq!(project_for_dir(&[], &vendored), Some("app".into()), "no config needed");
        let same_depth = vec![Project { id: "configured".into(), paths: vec![app.clone()] }];
        assert_eq!(project_for_dir(&same_depth, &app), Some("configured".into()), "a tie goes to the config");
        std::fs::write(vendored.join(project_file::FILE_NAME), "project = \"Not Valid\"\n").unwrap();
        assert_eq!(at(&vendored), None, "a nearer invalid file does not fall through to a parent");
        let (id, how) = resolve(&configured, None, None, &paths(&[app.join("src").to_str().unwrap()]));
        assert_eq!((id.as_deref(), how), (Some("app"), Attribution::WorkspacePath));
    }

    #[test]
    fn a_project_file_under_its_former_name_still_attributes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join(project_file::LEGACY_FILE_NAME), "project = \"old\"\n").unwrap();
        assert_eq!(project_for_dir(&[], &repo.join("src")), Some("old".into()));
        std::fs::write(repo.join(project_file::FILE_NAME), "project = \"new\"\n").unwrap();
        assert_eq!(project_for_dir(&[], &repo.join("src")), Some("new".into()), "the current name wins");
    }

    #[test]
    fn launch_project_fills_in_only_when_no_paths_were_reported() {
        let resolved = |explicit, launch, paths: &ReportedPaths| resolve(&projects(), explicit, launch, paths);
        let absent = &ReportedPaths::Absent;
        assert_eq!(resolved(None, Some("other"), absent), (Some("other".into()), Attribution::WorkspacePath));
        assert_eq!(
            resolved(Some("inner"), Some("other"), absent),
            (Some("inner".into()), Attribution::ResourceAttribute)
        );
        assert_eq!(
            resolved(None, Some("other"), &paths(&["/src/acme"])),
            (Some("outer".into()), Attribution::WorkspacePath),
            "reported paths are more specific than the launch directory"
        );
        assert_eq!(
            resolved(None, Some("Typo!"), absent),
            (None, Attribution::Unallocated),
            "malformed names are not billed"
        );
        assert_eq!(resolved(Some("Typo!"), Some("other"), absent), (Some("other".into()), Attribution::WorkspacePath));
        assert_eq!(
            resolved(None, Some("other"), &ReportedPaths::Malformed),
            (None, Attribution::Unallocated),
            "malformed paths may name another directory, so the header cannot stand in"
        );
    }

    #[test]
    fn conflicting_or_missing_paths_stay_unallocated() {
        let (id, how) = resolve(&projects(), None, None, &paths(&["/src/acme", "/src/other"]));
        assert_eq!((id, how), (None, Attribution::Unallocated));
        let (id, how) = resolve(&projects(), None, None, &ReportedPaths::Absent);
        assert_eq!((id, how), (None, Attribution::Unallocated));
        let (id, how) = resolve(&projects(), None, None, &paths(&["/src/acme", "/src/unconfigured"]));
        assert_eq!((id, how), (None, Attribution::Unallocated), "an unknown path is not charged to a known project");
    }
}
