//! Local path resolution for KiCad documents, netlists, and exports.

use std::{
    fs, io,
    path::{self, Component, Path, PathBuf},
};

use anyhow::{Result, ensure};

/// Resolves a local path against `relative_base` or the process working
/// directory into an absolute path.
///
/// Collapses `..` across real directories and non-existent path segments so
/// `ghost/../existing` cannot bypass existence checks or create stray
/// directories, while preserving `..` after symlinks for the OS to resolve.
pub(crate) fn resolve_path(raw: &str, relative_base: Option<&Path>) -> Result<PathBuf> {
    ensure!(!raw.trim().is_empty(), "path must be non-empty");
    let path = Path::new(raw);
    ensure!(
        !is_drive_relative(path),
        "drive-relative path `{raw}` is ambiguous, pass a relative or absolute path"
    );
    let joined = match relative_base {
        Some(base) => base.join(path),
        None => path.to_owned(),
    };
    let absolute = path::absolute(&joined)?;
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) =>
            {
                match fs::symlink_metadata(&normalized) {
                    Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
                        normalized.pop();
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        normalized.pop();
                    }
                    Ok(_) => normalized.push(component.as_os_str()),
                    Err(err) => return Err(err.into()),
                }
            }
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::ParentDir)
                ) {
                    normalized.push(component.as_os_str());
                }
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

fn is_drive_relative(path: &Path) -> bool {
    let mut comps = path.components();
    matches!(comps.next(), Some(Component::Prefix(_)))
        && !matches!(comps.next(), Some(Component::RootDir))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn relative_outputs_can_target_the_project_or_a_sibling_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(dir.path()).expect("canonicalize tempdir");
        let project = root.join("design");
        fs::create_dir(&project).expect("create project directory");
        assert_eq!(
            resolve_path("gerbers/out", Some(&project)).expect("resolve project output"),
            project.join("gerbers/out")
        );
        assert_eq!(
            resolve_path("../exports/board.svg", Some(&project)).expect("resolve sibling output"),
            root.join("exports/board.svg")
        );
        assert_eq!(
            resolve_path("missing/../exports/board.svg", Some(&project))
                .expect("resolve parent after non-existent segment"),
            project.join("exports/board.svg")
        );
        assert!(resolve_path("", Some(&project)).is_err());
        assert!(resolve_path("   ", Some(&project)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_preserved_before_parent_components() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dunce::canonicalize(dir.path()).expect("canonicalize tempdir");
        let real_nested = root.join("real/nested");
        fs::create_dir_all(&real_nested).expect("create nested target");
        let link = root.join("link");
        std::os::unix::fs::symlink(&real_nested, &link).expect("create symlink");

        let sibling =
            resolve_path("link/../sibling.kicad_pcb", Some(&root)).expect("resolve via symlink");
        fs::write(&sibling, "ok").expect("write via symlink parent");
        assert!(root.join("real/sibling.kicad_pcb").is_file());

        let up_two = resolve_path("link/../../top.kicad_pcb", Some(&root))
            .expect("resolve double parent via symlink");
        fs::write(&up_two, "ok").expect("write via double parent");
        assert!(root.join("top.kicad_pcb").is_file());
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_relative_paths_are_rejected_as_ambiguous() {
        assert!(resolve_path("C:relative.kicad_sch", None).is_err());
    }
}
