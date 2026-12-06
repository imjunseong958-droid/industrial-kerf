//! Kerf's MCP server as the programs run as a chat's agent are told of it: its name,
//! the program that serves it, and its tools by name. The tools themselves are
//! `kerf_mcp::harness::TOOL_NAMES`; nothing here or in a backend lists them again.

use crate::collab::program_path;
use kerf_mcp::harness::TOOL_NAMES;
use std::path::{Path, PathBuf};

/// The name the server goes by in a program's configuration.
pub(crate) const NAME: &str = "kerf";

/// What Claude Code puts before the name of each of the server's tools.
pub(crate) const CLAUDE_PREFIX: &str = "mcp__kerf__";

/// Every way Claude Code's versions name the server's tools for `--allowedTools`: the
/// server, a wildcard, and each tool by its qualified name, so that none is held back by
/// a version that reads only one of the three.
pub(crate) fn claude_allowlist() -> String {
    let mut names = vec!["mcp__kerf".to_owned(), format!("{CLAUDE_PREFIX}*")];
    names.extend(
        TOOL_NAMES
            .iter()
            .map(|tool| format!("{CLAUDE_PREFIX}{tool}")),
    );
    names.join(",")
}

/// The tools as a guide written for an agent lists them: `look, edit, render, make, run`.
pub(crate) fn tools_said() -> String {
    TOOL_NAMES.join(", ")
}

/// The program that serves Kerf's tools over MCP, and what it is given before `--dir`.
pub(crate) struct McpProgram {
    pub(crate) program: PathBuf,
    pub(crate) args: &'static [&'static str],
}

impl McpProgram {
    /// The program `path` names, given nothing before `--dir`.
    #[cfg(test)]
    pub(crate) fn named(path: &str) -> Self {
        Self {
            program: path.into(),
            args: &[],
        }
    }
}

/// The editor's argument that has it serve Kerf's tools as `kerf-mcp` does, without a window:
/// `kerf-editor --serve-mcp --dir <project>`, which [`serve_mcp`](crate::serve_mcp) answers.
pub const SERVE_MCP: &str = "--serve-mcp";

/// `KERF_MCP_BIN`, then `kerf-mcp` beside kerfd, then beside this program, then the editor
/// itself, which serves the same tools: a `kerf-mcp` that was never built, or that is not
/// where kerfd is, does not keep a program from them.
pub(crate) fn find_kerf_mcp(kerfd: &Path) -> Option<McpProgram> {
    let program = std::env::current_exe().ok();
    mcp_program(
        std::env::var_os("KERF_MCP_BIN").map(PathBuf::from),
        program_path(kerfd, std::env::var_os("PATH").as_deref()).as_deref(),
        program.as_deref(),
    )
}

fn mcp_program(
    named: Option<PathBuf>,
    kerfd: Option<&Path>,
    program: Option<&Path>,
) -> Option<McpProgram> {
    if let Some(named) = named.filter(|path| !path.as_os_str().is_empty()) {
        return Some(McpProgram {
            program: named,
            args: &[],
        });
    }
    let name = if cfg!(windows) {
        "kerf-mcp.exe"
    } else {
        "kerf-mcp"
    };
    let beside = [kerfd, program]
        .into_iter()
        .flatten()
        .filter_map(|path| Some(path.parent()?.join(name)))
        .find(|path| path.is_file());
    if let Some(beside) = beside {
        return Some(McpProgram {
            program: beside,
            args: &[],
        });
    }
    // Only the editor reads the argument: a test's program, or another that loads this
    // library, is not one to run as a server.
    let editor =
        program.filter(|path| path.file_stem().is_some_and(|stem| stem == "kerf-editor"))?;
    Some(McpProgram {
        program: editor.to_owned(),
        args: &[SERVE_MCP],
    })
}
