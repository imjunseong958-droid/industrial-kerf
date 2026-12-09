//! The project's content store and the files an edit writes beside the document.
//!
//! A blob is kept once, under its SHA-256, in `.kerf/cas/<sha256>`, and never changes. An
//! edit that writes project files besides `project.kerf` (the cast file, an asset an agent
//! attached) names each by the blob it holds after ([`FileChange`]); kerfd journals that with
//! the edit and keeps the blob each file held before, so that undo and redo put the files
//! back as they put back the document. A blob is let go when nothing kerfd keeps names it any
//! longer: its references are counted from the history and the proposals, never kept apart.

use crate::{io_error, ErrorCode, FileChange, RuntimeError};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Where the blobs are, from the project folder.
pub const CAS_FOLDER: &str = ".kerf/cas";

/// The folder the blobs of the project in `directory` are kept in.
pub fn cas_dir(directory: &Path) -> PathBuf {
    directory.join(CAS_FOLDER)
}

/// The SHA-256 of `bytes`, as the store names a blob.
pub fn blob_name(bytes: &[u8]) -> String {
    crate::store::sha256_hex(bytes)
}

/// Keep `bytes` in the store of the project in `directory`, and say its name. A blob that is
/// there already is left as it is.
pub fn put(directory: &Path, bytes: &[u8]) -> Result<String, RuntimeError> {
    let name = blob_name(bytes);
    let path = cas_dir(directory).join(&name);
    if !path.is_file() {
        fs::create_dir_all(cas_dir(directory)).map_err(io_error)?;
        crate::store::write_bytes_atomic(&path, bytes)?;
    }
    Ok(name)
}

/// What the blob `name` holds, read back and checked against its name.
pub fn get(directory: &Path, name: &str) -> Result<Vec<u8>, RuntimeError> {
    check_name(name)?;
    let bytes = fs::read(cas_dir(directory).join(name)).map_err(|error| {
        RuntimeError::new(
            ErrorCode::InvalidRequest,
            format!("the content store has no blob {name}: {error}"),
        )
    })?;
    if blob_name(&bytes) != name {
        return Err(RuntimeError::new(
            ErrorCode::InvalidJournal,
            format!("blob {name} in the content store does not hold what its name says"),
        ));
    }
    Ok(bytes)
}

/// Whether the store holds the blob `name`.
pub fn has(directory: &Path, name: &str) -> bool {
    check_name(name).is_ok() && cas_dir(directory).join(name).is_file()
}

fn check_name(name: &str) -> Result<(), RuntimeError> {
    if name.len() == 64
        && name
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(())
    } else {
        Err(RuntimeError::new(
            ErrorCode::InvalidRequest,
            format!("`{name}` is not a blob's name: 64 lowercase hex digits of its SHA-256"),
        ))
    }
}

/// Refuses a file an edit may not write: one outside the project folder, the document, what
/// kerfd keeps of its own, or the store itself.
pub fn check_path(path: &str) -> Result<(), RuntimeError> {
    let refused = |why: &str| {
        Err(RuntimeError::new(
            ErrorCode::InvalidRequest,
            format!("an edit cannot write `{path}`: {why}"),
        ))
    };
    let relative = Path::new(path);
    if path.is_empty()
        || path.contains('\\')
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return refused("a file is named from the project folder, inside it, with `/`");
    }
    if path == crate::store::PROJECT_FILE {
        return refused("the document changes by the edit's operations");
    }
    if path.starts_with(".kerf-runtime") {
        return refused("kerfd keeps that file itself");
    }
    if path == CAS_FOLDER || path.starts_with(&format!("{CAS_FOLDER}/")) {
        return refused("the content store is written by content");
    }
    Ok(())
}

/// Check every change of `files` before an edit that writes them is kept: each path one an
/// edit may write, once, and each blob in the store.
pub fn check_changes(directory: &Path, files: &[FileChange]) -> Result<(), RuntimeError> {
    let mut seen = BTreeSet::new();
    for change in files {
        check_path(&change.path)?;
        if !seen.insert(change.path.as_str()) {
            return Err(RuntimeError::new(
                ErrorCode::InvalidRequest,
                format!("`{}` is written twice by one edit", change.path),
            ));
        }
        if let Some(name) = &change.sha256
            && !has(directory, name)
        {
            check_name(name)?;
            return Err(RuntimeError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "`{}` would hold blob {name}, which the content store does not have",
                    change.path
                ),
            ));
        }
    }
    Ok(())
}

/// What the files `paths` name hold now, each kept in the store: what an undo puts back.
pub fn snapshot(
    directory: &Path,
    paths: impl IntoIterator<Item = impl AsRef<str>>,
) -> Result<Vec<FileChange>, RuntimeError> {
    paths
        .into_iter()
        .map(|path| {
            let path = path.as_ref();
            let sha256 = match fs::read(directory.join(path)) {
                Ok(bytes) => Some(put(directory, &bytes)?),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(io_error(error)),
            };
            Ok(FileChange {
                path: path.to_owned(),
                sha256,
            })
        })
        .collect()
}

/// Have the files of `files` hold what each says, each written whole or not at all, and
/// removed where it says none. A file that holds it already is not written again.
pub fn materialize(directory: &Path, files: &[FileChange]) -> Result<(), RuntimeError> {
    for change in files {
        check_path(&change.path)?;
        let path = directory.join(&change.path);
        match &change.sha256 {
            Some(name) => {
                let bytes = get(directory, name)?;
                if fs::read(&path).is_ok_and(|now| now == bytes) {
                    continue;
                }
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(io_error)?;
                }
                crate::store::write_bytes_atomic(&path, &bytes)?;
            }
            None => match fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(io_error(error))
                }
                _ => {}
            },
        }
    }
    Ok(())
}

/// The blobs named by `files`.
pub(crate) fn names<'a>(files: impl IntoIterator<Item = &'a FileChange>) -> BTreeSet<String> {
    files
        .into_iter()
        .filter_map(|change| change.sha256.clone())
        .collect()
}

/// Let go of each blob `before` named and `after` does not: what nothing kerfd keeps names
/// any longer. A blob no reference ever named, such as one an agent kept to attach, is left.
pub(crate) fn release(directory: &Path, before: &BTreeSet<String>, after: &BTreeSet<String>) {
    for name in before.difference(after) {
        let path = cas_dir(directory).join(name);
        if let Err(error) = fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("{}: blob not let go: {error}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_outside_the_project_or_kerfds_own_is_refused() {
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a\\b",
            "project.kerf",
            ".kerf-runtime.journal",
            ".kerf/cas/00",
            "./cast.kerfcast",
        ] {
            assert!(check_path(path).is_err(), "{path}");
        }
        for path in ["cast.kerfcast", "assets/prop.glb", ".kerf/fields/a.exr"] {
            assert!(check_path(path).is_ok(), "{path}");
        }
    }

    #[test]
    fn a_blob_reads_back_as_it_was_kept_and_files_take_it() {
        let directory = tempfile::tempdir().unwrap();
        let name = put(directory.path(), b"kerf-cast 1\n").unwrap();
        assert_eq!(name, blob_name(b"kerf-cast 1\n"));
        assert_eq!(get(directory.path(), &name).unwrap(), b"kerf-cast 1\n");
        let written = [FileChange {
            path: "a/b.txt".into(),
            sha256: Some(name.clone()),
        }];
        check_changes(directory.path(), &written).unwrap();
        materialize(directory.path(), &written).unwrap();
        assert_eq!(
            fs::read(directory.path().join("a/b.txt")).unwrap(),
            b"kerf-cast 1\n"
        );
        let was = snapshot(directory.path(), ["a/b.txt", "none.txt"]).unwrap();
        assert_eq!(was[0].sha256.as_deref(), Some(name.as_str()));
        assert_eq!(was[1].sha256, None);
        materialize(
            directory.path(),
            &[FileChange {
                path: "a/b.txt".into(),
                sha256: None,
            }],
        )
        .unwrap();
        assert!(!directory.path().join("a/b.txt").exists());
        let missing = [FileChange {
            path: "c.txt".into(),
            sha256: Some("0".repeat(64)),
        }];
        assert!(check_changes(directory.path(), &missing).is_err());
    }
}
