//! What `kerf` does where an agent's script runs it, told the agent by `KERF_ACTING_AS`
//! ([`kerf_tools::ACTING_AS`]).
//!
//! Every command is classed here by a match that names each one and has no catch-all, so
//! a command added later is classed before it builds:
//! - one that changes nothing runs as it does for the person;
//! - one that checks the agent itself runs too: it decides, stages or edits through kerfd in
//!   the agent's session and mode, or through the agent's own tools, or it starts a script
//!   that inherits the same variables;
//! - one that writes files writes one inside a project only where a tool may write it
//!   ([`kerf_tools::check_output`]): the project the file lies in, by where it really is, the
//!   project the command works on, and the one the script was started in; and never a link,
//!   nor a file with another name, wherever it is;
//! - and what only the person does (a direct write of the document, the history, the remote,
//!   a making that may spend their money, a session or the editor of their own) is refused
//!   with `PERMISSIONS`.
//!
//! This binds the `kerf` a script starts with the variables it inherits. A script runs as
//! the person's own user: one that drops the variables, or speaks to kerfd itself, has the
//! person's authority, which is why running scripts is a permission the person grants.

use crate::direct::WorldAction;
use crate::posterior::PosteriorAction;
use crate::{Args, CacheAction, Command, ContractPart, PresetAction};
use anyhow::Result;
use std::path::{Component, Path, PathBuf};

/// The most label maps `world segment` writes (`kerf-solve`'s `MOST_FRAMES`).
const MOST_LABEL_MAPS: usize = 24;

/// How a command is let run where an agent's script runs it.
enum Class {
    /// Changes nothing: it reads and prints.
    Reads,
    /// Checks the agent itself, as the agent's tool does.
    Gated,
    /// Writes these files and folders, and nothing kerfd keeps; `of` is the project the
    /// command works on, where it names one.
    Writes {
        outputs: Vec<PathBuf>,
        of: Vec<PathBuf>,
    },
    /// What only the person does.
    Refused(&'static str),
}

/// Writes `outputs`, for the project named by `of`.
fn writes<'a>(
    outputs: impl IntoIterator<Item = &'a Path>,
    of: impl IntoIterator<Item = &'a Path>,
) -> Class {
    Class::Writes {
        outputs: outputs.into_iter().map(Path::to_path_buf).collect(),
        of: of.into_iter().map(Path::to_path_buf).collect(),
    }
}

/// `requested` is the project folder named (`--dir`, `KERF_PROJECT_DIR`), where one is.
fn class(command: Option<&Command>, requested: Option<&Path>) -> Class {
    use Class::{Gated, Reads, Refused};
    let here = || {
        requested
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let Some(command) = command else {
        return Refused(
            "starts a session, the editor or a media import of the person's own, which only \
             the person does",
        );
    };
    match command {
        Command::Preset { action } => match action {
            PresetAction::List | PresetAction::Show { .. } => Reads,
            // Through the agent's own tools, as its `tx` would.
            PresetAction::Save { .. } | PresetAction::Apply { .. } => Gated,
        },
        Command::New(_) => Refused("makes a project, and a repository, which only the person does"),
        Command::Sync { .. } => {
            Refused("commits, merges and pushes the project's history, which only the person does")
        }
        Command::Make { .. } => Refused(
            "runs a making, which may spend the person's money; an agent makes takes with \
             its `produce` tool, under the person's limits",
        ),
        Command::Takes { choose: None, .. } | Command::Shots | Command::Proposals { .. } => Reads,
        Command::Takes {
            choose: Some(_), ..
        } => Refused(
            "changes which take a media is, in the person's name, without a proposal; an \
             agent proposes it with `tx`",
        ),
        Command::Carry { .. } => Refused(
            "writes a recipe into the document in the person's name, without a proposal; an \
             agent proposes it with `tx`",
        ),
        Command::Load { .. } => {
            Refused("takes the file on disk as the project, which only the person does")
        }
        Command::Accept { .. } | Command::Reject { .. } => Gated,
        Command::Export { target, out, .. } => match out {
            Some(out) => writes(
                [out.as_path()],
                target.as_deref().into_iter().chain(requested),
            ),
            None => writes(target.as_deref(), requested),
        },
        Command::Frame(frame) => writes(
            [frame.out.as_path()],
            frame.project.as_deref().into_iter().chain(requested),
        ),
        Command::Render(render) => writes(
            [render.out.as_path()],
            render.project.as_deref().into_iter().chain(requested),
        ),
        Command::Bundle(bundle) => writes(
            [bundle.out.as_path()],
            bundle.project.as_deref().into_iter().chain(requested),
        ),
        Command::Check { fix: true, .. } => {
            Refused("`--fix` writes the document directly; an agent proposes a change with `tx`")
        }
        Command::Check { fix: false, .. }
        | Command::Inspect(_)
        | Command::Loudness { .. }
        | Command::Qc { .. }
        | Command::Catalog(_) => Reads,
        // Into the derived cache of the project `--dir` names, else Kerf's own.
        Command::Index { .. } => match requested {
            Some(dir) => Class::Writes {
                outputs: vec![dir.join(".kerf/cache/derived")],
                of: vec![dir.to_path_buf()],
            },
            None => Reads,
        },
        Command::Edit(edit) if edit.propose => Gated,
        Command::Edit(edit) if edit.dry_run => Reads,
        Command::Edit(_) => {
            Refused("writes the document directly; `--propose` stages it as the agent's proposal")
        }
        // The files a spec names are the script's own to name; a spec is not read here.
        Command::Picture { .. } | Command::Scene { .. } => writes([], requested),
        Command::World(world) => match &world.action {
            WorldAction::Track { .. } | WorldAction::Sheet { .. } => Reads,
            // Its folder as the command finds it (`kerf-solve`'s `segment_video_layers`), and
            // every label map it may write there.
            WorldAction::Segment { video, out_dir, .. } => {
                let base = here();
                let folder = match out_dir {
                    Some(folder) if folder.is_absolute() => folder.clone(),
                    Some(folder) => base.join(folder),
                    None => base.join(format!(
                        "{}_segment",
                        video.file_stem().unwrap_or_default().to_string_lossy()
                    )),
                };
                let mut outputs = vec![folder.clone()];
                for index in 0..MOST_LABEL_MAPS {
                    let map = folder.join(format!("labels_{index:04}.u8"));
                    outputs.push(map.with_extension("png"));
                    outputs.push(map);
                }
                Class::Writes {
                    outputs,
                    of: vec![base],
                }
            }
        },
        // Through the agent's own tools.
        Command::Look { .. } => Gated,
        // The script it starts inherits the variables.
        Command::Run(_) => Gated,
        Command::Contract { part } => match part {
            None | Some(ContractPart::Kernel { out: None, .. }) => Reads,
            Some(ContractPart::Kernel { out: Some(out), .. }) => writes([out.as_path()], requested),
        },
        // Each command it answers is classed as this one is.
        Command::Worker => Gated,
        Command::Cache {
            action: CacheAction::Clean,
        } => Refused("clears Kerf's caches, which are the person's"),
        Command::Posterior { action } => match action {
            PosteriorAction::Contract | PosteriorAction::Inspect { .. } => Reads,
            PosteriorAction::Pack { out, project, .. } => writes(
                [out.as_path()],
                [project.as_path()].into_iter().chain(requested),
            ),
            PosteriorAction::Check { .. } | PosteriorAction::Probe { .. } => Refused(
                "asks a render model's provider with the person's credentials, which only the \
                 person does",
            ),
        },
    }
}

/// Whether this command may run as `KERF_ACTING_AS` tells: always where the person runs it;
/// where an agent's script does, as [`class`] says. `requested` is the project folder named
/// (`--dir`, `KERF_PROJECT_DIR`), where one is.
pub(crate) fn may_run(args: &Args, requested: Option<&Path>) -> Result<()> {
    let Some(agent) = crate::acting()? else {
        return Ok(());
    };
    match class(args.command.as_ref(), requested) {
        Class::Reads | Class::Gated => Ok(()),
        Class::Refused(why) => Err(crate::coded(
            "PERMISSIONS",
            format!(
                "`{}` {why}; a script {} runs acts as that agent and no more",
                said(args),
                agent.name
            ),
        )),
        Class::Writes { outputs, of } => {
            // The projects a file it writes is checked against, besides the one it lies in:
            // the one the command works on, and the one the script was started in.
            let mut projects: Vec<PathBuf> = of
                .iter()
                .map(|named| {
                    if named.is_dir() {
                        named.as_path()
                    } else {
                        named.parent().unwrap_or(named)
                    }
                })
                .filter_map(|folder| kerf_paths::canonicalize(folder).ok())
                .filter(|folder| folder.join("project.kerf").is_file())
                .collect();
            if let Some(started_in) = std::env::var_os(kerf_tools::ACTING_IN)
                .and_then(|folder| kerf_paths::canonicalize(PathBuf::from(folder)).ok())
            {
                projects.push(started_in);
            }
            for output in outputs {
                written_where_a_tool_may(&output, &projects)?;
            }
            Ok(())
        }
    }
}

/// The command as it was asked for: `kerf` and its name.
fn said(args: &Args) -> String {
    match &args.command {
        Some(command) => format!(
            "kerf {}",
            format!("{command:?}")
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or_default()
                .to_lowercase()
        ),
        None => "kerf".to_owned(),
    }
}

fn refused(why: String) -> anyhow::Error {
    crate::coded(
        "PERMISSIONS",
        format!("{why}; a script an agent runs writes in a project only where its tools may"),
    )
}

/// Refuse a file or folder `path` a command writes where no tool of the agent may: one that is
/// a link, or a file with another name (a hard link), wherever it is, since what is written
/// there lands where it leads; and, inside a project (the nearest folders above it, as the
/// system finds them, that hold a `project.kerf`, and each of `projects`), one that is no place
/// a tool may write in that project. Only a file in no project is the script's own. A name
/// that is not UTF-8, or that climbs out of a folder (`..`), is refused: neither can be told.
fn written_where_a_tool_may(path: &Path, projects: &[PathBuf]) -> Result<()> {
    let shown = path.display();
    if path.to_str().is_none() {
        return Err(refused(format!("`{shown}` is no name written in UTF-8")));
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(refused(format!(
            "`{shown}` climbs out of a folder with `..`"
        )));
    }
    let named = std::path::absolute(path)?;
    if let Ok(meta) = std::fs::symlink_metadata(&named) {
        if meta.file_type().is_symlink() {
            return Err(refused(format!("`{shown}` is a link")));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.file_type().is_file() && meta.nlink() > 1 {
                return Err(refused(format!(
                    "`{shown}` has another name as well (a hard link)"
                )));
            }
        }
    }
    let (Some(parent), Some(name)) = (named.parent(), named.file_name()) else {
        return Ok(());
    };
    // The deepest folder of it that is there, as the system reads it, and the rest of it.
    let mut there = parent.to_path_buf();
    let mut rest = vec![name.to_owned()];
    let real_there = loop {
        if let Ok(real) = kerf_paths::canonicalize(&there) {
            break real;
        }
        // A link that leads nowhere yet: what is made through it lands where it leads.
        if std::fs::symlink_metadata(&there).is_ok() {
            return Err(refused(format!(
                "`{shown}` goes through `{}`, a link that leads nowhere",
                there.display()
            )));
        }
        match (there.file_name(), there.parent()) {
            (Some(part), Some(up)) => {
                rest.push(part.to_owned());
                there = up.to_path_buf();
            }
            _ => return Err(refused(format!("`{shown}` cannot be told where it is"))),
        }
    };
    let mut real = real_there.clone();
    for part in rest.iter().rev() {
        real.push(part);
    }
    // Every folder above it that holds a project, and the projects named.
    let mut within: Vec<PathBuf> = real_there
        .ancestors()
        .filter(|folder| folder.join("project.kerf").is_file())
        .map(Path::to_path_buf)
        .collect();
    within.extend(projects.iter().cloned());
    for project in &within {
        let Ok(inside) = real.strip_prefix(project) else {
            continue;
        };
        let Some(relative) = inside.to_str() else {
            return Err(refused(format!("`{shown}` is no name written in UTF-8")));
        };
        let relative = relative.replace('\\', "/");
        kerf_tools::check_output(project, &relative).map_err(refused)?;
    }
    Ok(())
}
