//! Where a person's own Kerf files are kept: their home folder, `~/.kerf` in it, and Kerf's
//! cache and crash folders in the system's own folders for them.
//!
//! What looks for one of the person's own files asks here rather than reading `HOME`
//! itself. Windows sets no `HOME`, so a place that reads it alone finds none of them there,
//! and each place that read it for itself had to be taught so on its own. The cache and crash
//! folders are found by their system's own rules, which name `HOME` only off Windows.
//!
//! And two things asked of any path: what it is in full ([`canonicalize`]), and where a
//! program named as a person names one is ([`program_path`]); and a file written into a folder
//! that is not wholly Kerf's own, replacing what is at its name ([`write_replacing`]).

mod canonical;
mod kept;

pub use canonical::canonicalize;
pub use kept::{is_own_folder, write_replacing};

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// The person's home folder: `HOME`, else `USERPROFILE`, which is what Windows sets. `None`
/// when neither names one.
pub fn home() -> Option<PathBuf> {
    home_from(std::env::var_os("HOME"), std::env::var_os("USERPROFILE"))
}

/// The person's own Kerf folder, `~/.kerf`: their settings, models, skills and sessions.
pub fn user_dir() -> Option<PathBuf> {
    home().map(|home| home.join(".kerf"))
}

/// Kerf's folder in the system's cache folder, for what can be made again: `%LOCALAPPDATA%\Kerf`
/// on Windows, `$HOME/Library/Caches/Kerf` on macOS, and `$XDG_CACHE_HOME/kerf`, else
/// `$HOME/.cache/kerf`, elsewhere. `None` when the variable the system's rule needs is not set;
/// one set to nothing counts as not set.
///
/// Each system's own rule, so the name is `Kerf` on Windows and macOS and `kerf` elsewhere. A
/// cache keeps its own folder in it, and its own variable to move or turn it off.
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_on(System::current(), |name| std::env::var_os(name))
}

/// Kerf's crash folder, in the system's folder for an app's logs: `%LOCALAPPDATA%\Kerf\crashes`
/// on Windows, `$HOME/Library/Logs/Kerf` on macOS, and `$XDG_STATE_HOME/kerf/crashes`, else
/// `$HOME/.local/state/kerf/crashes`, elsewhere. `None` when the variable the system's rule
/// needs is not set; one set to nothing counts as not set.
pub fn crash_dir() -> Option<PathBuf> {
    crash_dir_on(System::current(), |name| std::env::var_os(name))
}

fn home_from(home: Option<OsString>, user_profile: Option<OsString>) -> Option<PathBuf> {
    [home, user_profile]
        .into_iter()
        .flatten()
        .find(|folder| !folder.is_empty())
        .map(PathBuf::from)
}

/// The systems whose rules for a folder differ.
#[derive(Clone, Copy)]
enum System {
    Windows,
    MacOs,
    /// Linux, and every system that is neither Windows nor macOS.
    Other,
}

impl System {
    /// The system this was built for.
    fn current() -> Self {
        if cfg!(target_os = "windows") {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Other
        }
    }
}

/// [`cache_dir`] on `system`, with `var` the environment.
fn cache_dir_on(system: System, var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    kerf_dir_on(system, Kind::Cache, var)
}

/// [`crash_dir`] on `system`, with `var` the environment.
fn crash_dir_on(system: System, var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let folder = kerf_dir_on(system, Kind::Logs, var)?;
    Some(match system {
        System::MacOs => folder,
        System::Windows | System::Other => folder.join("crashes"),
    })
}

/// The kinds of the system's folders for an app that Kerf keeps a folder in.
#[derive(Clone, Copy)]
enum Kind {
    /// For what can be made again.
    Cache,
    /// For what an app leaves to be read later: logs on macOS, state elsewhere.
    Logs,
}

/// Kerf's folder in the system's folder of `kind`, with `var` the environment:
/// `%LOCALAPPDATA%\Kerf` on Windows, which has one folder for every kind;
/// `$HOME/Library/<Caches or Logs>/Kerf` on macOS; and `$XDG_<CACHE or STATE>_HOME/kerf`, else
/// `$HOME/<.cache or .local/state>/kerf`, elsewhere. A variable set to nothing counts as not set.
fn kerf_dir_on(
    system: System,
    kind: Kind,
    var: impl Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    let var = |name: &str| {
        var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    match system {
        System::Windows => var("LOCALAPPDATA").map(|folder| folder.join("Kerf")),
        System::MacOs => {
            let library = match kind {
                Kind::Cache => "Library/Caches",
                Kind::Logs => "Library/Logs",
            };
            var("HOME").map(|home| home.join(library).join("Kerf"))
        }
        System::Other => {
            let (xdg, in_home) = match kind {
                Kind::Cache => ("XDG_CACHE_HOME", ".cache"),
                Kind::Logs => ("XDG_STATE_HOME", ".local/state"),
            };
            var(xdg)
                .or_else(|| var("HOME").map(|home| home.join(in_home)))
                .map(|folder| folder.join("kerf"))
        }
    }
}

/// Where `program` is, as an absolute path: a bare name is looked up on
/// `paths` (a `PATH` value), and a relative path is read against the
/// working directory. `None` when there is no such file.
pub fn program_path(program: &Path, paths: Option<&OsStr>) -> Option<PathBuf> {
    let bare = !program.is_absolute()
        && program
            .parent()
            .is_some_and(|parent| parent.as_os_str().is_empty());
    let found = if bare {
        std::env::split_paths(paths?)
            .map(|folder| folder.join(program))
            .find(|path| path.is_file())?
    } else {
        program.to_owned()
    };
    std::path::absolute(found)
        .ok()
        .filter(|path| path.is_file())
}

/// The file name a compiled executable carries on this system (`<name>.exe` on Windows, `<name>`
/// elsewhere).
pub fn binary_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// Where the `kerfd` runtime daemon executable is, tried in order:
/// 1. `explicit` (when given and non-empty),
/// 2. `KERFD_BIN` or `KERF_RUNTIME_BIN` (ignoring empty values),
/// 3. beside the running executable,
/// 4. the checkout's `target/{debug,release}` build (before `PATH` when the current executable
///    lives in the checkout, and after `PATH` otherwise),
/// 5. `PATH` lookup via [`program_path`].
pub fn find_kerfd(explicit: Option<&Path>) -> Option<PathBuf> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3);
    let current_exe = std::env::current_exe().ok();
    find_kerfd_with(
        explicit,
        |name| std::env::var_os(name),
        current_exe.as_deref(),
        checkout,
        |path| path.is_file(),
    )
}

/// [`find_kerfd`], falling back to the bare executable name (`kerfd` / `kerfd.exe`) for
/// `std::process::Command` to resolve if none of the known locations exist yet.
pub fn find_kerfd_or_default(explicit: Option<&Path>) -> PathBuf {
    find_kerfd(explicit).unwrap_or_else(|| PathBuf::from(binary_name("kerfd")))
}

fn find_kerfd_with(
    explicit: Option<&Path>,
    var: impl Fn(&str) -> Option<OsString>,
    current_exe: Option<&Path>,
    checkout: Option<&Path>,
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|path| !path.as_os_str().is_empty()) {
        return Some(path.to_path_buf());
    }
    for name in ["KERFD_BIN", "KERF_RUNTIME_BIN"] {
        if let Some(value) = var(name).filter(|value| !value.is_empty()) {
            return Some(PathBuf::from(value));
        }
    }

    let bin = binary_name("kerfd");
    if let Some(sibling) = current_exe
        .and_then(Path::parent)
        .map(|parent| parent.join(&bin))
        && exists(&sibling)
    {
        return Some(sibling);
    }

    let from_checkout = current_exe
        .zip(checkout)
        .is_some_and(|(exe, root)| exe.starts_with(root));
    let built = |root: &Path| {
        [
            root.join("target").join("debug").join(&bin),
            root.join("target").join("release").join(&bin),
        ]
    };
    let on_path = || {
        let paths = var("PATH")?;
        std::env::split_paths(&paths)
            .filter(|folder| !folder.as_os_str().is_empty())
            .map(|folder| folder.join(&bin))
            .find(|path| exists(path))
            .map(|path| std::path::absolute(&path).unwrap_or(path))
    };

    if from_checkout {
        if let Some(found) = checkout
            .into_iter()
            .flat_map(built)
            .find(|path| exists(path))
        {
            return Some(found);
        }
        on_path()
    } else {
        on_path().or_else(|| {
            checkout
                .into_iter()
                .flat_map(built)
                .find(|path| exists(path))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The environment cannot be set from a test (it is the whole process's), so the choice
    // between the two variables is checked here; `kerf --skills` checks it from outside.
    #[test]
    fn home_is_the_user_profile_where_no_home_is_set() {
        let home = || Some(OsString::from("/home/lim"));
        let profile = || Some(OsString::from(r"C:\Users\lim"));
        assert_eq!(
            home_from(home(), profile()),
            Some(PathBuf::from("/home/lim"))
        );
        assert_eq!(
            home_from(None, profile()),
            Some(PathBuf::from(r"C:\Users\lim"))
        );
        // A variable set to nothing names no folder.
        assert_eq!(
            home_from(Some(OsString::new()), profile()),
            Some(PathBuf::from(r"C:\Users\lim"))
        );
        assert_eq!(home_from(Some(OsString::new()), None), None);
        assert_eq!(home_from(None, None), None);
    }

    // kerf-engine's `frame_cache` test renders with every cache variable set to nothing, on the
    // systems CI runs it on; this checks the fallback to HOME, and Windows, which it does not run on.
    #[test]
    fn a_cache_variable_set_to_nothing_counts_as_not_set() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        assert_eq!(
            cache_dir_on(
                System::Other,
                env(&[("XDG_CACHE_HOME", ""), ("HOME", "/home/lim")])
            ),
            Some(PathBuf::from("/home/lim/.cache/kerf"))
        );
        assert_eq!(
            cache_dir_on(System::Windows, env(&[("LOCALAPPDATA", "")])),
            None
        );
    }

    #[test]
    fn find_kerfd_prefers_explicit_then_env_then_sibling_then_checkout_or_path() {
        let bin = binary_name("kerfd");
        let root = PathBuf::from("/repo");
        let debug_bin = root.join("target").join("debug").join(&bin);
        let path_bin = PathBuf::from("/usr/local/bin").join(&bin);
        let sibling_bin = PathBuf::from("/opt/kerf/bin").join(&bin);
        let no_env = |_: &str| None;

        // Explicit path wins even over env vars.
        assert_eq!(
            find_kerfd_with(
                Some(Path::new("/custom/kerfd")),
                |_| Some(OsString::from("/env/kerfd")),
                None,
                Some(&root),
                |_| false,
            ),
            Some(PathBuf::from("/custom/kerfd"))
        );

        // Empty KERFD_BIN falls through to KERF_RUNTIME_BIN.
        let env_fallback = |key: &str| match key {
            "KERFD_BIN" => Some(OsString::new()),
            "KERF_RUNTIME_BIN" => Some(OsString::from("/runtime/kerfd")),
            _ => None,
        };
        assert_eq!(
            find_kerfd_with(None, env_fallback, None, Some(&root), |_| false),
            Some(PathBuf::from("/runtime/kerfd"))
        );

        // Sibling wins over PATH and checkout.
        let installed_exe = PathBuf::from("/opt/kerf/bin/kerf");
        assert_eq!(
            find_kerfd_with(
                None,
                |key| (key == "PATH").then(|| OsString::from("/usr/local/bin")),
                Some(&installed_exe),
                Some(&root),
                |p| p == sibling_bin || p == path_bin || p == debug_bin,
            ),
            Some(sibling_bin)
        );

        // Executable inside checkout prefers target/debug over PATH.
        let checkout_exe = root.join("target/debug/deps/test_bin");
        assert_eq!(
            find_kerfd_with(
                None,
                |key| (key == "PATH").then(|| OsString::from("/usr/local/bin")),
                Some(&checkout_exe),
                Some(&root),
                |p| p == path_bin || p == debug_bin,
            ),
            Some(debug_bin.clone())
        );

        // Installed executable without sibling prefers PATH over checkout.
        assert_eq!(
            find_kerfd_with(
                None,
                |key| (key == "PATH").then(|| OsString::from("/usr/local/bin")),
                Some(&installed_exe),
                Some(&root),
                |p| p == path_bin || p == debug_bin,
            ),
            Some(path_bin)
        );

        // Empty PATH segments never match relative `./kerfd`.
        assert_eq!(
            find_kerfd_with(
                None,
                |key| (key == "PATH").then(|| OsString::from("")),
                None,
                Some(&root),
                |p| p == Path::new(&bin),
            ),
            None
        );

        // Returns None when nothing exists.
        assert_eq!(
            find_kerfd_with(None, no_env, None, Some(&root), |_| false),
            None
        );
    }
}
