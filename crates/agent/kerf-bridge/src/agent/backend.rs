//! The one place a backend is chosen by name. What a backend is, and the agent CLIs that
//! are one, are `kerf-providers`'; Kerf's own loop is [`super::native`].

use super::native::native_agent;
use super::Agent;
use crate::wake::Outbox;
use crate::{AgentSettings, ChatProvider, Shared};
use kerf_providers::{claude_code, codex};
use std::path::Path;
use std::sync::Arc;

/// The agent `settings` asks for, opened on the project in `directory`: the one place a
/// backend is chosen by name. Kerf's own is the one for a chat on Kerf's cloud, and for a
/// provider that is no program of the person's own.
pub(super) fn open(
    shared: &Arc<Shared>,
    directory: &Path,
    binary: &Path,
    settings: &AgentSettings,
    tx: &Outbox,
) -> Result<Agent, String> {
    let own = |provider| !settings.cloud && settings.provider == Some(provider);
    Ok(if own(ChatProvider::ClaudeCode) {
        Box::new(claude_code::ClaudeCodeSession::new(
            directory,
            binary,
            settings.model.clone(),
        )?)
    } else if own(ChatProvider::Codex) {
        Box::new(codex::CodexSession::new(
            directory,
            binary,
            settings.model.clone(),
        )?)
    } else {
        Box::new(native_agent(shared, directory, binary, settings, tx)?)
    })
}
