//! `run`: a Python authoring script, run with the `kerf` SDK.
//!
//! Writing code that builds and steers the project's 3D and 4D world is what an agent is
//! for, so it is a tool of the harness and every agent has it: the built-in one, an MCP
//! client with no shell of its own (the editor's chat on Claude Code), and any other. The
//! script is kept in the project's `scripts/` folder, so what made an asset stays beside it.
//!
//! A script is a program run as the person: it runs only where they let an agent act on its
//! own (`auto`). Anywhere else it is saved and the person is asked, as a making is.
//!
//! The `kerf` a script calls acts as the agent that ran it ([`super::ACTING_AS`]): it stages
//! that agent's proposals and decides only what the agent's own tools would. That binds Kerf's
//! programs, not the script: code running as the user can drop the variable, or write the
//! project's files itself, and nothing in Kerf can stop it. That is why `runs` is the person's
//! explicit grant.
//!
//! A script an agent runs is started without the variables a provider's key is read from
//! ([`KEY_VARIABLES`]), and with the keychain off for the `kerf` it calls: a key it printed
//! would be in the agent's transcript. The person's own `/run` keeps their environment.
//!
//! How Python and the SDK are found is here too, and `kerf run` uses the same.

use super::harness::{input, input_schema};
use super::{KerfMcpRouter, McpCode, McpError, ToolAnnotations};
use kerf_engine::error::EngineError;
use kerf_engine::process::sidecar::output_cancellable;
pub use kerf_engine::process::sidecar::CancellationToken;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// The folder of a project its scripts are kept in.
const SCRIPTS: &str = "scripts";

/// The variables Kerf reads a provider's key from: the agent providers' (`kerf-providers`, and
/// the editor's settings), the account token Claude Code would take, and the generation key
/// (`kerf-generate`). A script an agent runs is started without them, so that printing its
/// environment puts no key in a tool's answer and the transcript.
pub const KEY_VARIABLES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    kerf_generate::KEY_ENV,
];

impl KerfMcpRouter {
    /// What a script this router's agent runs is started with: who it acts as
    /// ([`Self::acting_env`]), no provider key ([`KEY_VARIABLES`]), and the keychain off for
    /// the `kerf` it calls (`KERF_SECRETS=off`). What would need a key there (a making, a
    /// render model) is the agent's to ask with its own tools, whose host holds the key.
    fn agents_env(&self) -> Result<Vec<(&'static str, Option<String>)>, McpError> {
        let mut told = self.acting_env()?;
        told.extend(KEY_VARIABLES.iter().map(|name| (*name, None)));
        told.push(("KERF_SECRETS", Some("off".to_owned())));
        Ok(told)
    }
}
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;
const MAX_TIMEOUT_SECONDS: u64 = 1800;
/// The end of what a script printed that an agent is shown, of each stream.
const MAX_OUTPUT_BYTES: usize = 12 * 1024;
const MAX_SCRIPT_BYTES: usize = 512 * 1024;
/// As many changed files as a result names.
const MAX_WROTE: usize = 50;
/// As many files as are looked at to find the changed ones.
const MAX_SEEN: usize = 20_000;
const MAX_DEPTH: usize = 6;
/// Folders a script's work is not looked for in.
const UNSEEN: &[&str] = &[".git", "target", "node_modules", "__pycache__"];

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunInput {
    /// Python source to save as `scripts/<name>.py` and run. `import kpy` (`Scene3D`, `Material`, `Project`, `World`, `Kernel`, `Transition`, `kpy.solve`, `kpy.posterior`; `kerf` alias also works) is available (`observe(op="catalog", help="python")`).
    script: Option<String>,
    /// Instead of `script`: a `.py` file already in the project (relative path) to run.
    file: Option<String>,
    /// With `script`: file name without `.py` (letters, digits, `.`, `_`, `-`). Reuse a name to replace that script; default is derived from the source.
    name: Option<String>,
    /// Arguments passed to the script (`sys.argv[1:]`).
    #[serde(default)]
    args: Vec<String>,
    /// Seconds the script may run (default 300, at most 1800).
    #[serde(rename = "timeoutSeconds")]
    #[schemars(range(min = 1, max = 1800))]
    timeout_seconds: Option<u64>,
}

pub(super) fn metadata() -> (&'static str, Value, ToolAnnotations) {
    (
        "Run a Python authoring script with the `kpy` SDK (alias `kerf`) in the project folder: procedural 3D `.glb` scenes (`Scene3D`), authored 4D scenes (`World`), math-computed filters/transitions (`Kernel`/`Transition`), Rust solvers (`kpy.solve`), Posterior v2 (`kpy.posterior`), and atomic `tx` proposals (`Project.submit()` / `World.submit()`). Returns exit status, the end of stdout/stderr, and the files it `wrote`. Runs in `auto` mode; otherwise nothing is written and the user is asked (`asked`). See `observe` `catalog` `help: \"python\"`.",
        input_schema::<RunInput>(),
        ToolAnnotations {
            read_only_hint: Some(false),
            destructive_hint: Some(false),
            idempotent_hint: Some(false),
        },
    )
}

impl KerfMcpRouter {
    pub(super) fn run(&self, arguments: Value) -> Result<Value, McpError> {
        let input: RunInput = input(arguments)?;
        let invalid = |message: String| McpError::new(McpCode::InvalidArguments, message);
        let permissions = self.permissions().map_err(|error| {
            McpError::new(
                McpCode::Permissions,
                format!("{error}; the person mends their own permissions file"),
            )
        })?;
        let script = match (&input.script, &input.file) {
            (Some(source), None) => {
                let path = self.script_path(source, input.name.as_deref())?;
                // Nothing is written into the project before the person lets it run: one they
                // are asked about waits outside it, and is kept in `scripts/` by their `/run`.
                if !permissions.runs_scripts() {
                    let shown = shown(&self.dir, &path);
                    pend(&self.dir, &shown, source)?;
                    return Ok(asked(&shown));
                }
                keep(&self.dir, &path, source.as_bytes()).map_err(|error| {
                    McpError::new(
                        McpCode::HandlerFailed,
                        format!("could not save {}: {error}", path.display()),
                    )
                })?;
                path
            }
            (None, Some(file)) => {
                if input.name.is_some() {
                    return Err(invalid(
                        "`name` names a `script`; `file` has its own".into(),
                    ));
                }
                let path = inside(&self.dir, file).map_err(invalid)?;
                if path.extension().and_then(|e| e.to_str()) != Some("py") || !path.is_file() {
                    return Err(invalid(format!(
                        "`file` is not a .py file in the project: {file}"
                    )));
                }
                path
            }
            _ => return Err(invalid("give exactly one of `script` or `file`".into())),
        };
        let shown = shown(&self.dir, &script);
        if !permissions.runs_scripts() {
            return Ok(asked(&shown));
        }
        execute(
            &self.dir,
            &shown,
            &input.args,
            input.timeout_seconds,
            Some(&self.cancel),
            &self.agents_env()?,
        )
    }

    /// Where `source` is kept: `scripts/<name>.py`. Nothing is written.
    fn script_path(&self, source: &str, name: Option<&str>) -> Result<PathBuf, McpError> {
        let invalid = |message: String| McpError::new(McpCode::InvalidArguments, message);
        if source.trim().is_empty() {
            return Err(invalid("`script` is empty".into()));
        }
        if source.len() > MAX_SCRIPT_BYTES {
            return Err(invalid(format!(
                "`script` is {} bytes; at most {MAX_SCRIPT_BYTES}",
                source.len()
            )));
        }
        let name = match name {
            Some(name) => {
                let name = name.strip_suffix(".py").unwrap_or(name);
                let first = name
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
                let rest = name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
                if !first || !rest || name.len() > 64 || name.contains("..") {
                    return Err(invalid(format!(
                        "`name` is letters, digits, `.`, `_`, `-` (at most 64, starting with a \
                         letter or digit), not {name:?}"
                    )));
                }
                name.to_owned()
            }
            None => format!("run-{:08x}", fnv1a(source.as_bytes())),
        };
        let folder = self.dir.join(SCRIPTS);
        let path = folder.join(format!("{name}.py"));
        // A project is opened from anywhere: a `scripts` or a script in it that is a link
        // would have the source written wherever it points. One not made yet is no link.
        let leaves = match (
            kerf_paths::canonicalize(&folder),
            kerf_paths::canonicalize(&self.dir),
        ) {
            (Ok(real), Ok(root)) => !real.starts_with(&root),
            (Err(_), Ok(_)) => fs::symlink_metadata(&folder).is_ok(),
            _ => true,
        };
        let linked = fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink());
        if leaves || linked {
            return Err(invalid(format!(
                "`{SCRIPTS}/{name}.py` is a link out of the project; scripts are kept in it"
            )));
        }
        Ok(path)
    }
}

/// Keep `source` as the project's file `path` (in `directory`), as a tool's output is kept:
/// never through a link on its way or at it, nor into a file with another name as well (a
/// hard link), which may be the document or a file outside the project. It is written whole
/// to a name of its own beside and moved into place, so a file there by another name is left
/// as it was even where one is made between the check and the write.
fn keep(directory: &Path, path: &Path, source: &[u8]) -> Result<(), String> {
    let relative = path
        .strip_prefix(directory)
        .ok()
        .and_then(|inside| {
            inside
                .components()
                .filter(|part| !matches!(part, Component::CurDir))
                .map(|part| part.as_os_str().to_str())
                .collect::<Option<Vec<_>>>()
        })
        .map(|parts| parts.join("/"))
        .ok_or_else(|| format!("{} is no file named in the project", path.display()))?;
    let checked = || -> Result<(), String> {
        kerf_runtime::cas::check_one_name(directory, &relative).map_err(|error| error.message)?;
        match kerf_runtime::cas::real_path(directory, &relative) {
            Ok(real) if real == relative => Ok(()),
            Ok(real) => Err(format!(
                "`{relative}` is `{real}` through a link; a script is kept by its own name"
            )),
            Err(error) => Err(error.message),
        }
    };
    checked()?;
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(format!("{} is no file", path.display()));
    };
    fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    checked()?;
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let staged = folder.join(format!(
        ".{}.{}-{stamp:x}",
        name.to_string_lossy(),
        std::process::id()
    ));
    let written = (|| {
        use std::io::Write;
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        out.write_all(source)?;
        out.sync_all()?;
        fs::rename(&staged, path)
    })();
    written.map_err(|error| {
        let _ = fs::remove_file(&staged);
        error.to_string()
    })
}

/// What `run` answers where the person has not let a script run: what they send to run it.
fn asked(shown: &str) -> Value {
    json!({
        "status": kerf_providers::status::ASKED,
        "script": shown,
        "ask": format!(
            "The script was not run, and nothing was written: a script runs as the person, so \
             it is theirs to start. Tell the user they can run it by sending \
             `{PERSON_RUNS} {shown}` in the chat (it is then kept in the project and run, and \
             you are given what it did), or switch the chat to Auto (or set `\"runs\": true` \
             in ~/.kerf/agent.json) and ask again."
        ),
    })
}

/// Where a script the person was asked to run waits, outside the project, until they run it:
/// in Kerf's cache folder, by the project's folder and the script's place in it.
fn pending(directory: &Path, script: &str) -> Option<PathBuf> {
    let project = kerf_paths::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let key = hex::encode(&Sha256::digest(project.to_string_lossy().as_bytes())[..8]);
    Some(
        kerf_paths::cache_dir()?
            .join("pending-scripts")
            .join(key)
            .join(script.replace(['/', '\\'], "__")),
    )
}

/// Keep `source` as the script `shown` the person is asked to run.
fn pend(directory: &Path, shown: &str, source: &str) -> Result<(), McpError> {
    let failed = |error: String| McpError::new(McpCode::HandlerFailed, error);
    let path = pending(directory, shown)
        .ok_or_else(|| failed("no cache folder to keep the script in".into()))?;
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(|error| failed(error.to_string()))?;
    }
    fs::write(&path, source)
        .map_err(|error| failed(format!("could not keep {}: {error}", path.display())))
}

/// What a person sends in a chat to run a script themself: `/run scripts/<name>.py`.
pub const PERSON_RUNS: &str = "/run";

/// A script a person's chat message asks to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersonRun<'a> {
    /// The file, as they named it.
    pub file: &'a str,
    /// What the file held when it was offered to them, where the message says
    /// ([`person_request`]): it runs only if it still holds that.
    pub held: Option<&'a str>,
}

/// The script a person's chat message asks to run, when it is `/run <file>.py` and nothing
/// else. An agent never sends a person's messages, so this is the person's own yes,
/// whatever mode the chat is in. Any other message, `/run` of something that is no script
/// among them, is for the agent.
pub fn asked_by_person(message: &str) -> Option<PersonRun<'_>> {
    let rest = message.trim().strip_prefix(PERSON_RUNS)?;
    let named = rest.trim();
    if !rest.starts_with(char::is_whitespace) || named.contains(char::is_whitespace) {
        return None;
    }
    let (file, held) = match named.rsplit_once('#') {
        Some((file, held)) => (file, Some(held)),
        None => (named, None),
    };
    file.ends_with(".py").then_some(PersonRun { file, held })
}

/// What the project's `script` holds, shortly: enough to tell that it has changed. One the
/// person is asked to run and has not is read where it waits.
fn held(directory: &Path, script: &str) -> Option<String> {
    let waiting = pending(directory, script).and_then(|path| fs::read(path).ok());
    let bytes = match waiting {
        Some(bytes) => bytes,
        None => fs::read(inside(directory, script).ok()?).ok()?,
    };
    Some(hex::encode(&Sha256::digest(&bytes)[..8]))
}

/// The message that runs the project's `script` as it is now, for a button offered to the
/// person: `/run <script>#<what it holds>`. One changed after it was offered does not run
/// by that button, so what they were shown a name for is what runs.
pub fn person_request(directory: &Path, script: &str) -> Option<String> {
    let held = held(directory, script)?;
    let request = format!("{PERSON_RUNS} {script}#{held}");
    // A name the message would not be read back from gets no button.
    (asked_by_person(&request).map(|asked| asked.file) == Some(script)).then_some(request)
}

/// Run the project's script because its person said to: what `run` answers an agent with,
/// as it would have had the agent been let to run it. `stop` ends it early.
pub fn run_for_person(
    directory: &Path,
    asked: PersonRun<'_>,
    stop: &CancellationToken,
) -> Result<Value, String> {
    let file = asked.file;
    let path = inside(directory, file)?;
    // A script the person was asked to run is kept in the project now that they run it.
    if let Some(waiting) = pending(directory, file)
        && let Ok(source) = fs::read(&waiting)
    {
        let offered = hex::encode(&Sha256::digest(&source)[..8]);
        if asked.held.is_none_or(|held| held == offered) {
            keep(directory, &path, &source)
                .map_err(|error| format!("could not save {file}: {error}"))?;
            let _ = fs::remove_file(&waiting);
        }
    }
    if !path.is_file() {
        return Err(format!("{file} is not a script in the project"));
    }
    if let Some(offered) = asked.held
        && held(directory, file).as_deref() != Some(offered)
    {
        return Err(format!(
            "{file} has changed since it was offered, so it was not run. Read it, then send \
             `{PERSON_RUNS} {file}` to run it as it is now."
        ));
    }
    // The person's own: the `kerf` it calls acts as them.
    execute(
        directory,
        &shown(directory, &path),
        &[],
        None,
        Some(stop),
        &[(super::ACTING_AS, None), (super::ACTING_IN, None)],
    )
    .map_err(|error| error.message)
}

/// Run the script `shown` names from `directory`, in it, and say what it did. It is started
/// with the variables `told` names set, or removed where they have no value: who it acts as
/// ([`super::ACTING_AS`]).
fn execute(
    directory: &Path,
    shown: &str,
    args: &[String],
    timeout_seconds: Option<u64>,
    stop: Option<&CancellationToken>,
    told: &[(&str, Option<String>)],
) -> Result<Value, McpError> {
    let timeout = Duration::from_secs(
        timeout_seconds
            .unwrap_or(DEFAULT_TIMEOUT_SECONDS)
            .clamp(1, MAX_TIMEOUT_SECONDS),
    );
    let started = SystemTime::now();
    let before = seen(directory);
    // It runs in the project folder, so it is named from there: the folder itself may be
    // a relative path, which would be read from inside it otherwise.
    let project = std::path::absolute(directory).unwrap_or_else(|_| directory.to_path_buf());
    let mut command = python_command(Path::new(shown), args, None, Some(&project), None);
    command.current_dir(directory);
    for (name, value) in told {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    // It ends when it is done, when its time is up, or when it is stopped: whichever is first.
    let ending = CancellationToken::new();
    let done = Arc::new(AtomicBool::new(false));
    let timed_out = Arc::new(AtomicBool::new(false));
    let watch = {
        let (ending, done, timed_out) = (ending.clone(), done.clone(), timed_out.clone());
        let stop = stop.cloned();
        let deadline = Instant::now() + timeout;
        thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                if stop.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    return ending.cancel();
                }
                if Instant::now() >= deadline {
                    timed_out.store(true, Ordering::SeqCst);
                    return ending.cancel();
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
    };
    let output = output_cancellable(&mut command, &ending);
    done.store(true, Ordering::SeqCst);
    let _ = watch.join();
    let output = match output {
        Ok(output) => Some(output),
        Err(EngineError::Cancelled) => None,
        Err(error) => {
            return Err(McpError::new(
                McpCode::CapabilityUnavailable,
                format!(
                    "could not start Python (`{}`): {error}. Install Python 3 or set KERF_PYTHON.",
                    command.get_program().to_string_lossy()
                ),
            ))
        }
    };
    let wrote = wrote(directory, &before, started);
    let mut answer = json!({"script": shown, "wrote": wrote});
    match output {
        Some(output) => {
            answer["status"] = json!(if output.status.success() {
                "ran"
            } else {
                "failed"
            });
            answer["exit"] = json!(output.status.code());
            answer["stdout"] = json!(tail(&output.stdout));
            answer["stderr"] = json!(tail(&output.stderr));
        }
        None if !timed_out.load(Ordering::SeqCst) => {
            answer["status"] = json!("stopped");
            answer["error"] = json!("stopped before it ended");
        }
        None => {
            answer["status"] = json!("timedOut");
            answer["error"] = json!(format!(
                "stopped after {}s; raise `timeoutSeconds` (at most {MAX_TIMEOUT_SECONDS}) \
                 or do less in one script",
                timeout.as_secs()
            ));
        }
    }
    Ok(answer)
}

/// FNV-1a of `bytes`, folded to 32 bits: a short name for a script given none, the same for
/// the same source.
fn fnv1a(bytes: &[u8]) -> u32 {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    (hash ^ (hash >> 32)) as u32
}

/// `path` as a result names it: relative to the project, with `/`.
fn shown(directory: &Path, path: &Path) -> String {
    path.strip_prefix(directory)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The file `relative` names inside `directory`; a path that leaves it is refused.
pub(crate) fn inside(directory: &Path, relative: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    let stays = !relative.trim().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if !stays {
        return Err(format!(
            "`file` is a relative path inside the project, not {relative:?}"
        ));
    }
    let joined = directory.join(path);
    // A link in the project may point out of it.
    if let (Ok(real), Ok(root)) = (
        kerf_paths::canonicalize(&joined),
        kerf_paths::canonicalize(directory),
    ) && !real.starts_with(&root)
    {
        return Err(format!("`file` leads outside the project: {relative:?}"));
    }
    Ok(joined)
}

/// The end of what a script printed, as text.
fn tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    if text.len() <= MAX_OUTPUT_BYTES {
        return text.into_owned();
    }
    let mut start = text.len() - MAX_OUTPUT_BYTES;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("… (earlier output left out)\n{}", &text[start..])
}

type Seen = BTreeMap<PathBuf, (u64, Option<SystemTime>)>;

/// The project's files, each with its size and when it was last written.
fn seen(directory: &Path) -> Seen {
    fn walk(folder: &Path, depth: usize, found: &mut Seen) {
        let Ok(entries) = fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            if found.len() >= MAX_SEEN {
                return;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            // Kerf's own state (`.kerf/`, kerfd's journal) is not the script's work.
            let skipped = entry
                .file_name()
                .to_str()
                .is_some_and(|name| UNSEEN.contains(&name) || name.starts_with(".kerf"));
            if skipped {
                continue;
            }
            if kind.is_dir() {
                if depth < MAX_DEPTH {
                    walk(&path, depth + 1, found);
                }
            } else if let Ok(meta) = entry.metadata() {
                found.insert(path, (meta.len(), meta.modified().ok()));
            }
        }
    }
    let mut found = Seen::new();
    walk(directory, 0, &mut found);
    found
}

/// The files that are new or changed since `before`, taken at `started`, as results name
/// them. Where the project has more files than are looked at, the two looks may not be of
/// the same ones, so a file counts only if it was also written since.
fn wrote(directory: &Path, before: &Seen, started: SystemTime) -> Vec<String> {
    let partial = before.len() >= MAX_SEEN;
    let since = started
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(started);
    seen(directory)
        .into_iter()
        .filter(|(path, now)| before.get(path) != Some(now))
        .filter(|(_, (_, modified))| !partial || modified.is_some_and(|at| at >= since))
        .map(|(path, _)| shown(directory, &path))
        .take(MAX_WROTE)
        .collect()
}

/// The checkout this crate was built in (`crates/agent/kerf-tools`, three below it), whose
/// `sdk/python/` holds the SDK when Kerf is run from source.
fn checkout() -> Option<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(3)
}

/// The `kpy` Python package and its backward-compatible `kerf` alias, carried in the program:
/// an installed Kerf has no checkout beside it, and a package no installer remembered to copy is
/// one a script cannot import. A test holds this list to the files of `sdk/python/kpy` and
/// `sdk/python/kerf`.
const SDK_FILES: &[(&str, &str)] = &[
    (
        "kpy/__init__.py",
        include_str!("../../../../sdk/python/kpy/__init__.py"),
    ),
    (
        "kpy/_kernel_catalog.py",
        include_str!("../../../../sdk/python/kpy/_kernel_catalog.py"),
    ),
    (
        "kpy/contract.py",
        include_str!("../../../../sdk/python/kpy/contract.py"),
    ),
    (
        "kpy/glb.py",
        include_str!("../../../../sdk/python/kpy/glb.py"),
    ),
    (
        "kpy/kernel.py",
        include_str!("../../../../sdk/python/kpy/kernel.py"),
    ),
    (
        "kpy/posterior.py",
        include_str!("../../../../sdk/python/kpy/posterior.py"),
    ),
    (
        "kpy/project.py",
        include_str!("../../../../sdk/python/kpy/project.py"),
    ),
    (
        "kpy/solve.py",
        include_str!("../../../../sdk/python/kpy/solve.py"),
    ),
    (
        "kpy/vision.py",
        include_str!("../../../../sdk/python/kpy/vision.py"),
    ),
    (
        "kpy/world.py",
        include_str!("../../../../sdk/python/kpy/world.py"),
    ),
    (
        "kerf/__init__.py",
        include_str!("../../../../sdk/python/kerf/__init__.py"),
    ),
    (
        "kerf/_kernel_catalog.py",
        include_str!("../../../../sdk/python/kerf/_kernel_catalog.py"),
    ),
    (
        "kerf/contract.py",
        include_str!("../../../../sdk/python/kerf/contract.py"),
    ),
    (
        "kerf/glb.py",
        include_str!("../../../../sdk/python/kerf/glb.py"),
    ),
    (
        "kerf/kernel.py",
        include_str!("../../../../sdk/python/kerf/kernel.py"),
    ),
    (
        "kerf/posterior.py",
        include_str!("../../../../sdk/python/kerf/posterior.py"),
    ),
    (
        "kerf/project.py",
        include_str!("../../../../sdk/python/kerf/project.py"),
    ),
    (
        "kerf/solve.py",
        include_str!("../../../../sdk/python/kerf/solve.py"),
    ),
    (
        "kerf/vision.py",
        include_str!("../../../../sdk/python/kerf/vision.py"),
    ),
    (
        "kerf/world.py",
        include_str!("../../../../sdk/python/kerf/world.py"),
    ),
];

/// The folder in `cache` that holds the carried packages (`kpy` and `kerf`), written there once
/// for each version of them: the folder is named by what the files hold, so a newer Kerf writes
/// its own and an older one still running keeps the one it reads.
fn carried_sdk_in(cache: &Path) -> Option<PathBuf> {
    let mut hash = Sha256::new();
    for (rel, source) in SDK_FILES {
        hash.update(rel.as_bytes());
        hash.update([0]);
        hash.update(source.as_bytes());
        hash.update([0]);
    }
    let held = hex::encode(&hash.finalize()[..8]);
    let folder = cache.join("python-sdk").join(&held);
    // Held to what the program carries, not to its length alone: a module changed in the
    // cache is written again, not run.
    let whole = |folder: &Path| {
        SDK_FILES.iter().all(|(rel, source)| {
            fs::read(folder.join(rel)).is_ok_and(|kept| kept == source.as_bytes())
        })
    };
    if whole(&folder) {
        return Some(folder);
    }
    // Written beside it and moved into place, so a script started meanwhile never imports
    // half a package. Its own folder for each writer: two in one program, or a program
    // given the number of one that was stopped, never write into the same one.
    static WRITERS: AtomicU64 = AtomicU64::new(0);
    let making = cache.join("python-sdk").join(format!(
        ".{held}-{}-{}",
        std::process::id(),
        WRITERS.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        if making.exists() {
            fs::remove_dir_all(&making)?;
        }
        fs::create_dir_all(making.join("kpy"))?;
        fs::create_dir_all(making.join("kerf"))?;
        for (rel, source) in SDK_FILES {
            fs::write(making.join(rel), source)?;
        }
        // One left unfinished by a program that was stopped, or changed since; one another
        // program finished meanwhile is kept.
        if folder.exists() && !whole(&folder) {
            fs::remove_dir_all(&folder)?;
        }
        fs::rename(&making, &folder)
    })();
    if written.is_err() {
        let _ = fs::remove_dir_all(&making);
    }
    // Another program may have written it first, or be moving its own into place just now:
    // what counts is that it is there.
    (0..20).find_map(|tried| {
        if tried > 0 {
            thread::sleep(Duration::from_millis(25));
        }
        whole(&folder).then(|| folder.clone())
    })
}

/// The folder that holds the `kpy` (and `kerf` alias) Python packages: `KERF_PYTHON_SDK`, the
/// checkout's `sdk/python/` when Kerf is run from source, one beside or above the running program,
/// the packages the program carries (written to Kerf's cache folder), or `./sdk/python`.
pub fn python_sdk_dir() -> Option<PathBuf> {
    let holds = |folder: PathBuf| {
        (folder.join("kpy").is_dir() || folder.join("kerf").is_dir())
            .then(|| kerf_paths::canonicalize(&folder).unwrap_or(folder))
    };
    if let Some(explicit) = std::env::var_os("KERF_PYTHON_SDK")
        && let Some(found) = holds(PathBuf::from(explicit))
    {
        return Some(found);
    }
    if let Some(found) = checkout().and_then(|root| holds(root.join("sdk/python"))) {
        return Some(found);
    }
    if let Ok(exe) = std::env::current_exe() {
        for above in exe.ancestors().skip(1).take(4) {
            if let Some(found) = holds(above.join("sdk/python")) {
                return Some(found);
            }
        }
    }
    if let Some(found) = kerf_paths::cache_dir().and_then(|cache| carried_sdk_in(&cache)) {
        return Some(found);
    }
    holds(PathBuf::from("sdk/python"))
}

fn venv_python(venv: &Path) -> Option<PathBuf> {
    ["bin/python3", "bin/python", "Scripts/python.exe"]
        .iter()
        .map(|relative| venv.join(relative))
        .find(|candidate| candidate.is_file())
}

/// The Python to run scripts with: `chosen`, `KERF_PYTHON`, the active virtual environment,
/// one in the checkout, then the one on `PATH`.
pub fn python_exe(chosen: Option<&Path>) -> PathBuf {
    if let Some(chosen) = chosen {
        return chosen.to_path_buf();
    }
    let said = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    if let Some(python) = said("KERF_PYTHON") {
        return PathBuf::from(python);
    }
    if let Some(python) = said("VIRTUAL_ENV").and_then(|venv| venv_python(Path::new(&venv))) {
        return python;
    }
    if let Some(root) = checkout() {
        let above = root.parent().map(|parent| parent.join("venv"));
        for venv in [Some(root.join("venv")), Some(root.join(".venv")), above]
            .into_iter()
            .flatten()
        {
            if let Some(python) = venv_python(&venv) {
                return python;
            }
        }
    }
    PathBuf::from(if cfg!(windows) { "python" } else { "python3" })
}

/// The `kerf` program the SDK stages proposals and asks the engine with: the running program
/// when it is `kerf` (`kerf run`), else `KERF_BIN`, else the one beside the running program.
fn kerf_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let name = if cfg!(windows) { "kerf.exe" } else { "kerf" };
    // `kerf run` works with the `kerf` that runs it, whatever the environment names.
    if let Some(exe) = exe
        .as_ref()
        .filter(|exe| exe.file_name().is_some_and(|file| file == name))
    {
        return Some(exe.clone());
    }
    if let Some(named) = std::env::var_os("KERF_BIN").map(PathBuf::from)
        && named.is_file()
    {
        return Some(named);
    }
    let exe = exe?;
    // A test program is in `deps`, one below the programs built with it.
    exe.ancestors()
        .skip(1)
        .take(2)
        .map(|folder| folder.join(name))
        .find(|candidate| candidate.is_file())
}

/// Python running `script` with `args`, the SDK on its `PYTHONPATH`, and told the `kerf`
/// program, the project folder, and kerfd it works with.
pub fn python_command(
    script: &Path,
    args: &[String],
    python: Option<&Path>,
    project: Option<&Path>,
    kerfd: Option<&Path>,
) -> Command {
    // A relative name that starts with `-` would be read by Python as a flag.
    let script = if script.is_relative() && script.to_str().is_some_and(|s| s.starts_with('-')) {
        Path::new(".").join(script)
    } else {
        script.to_path_buf()
    };
    let mut command = Command::new(python_exe(python));
    command.arg(script).args(args);
    if let Some(sdk) = python_sdk_dir() {
        let mut paths = vec![sdk];
        if let Some(existing) = std::env::var_os("PYTHONPATH") {
            paths.extend(std::env::split_paths(&existing).filter(|p| !p.as_os_str().is_empty()));
        }
        if let Ok(joined) = std::env::join_paths(paths) {
            command.env("PYTHONPATH", joined);
        }
    }
    if let Some(kerf) = kerf_bin() {
        command.env("KERF_BIN", kerf);
    }
    if let Some(project) = project {
        command.env("KERF_PROJECT_DIR", OsString::from(project));
    }
    if let Some(kerfd) = kerfd {
        command.env("KERFD_BIN", kerfd);
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An installed Kerf has only what the program carries: it is the whole of
    /// `sdk/python/kpy` and `sdk/python/kerf`, file for file, so a module added there is carried too.
    #[test]
    fn the_program_carries_the_whole_python_package() {
        let cache = tempfile::tempdir().expect("a folder");
        let carried = carried_sdk_in(cache.path()).expect("the package is written");
        let read = |folder: &Path| -> BTreeMap<String, Vec<u8>> {
            fs::read_dir(folder)
                .expect("the package's folder")
                .map(|entry| entry.expect("an entry").path())
                .filter(|path| path.extension().is_some_and(|e| e == "py"))
                .map(|path| {
                    let name = path.file_name().expect("a name").to_string_lossy();
                    (name.into_owned(), fs::read(&path).expect("a module"))
                })
                .collect()
        };
        let sdk_root = checkout().expect("the checkout").join("sdk/python");
        let source_kpy = sdk_root.join("kpy");
        let source_kerf = sdk_root.join("kerf");
        assert_eq!(read(&carried.join("kpy")), read(&source_kpy));
        assert_eq!(read(&carried.join("kerf")), read(&source_kerf));
        // A module changed in the cache is put back as carried, whoever asks and however
        // many at once, and nothing of the writing is left beside it.
        let module = carried.join("kpy/glb.py");
        let changed = fs::read(&module).expect("a module").to_ascii_uppercase();
        fs::write(&module, changed).expect("the module is changed");
        let asked: Vec<_> = (0..8)
            .map(|_| {
                let cache = cache.path().to_path_buf();
                thread::spawn(move || carried_sdk_in(&cache))
            })
            .collect();
        for one in asked {
            assert_eq!(one.join().expect("it answers"), Some(carried.clone()));
        }
        assert_eq!(read(&carried.join("kpy")), read(&source_kpy));
        assert_eq!(read(&carried.join("kerf")), read(&source_kerf));
        let beside: Vec<_> = fs::read_dir(cache.path().join("python-sdk"))
            .expect("the cache")
            .map(|entry| entry.expect("an entry").path())
            .collect();
        assert_eq!(beside, vec![carried]);
    }
}
