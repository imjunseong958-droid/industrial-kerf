//! What `kerf` does where an agent's script runs it, told the agent by `KERF_ACTING_AS`
//! ([`kerf_tools::ACTING_AS`]).
//!
//! Every command is classed here by a match that names each one and has no catch-all, so
//! a command added later is classed before it builds:
//! - one that changes nothing runs as it does for the person;
//! - one that checks the agent itself runs too: it decides, stages or edits through kerfd in
//!   the agent's session and mode, or through the agent's own tools, or it starts a script
//!   that inherits the same variables;
//! - one that writes the files it is named writes one inside the project only where a tool
//!   may write it ([`kerf_tools::check_output`]);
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
use std::path::{Path, PathBuf};

/// How a command is let run where an agent's script runs it.
enum Class<'a> {
    /// Changes nothing: it reads and prints.
    Reads,
    /// Checks the agent itself, as the agent's tool does.
    Gated,
    /// Writes the files it is named, and nothing kerfd keeps.
    Writes(Vec<&'a Path>),
    /// What only the person does.
    Refused(&'static str),
}

fn class(command: Option<&Command>) -> Class<'_> {
    use Class::{Gated, Reads, Refused, Writes};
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
        Command::Export { target, out, .. } => {
            Writes(out.as_deref().or(target.as_deref()).into_iter().collect())
        }
        Command::Frame(frame) => Writes(vec![&frame.out]),
        Command::Render(render) => Writes(vec![&render.out]),
        Command::Bundle(bundle) => Writes(vec![&bundle.out]),
        Command::Check { fix: true, .. } => {
            Refused("`--fix` writes the document directly; an agent proposes a change with `tx`")
        }
        Command::Check { fix: false, .. }
        | Command::Inspect(_)
        | Command::Loudness { .. }
        | Command::Index { .. }
        | Command::Qc { .. }
        | Command::Catalog(_) => Reads,
        Command::Edit(edit) if edit.propose => Gated,
        Command::Edit(edit) if edit.dry_run => Reads,
        Command::Edit(_) => {
            Refused("writes the document directly; `--propose` stages it as the agent's proposal")
        }
        // The files a spec names are the script's own to name; a spec is not read here.
        Command::Picture { .. } | Command::Scene { .. } => Writes(Vec::new()),
        Command::World(world) => match &world.action {
            WorldAction::Track { .. } | WorldAction::Sheet { .. } => Reads,
            WorldAction::Segment { out_dir, .. } => {
                Writes(out_dir.as_deref().into_iter().collect())
            }
        },
        // Through the agent's own tools.
        Command::Look { .. } => Gated,
        // The script it starts inherits the variables.
        Command::Run(_) => Gated,
        Command::Contract { part } => match part {
            None | Some(ContractPart::Kernel { out: None, .. }) => Reads,
            Some(ContractPart::Kernel { out: Some(out), .. }) => Writes(vec![out]),
        },
        // Each command it answers is classed as this one is.
        Command::Worker => Gated,
        Command::Cache {
            action: CacheAction::Clean,
        } => Refused("clears Kerf's caches, which are the person's"),
        Command::Posterior { action } => match action {
            PosteriorAction::Contract | PosteriorAction::Inspect { .. } => Reads,
            PosteriorAction::Pack { out, .. } => Writes(vec![out]),
            PosteriorAction::Check { .. } | PosteriorAction::Probe { .. } => Refused(
                "asks a render model's provider with the person's credentials, which only the \
                 person does",
            ),
        },
    }
}

/// Whether this command may run as `KERF_ACTING_AS` tells: always where the person runs it;
/// where an agent's script does, as [`class`] says. `requested` is the project folder named
/// (`--dir`), else the current folder is.
pub(crate) fn may_run(args: &Args, requested: Option<&Path>) -> Result<()> {
    let Some(agent) = crate::acting()? else {
        return Ok(());
    };
    match class(args.command.as_ref()) {
        Class::Reads | Class::Gated => Ok(()),
        Class::Refused(why) => Err(crate::coded(
            "PERMISSIONS",
            format!(
                "`{}` {why}; a script {} runs acts as that agent and no more",
                said(args),
                agent.name
            ),
        )),
        Class::Writes(paths) => {
            let folder = requested
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            for path in paths {
                written_where_a_tool_may(&folder, path)?;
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

/// Refuse a file `path` that lies inside the project in `folder` where no tool may write.
/// A file outside the project, or a folder with no project in it, is the script's own.
fn written_where_a_tool_may(folder: &Path, path: &Path) -> Result<()> {
    let Ok(project) = kerf_paths::canonicalize(folder) else {
        return Ok(());
    };
    if !project.join("project.kerf").is_file() {
        return Ok(());
    }
    let named = std::path::absolute(path)?;
    let (Some(parent), Some(name)) = (named.parent(), named.file_name()) else {
        return Ok(());
    };
    // The deepest folder of it that is there, as the system reads it, and the rest of it.
    let mut there = parent.to_path_buf();
    let mut rest = vec![name.to_owned()];
    let real = loop {
        if let Ok(real) = kerf_paths::canonicalize(&there) {
            break real;
        }
        match (there.file_name(), there.parent()) {
            (Some(part), Some(up)) => {
                rest.push(part.to_owned());
                there = up.to_path_buf();
            }
            _ => return Ok(()),
        }
    };
    let Ok(inside) = real.strip_prefix(&project) else {
        return Ok(());
    };
    let mut relative = inside.to_path_buf();
    for part in rest.iter().rev() {
        relative.push(part);
    }
    let relative = relative.to_string_lossy().replace('\\', "/");
    kerf_tools::check_output(&project, &relative).map_err(|error| {
        crate::coded(
            "PERMISSIONS",
            format!(
                "{error}; a script an agent runs writes in the project only where its tools may"
            ),
        )
    })?;
    Ok(())
}
