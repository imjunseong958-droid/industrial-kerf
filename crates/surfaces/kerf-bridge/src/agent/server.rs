//! Kerf's MCP server as the programs run as a chat's agent are told of it: its name, and
//! its tools by name. The tools themselves are `kerf_mcp::harness::TOOL_NAMES`; nothing
//! here or in a backend lists them again.

use kerf_mcp::harness::TOOL_NAMES;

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
