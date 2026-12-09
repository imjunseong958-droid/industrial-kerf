//! The project's content store and the files an edit writes beside the document.
//!
//! A blob is kept once, under its SHA-256, in `.kerf/cas/<sha256>`, and never changes. An
//! edit that writes project files besides `project.kerf` (the cast file, an asset an agent
//! attached) names each by the blob it holds after ([`FileChange`]); kerfd journals that with
//! the edit and keeps the blob each file held before, so that undo and redo put the files
//! back as they put back the document. A blob is let go when nothing kerfd keeps names it any
//! longer: its references are counted from the history and the proposals, never kept apart.
//!
//! An edit writes only into the places [`WRITABLE`] names and the cast file, never through a
//! link out of the project folder, never over a file the document's media names, and never
//! a file bigger than [`MAX_FILE_BYTES`].

use crate::{io_error, ErrorCode, FileChange, Preimage, RuntimeError};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

/// Where the blobs are, from the project folder.
pub const CAS_FOLDER: &str = ".kerf/cas";

/// The project's cast file, which an edit may write as well as the places of [`WRITABLE`].
pub const CAST_FILE: &str = kerf_engine::recipe::cast::FILE;

/// The folders of the project an edit may write a file in: those the engine keeps a project's
/// assets in (meshes, textures and projections in `assets/`, imported media in `media/`, the
/// guide and trust videos a solver writes in `guides/`, fields in `.kerf/fields/`).
pub const WRITABLE: &[&str] = &["assets/", "media/", "guides/", ".kerf/fields/"];

/// The most bytes a file an edit writes may hold, and a file it writes over: 256 MiB. kerfd
/// keeps both in the content store, for undo to put back.
pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// The ending of the file a change is written to before it is published by a rename.
const STAGED_SUFFIX: &str = ".kerf-new";

/// The folder the blobs of the project in `directory` are kept in.
pub fn cas_dir(directory: &Path) -> PathBuf {
    directory.join(CAS_FOLDER)
}

/// The SHA-256 of `bytes`, as the store names a blob.
pub fn blob_name(bytes: &[u8]) -> String {
    crate::store::sha256_hex(bytes)
}

fn too_big(what: &str) -> RuntimeError {
    RuntimeError::new(
        ErrorCode::InvalidRequest,
        format!(
            "{what} holds more than {} MiB, the most an edit writes",
            MAX_FILE_BYTES / (1024 * 1024)
        ),
    )
}

/// Keep `bytes` in the store of the project in `directory`, and say its name. A blob that is
/// there already is left as it is.
pub fn put(directory: &Path, bytes: &[u8]) -> Result<String, RuntimeError> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_big("a file"));
    }
    let name = blob_name(bytes);
    let path = cas_dir(directory).join(&name);
    if !path.is_file() {
        fs::create_dir_all(cas_dir(directory)).map_err(io_error)?;
        crate::store::write_bytes_atomic(&path, bytes)?;
    }
    Ok(name)
}

/// Keep what the file at `source` holds in the store of the project in `directory`, read a
/// piece at a time, and say its name and length. Refused for a file over [`MAX_FILE_BYTES`].
pub fn put_file(directory: &Path, source: &Path) -> Result<(String, u64), RuntimeError> {
    let mut file = File::open(source).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() > MAX_FILE_BYTES {
        return Err(too_big(&format!("`{}`", source.display())));
    }
    fs::create_dir_all(cas_dir(directory)).map_err(io_error)?;
    let staged = cas_dir(directory).join(format!(
        ".put-{}-{}",
        std::process::id(),
        crate::store::sha256_hex(source.to_string_lossy().as_bytes())
    ));
    let copied = (|| {
        let mut out = File::create(&staged).map_err(io_error)?;
        let (name, length) = copy_hashing(&mut file, &mut out)?;
        out.sync_all().map_err(io_error)?;
        Ok((name, length))
    })();
    let (name, length) = match copied {
        Ok(copied) => copied,
        Err(error) => {
            let _ = fs::remove_file(&staged);
            return Err(error);
        }
    };
    let path = cas_dir(directory).join(&name);
    if path.is_file() {
        let _ = fs::remove_file(&staged);
    } else {
        crate::store::replace_file(&staged, &path)?;
    }
    Ok((name, length))
}

/// Copy `from` into `to` a piece at a time, and say the SHA-256 and length of what it copied.
/// Refused past [`MAX_FILE_BYTES`].
fn copy_hashing(from: &mut impl Read, to: &mut impl Write) -> Result<(String, u64), RuntimeError> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    let mut length = 0u64;
    loop {
        let read = from.read(&mut buffer).map_err(io_error)?;
        if read == 0 {
            break;
        }
        length += read as u64;
        if length > MAX_FILE_BYTES {
            return Err(too_big("a file"));
        }
        hasher.update(&buffer[..read]);
        to.write_all(&buffer[..read]).map_err(io_error)?;
    }
    let name = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((name, length))
}

/// The SHA-256 and length of the file at `path`, read a piece at a time; none where there is
/// no file. Refused past [`MAX_FILE_BYTES`].
pub fn hash_file(path: &Path) -> Result<Option<(String, u64)>, RuntimeError> {
    match File::open(path) {
        Ok(mut file) => copy_hashing(&mut file, &mut std::io::sink()).map(Some),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

/// Whether `error` says there is no such file: none, or a file where a folder on its way would
/// be.
fn absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// What the file `path` of the project in `directory` holds now, as a change records it.
pub fn preimage(directory: &Path, path: &str) -> Result<Preimage, RuntimeError> {
    check_on_disk(directory, path)?;
    Ok(Preimage {
        sha256: hash_file(&directory.join(path))?.map(|(name, _)| name),
    })
}

/// How many bytes the blob `name` holds, where the store has it.
pub fn blob_len(directory: &Path, name: &str) -> Option<u64> {
    check_name(name).ok()?;
    fs::metadata(cas_dir(directory).join(name))
        .ok()
        .map(|meta| meta.len())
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

/// Refuses a file an edit may not write, by its name: one outside the project folder, the
/// document, what kerfd keeps of its own or the store (in any case of letters, as a file
/// system that does not tell them apart reads them), and anything outside the cast file and
/// the places [`WRITABLE`] names.
pub fn check_path(path: &str) -> Result<(), RuntimeError> {
    let refused = |why: String| {
        Err(RuntimeError::new(
            ErrorCode::InvalidRequest,
            format!("an edit cannot write `{path}`: {why}"),
        ))
    };
    let relative = Path::new(path);
    if path.is_empty()
        || path.contains('\\')
        || path.ends_with('/')
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return refused("a file is named from the project folder, inside it, with `/`".into());
    }
    let folded = path.to_lowercase();
    if folded == crate::store::PROJECT_FILE {
        return refused("the document changes by the edit's operations".into());
    }
    if folded.starts_with(".kerf-runtime") {
        return refused("kerfd keeps that file itself".into());
    }
    if folded == CAS_FOLDER || folded.starts_with(&format!("{CAS_FOLDER}/")) {
        return refused("the content store is written by content".into());
    }
    if folded.ends_with(STAGED_SUFFIX) {
        return refused("kerfd writes a file by that name on its way".into());
    }
    if path == CAST_FILE {
        return Ok(());
    }
    if !WRITABLE
        .iter()
        .any(|place| path.starts_with(place) && path.len() > place.len())
    {
        return refused(format!(
            "an edit writes the cast file `{CAST_FILE}` and files under {}",
            WRITABLE
                .iter()
                .map(|place| format!("`{place}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // A dot-folder or dot-file is a tool's own (`.git/`), but for `.kerf/fields/` itself.
    let below = WRITABLE
        .iter()
        .find(|place| path.starts_with(*place))
        .map_or(path, |place| &path[place.len()..]);
    if below.split('/').any(|part| part.starts_with('.')) {
        return refused("a hidden file or folder is a tool's own".into());
    }
    Ok(())
}

/// Refuses a file `path` of the project in `directory` would be written through a link out of
/// it: the deepest part of it that is there, read through every link, is inside the project
/// folder, and the file itself is no link.
pub fn check_on_disk(directory: &Path, path: &str) -> Result<(), RuntimeError> {
    let refused = |why: &str| {
        Err(RuntimeError::new(
            ErrorCode::InvalidRequest,
            format!("an edit cannot write `{path}`: {why}"),
        ))
    };
    let root = kerf_paths::canonicalize(directory).map_err(io_error)?;
    let target = directory.join(path);
    if fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return refused("it is a link");
    }
    let mut there = target.as_path();
    loop {
        match kerf_paths::canonicalize(there) {
            Ok(real) => {
                if !real.starts_with(&root) {
                    return refused("a folder on its way is a link out of the project folder");
                }
                return Ok(());
            }
            Err(error) if absent(&error) => {
                let Some(parent) = there.parent() else {
                    return Ok(());
                };
                there = parent;
            }
            Err(error) => return Err(io_error(error)),
        }
    }
}

/// Check every change of `files` before an edit that writes them is kept: each path one an
/// edit may write, once, not through a link, each blob in the store and not too big, and
/// lines to merge only for the cast file.
pub fn check_changes(directory: &Path, files: &[FileChange]) -> Result<(), RuntimeError> {
    let mut seen = BTreeSet::new();
    for change in files {
        check_path(&change.path)?;
        check_on_disk(directory, &change.path)?;
        if !seen.insert(change.path.as_str()) {
            return Err(RuntimeError::new(
                ErrorCode::InvalidRequest,
                format!("`{}` is written twice by one edit", change.path),
            ));
        }
        if !change.lines.is_empty() && change.path != CAST_FILE {
            return Err(RuntimeError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "only the cast file `{CAST_FILE}` takes lines to merge, not `{}`",
                    change.path
                ),
            ));
        }
        if let Some(name) = &change.sha256 {
            if !has(directory, name) {
                check_name(name)?;
                return Err(RuntimeError::new(
                    ErrorCode::InvalidRequest,
                    format!(
                        "`{}` would hold blob {name}, which the content store does not have",
                        change.path
                    ),
                ));
            }
            if blob_len(directory, name).is_some_and(|length| length > MAX_FILE_BYTES) {
                return Err(too_big(&format!("`{}`", change.path)));
            }
        }
    }
    Ok(())
}

/// Refuses a change of `files` that writes over a file a media of `project` names: the
/// footage an edit is made of is the person's.
pub fn check_not_media(
    directory: &Path,
    project: &kerf_model::Project,
    files: &[FileChange],
) -> Result<(), RuntimeError> {
    let normal = |path: &Path| -> PathBuf {
        let mut out = PathBuf::new();
        for part in path.components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other),
            }
        }
        out
    };
    let named: BTreeSet<PathBuf> = project
        .media
        .iter()
        .map(|media| normal(&directory.join(&media.path)))
        .collect();
    for change in files {
        let path = normal(&directory.join(&change.path));
        if named.contains(&path) && path.exists() {
            return Err(RuntimeError::new(
                ErrorCode::InvalidRequest,
                format!(
                    "an edit cannot write over `{}`: a media of the project is that file",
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
            check_on_disk(directory, path)?;
            let source = directory.join(path);
            let sha256 = if source.is_file() {
                Some(put_file(directory, &source)?.0)
            } else if source.exists() {
                return Err(RuntimeError::new(
                    ErrorCode::InvalidRequest,
                    format!("an edit cannot write `{path}`: it is a folder"),
                ));
            } else {
                None
            };
            Ok(FileChange {
                path: path.to_owned(),
                sha256,
                ..FileChange::default()
            })
        })
        .collect()
}

/// The files of a change, each written beside where it goes and not yet in its place: what
/// [`Staged::publish`] puts in place by a rename each, once the change is journaled.
#[derive(Debug, Default)]
pub struct Staged {
    renames: Vec<(PathBuf, PathBuf)>,
    removals: Vec<PathBuf>,
}

/// Where the file `path` is written on its way to it.
fn staged_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    path.with_file_name(format!(".{name}{STAGED_SUFFIX}"))
}

/// Write each file `files` says beside where it goes, checked as an edit's are; refused, with
/// nothing left behind, where one cannot be. A file that holds it already is not written.
pub fn stage(directory: &Path, files: &[FileChange]) -> Result<Staged, RuntimeError> {
    let mut staged = Staged::default();
    for change in files {
        if let Err(error) = staged.add(directory, change) {
            staged.discard();
            return Err(error);
        }
    }
    Ok(staged)
}

impl Staged {
    fn add(&mut self, directory: &Path, change: &FileChange) -> Result<(), RuntimeError> {
        check_path(&change.path)?;
        check_on_disk(directory, &change.path)?;
        let path = directory.join(&change.path);
        let Some(name) = &change.sha256 else {
            self.removals.push(path);
            return Ok(());
        };
        check_name(name)?;
        if hash_file(&path)?.is_some_and(|(now, _)| now == *name) {
            return Ok(());
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        // Made now, a folder on its way may not be a link out.
        check_on_disk(directory, &change.path)?;
        let temporary = staged_path(&path);
        let copied = (|| {
            let mut from = File::open(cas_dir(directory).join(name)).map_err(|error| {
                RuntimeError::new(
                    ErrorCode::InvalidRequest,
                    format!("the content store has no blob {name}: {error}"),
                )
            })?;
            let mut to = File::create(&temporary).map_err(io_error)?;
            let (written, _) = copy_hashing(&mut from, &mut to)?;
            to.sync_all().map_err(io_error)?;
            if written != *name {
                return Err(RuntimeError::new(
                    ErrorCode::InvalidJournal,
                    format!("blob {name} in the content store does not hold what its name says"),
                ));
            }
            Ok(())
        })();
        if let Err(error) = copied {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        self.renames.push((temporary, path));
        Ok(())
    }

    /// Take back what [`stage`] wrote.
    pub fn discard(self) {
        for (temporary, _) in self.renames {
            let _ = fs::remove_file(temporary);
        }
    }

    /// Put each file in its place, and remove each the change removes.
    pub fn publish(self) -> Result<(), RuntimeError> {
        let mut first_error = None;
        for (temporary, path) in self.renames {
            let placed = crate::store::replace_file(&temporary, &path);
            if let Some(parent) = path.parent() {
                crate::store::sync_parent_dir(parent);
            }
            if let Err(error) = placed {
                first_error.get_or_insert(error);
            }
        }
        for path in self.removals {
            match fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    first_error.get_or_insert(io_error(error));
                }
                _ => {}
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Have the files of `files` hold what each says, each written whole or not at all, and
/// removed where it says none. A file that holds it already is not written again.
pub fn materialize(directory: &Path, files: &[FileChange]) -> Result<(), RuntimeError> {
    stage(directory, files)?.publish()
}

/// Finish the files of `change`, the newest change a journal holds, after a stop between its
/// record and its files: each file that still holds what it held before the change is put in
/// place from what was written beside it, or removed where the change removes it. A file that holds anything else was changed
/// since, by the person, and is left; so is a file to write that has nothing written beside
/// it.
pub(crate) fn finish(directory: &Path, files: &[FileChange], files_before: &[FileChange]) {
    for change in files {
        if check_path(&change.path).is_err() || check_on_disk(directory, &change.path).is_err() {
            continue;
        }
        let path = directory.join(&change.path);
        let temporary = staged_path(&path);
        let now = hash_file(&path).ok().flatten().map(|(name, _)| name);
        let was = files_before
            .iter()
            .find(|before| before.path == change.path)
            .and_then(|before| before.sha256.clone());
        if now != change.sha256 && now == was {
            let staged_holds = hash_file(&temporary)
                .ok()
                .flatten()
                .is_some_and(|(name, _)| Some(name) == change.sha256);
            // A file to write is finished only from what was written beside it: without that,
            // nothing says a stop left it, and a person may have taken it away since.
            let done = match &change.sha256 {
                Some(_) if staged_holds => crate::store::replace_file(&temporary, &path),
                Some(_) => Ok(()),
                None => materialize(directory, std::slice::from_ref(change)),
            };
            if let Err(error) = done {
                log::warn!("{}: not finished: {}", change.path, error.message);
            }
        }
        let _ = fs::remove_file(&temporary);
    }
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
    fn a_path_outside_the_projects_writable_places_is_refused() {
        for path in [
            "",
            "/etc/passwd",
            "../x",
            "a/../../x",
            "a\\b",
            "project.kerf",
            "Project.kerf",
            ".kerf-runtime.journal",
            ".kerf/cas/00",
            ".KERF/cas/00",
            "./cast.kerfcast",
            ".git/config",
            "assets/.git/config",
            "footage/a.mov",
            "a/b.txt",
            "assets/",
            "assets/x.png.kerf-new",
        ] {
            assert!(check_path(path).is_err(), "{path}");
        }
        for path in [
            "cast.kerfcast",
            "assets/prop.glb",
            "guides/trust.mp4",
            ".kerf/fields/a.exr",
        ] {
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
            path: "assets/b.txt".into(),
            sha256: Some(name.clone()),
            ..FileChange::default()
        }];
        check_changes(directory.path(), &written).unwrap();
        materialize(directory.path(), &written).unwrap();
        assert_eq!(
            fs::read(directory.path().join("assets/b.txt")).unwrap(),
            b"kerf-cast 1\n"
        );
        assert!(!directory.path().join("assets/.b.txt.kerf-new").exists());
        let was = snapshot(directory.path(), ["assets/b.txt", "none.txt"]).unwrap();
        assert_eq!(was[0].sha256.as_deref(), Some(name.as_str()));
        assert_eq!(was[1].sha256, None);
        materialize(
            directory.path(),
            &[FileChange {
                path: "assets/b.txt".into(),
                sha256: None,
                ..FileChange::default()
            }],
        )
        .unwrap();
        assert!(!directory.path().join("assets/b.txt").exists());
        let missing = [FileChange {
            path: "assets/c.txt".into(),
            sha256: Some("0".repeat(64)),
            ..FileChange::default()
        }];
        assert!(check_changes(directory.path(), &missing).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_links_out_of_the_project_is_never_written_through() {
        let directory = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("assets")).unwrap();
        std::os::unix::fs::symlink(outside.path(), directory.path().join("assets/shoot1")).unwrap();
        fs::write(outside.path().join("a.mov"), b"footage").unwrap();
        let name = put(directory.path(), b"over").unwrap();
        let over = [FileChange {
            path: "assets/shoot1/a.mov".into(),
            sha256: Some(name),
            ..FileChange::default()
        }];
        assert!(check_changes(directory.path(), &over).is_err());
        assert!(materialize(directory.path(), &over).is_err());
        let removed = [FileChange {
            path: "assets/shoot1/a.mov".into(),
            sha256: None,
            ..FileChange::default()
        }];
        assert!(materialize(directory.path(), &removed).is_err());
        assert!(snapshot(directory.path(), ["assets/shoot1/a.mov"]).is_err());
        assert_eq!(fs::read(outside.path().join("a.mov")).unwrap(), b"footage");
    }

    #[test]
    fn a_file_is_copied_and_hashed_a_piece_at_a_time() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("big.bin");
        let bytes: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
        fs::write(&source, &bytes).unwrap();
        let (name, length) = put_file(directory.path(), &source).unwrap();
        assert_eq!(name, blob_name(&bytes));
        assert_eq!(length, bytes.len() as u64);
        assert_eq!(get(directory.path(), &name).unwrap(), bytes);
        assert_eq!(hash_file(&source).unwrap(), Some((name, length)));
    }
}
