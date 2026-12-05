//! The agent sessions behind the editor's conversations, one for each, as a
//! coding agent keeps a session per thread.
//!
//! Going back to a conversation goes on with its own session: the agent has
//! what it looked at, the frames it saw and the proposals it made, not a
//! summary of the words. A few stay open at once ([`MOST_OPEN`]); the one
//! used longest ago is kept and closed to make room. Each is kept beside
//! its conversation when a turn ends, so the next launch goes on from it:
//! Kerf's own agent as its transcript (`.kerf/conversations/sessions/<id>.json`),
//! Claude Code as its own session's id, which the conversation's file holds
//! and `--resume` takes.

use crate::conversations::{self, Store};
use crate::{Agent, AgentSettings};
use std::path::{Path, PathBuf};

/// The most sessions open at once.
pub(crate) const MOST_OPEN: usize = 4;

/// Where Kerf's own agent's transcripts are kept, in the conversations' folder.
const FOLDER: &str = "sessions";

/// How a turn's session came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opened {
    /// It was open: it has everything said so far.
    Continued,
    /// It was kept, and goes on from where it was.
    Restored,
    /// Nothing was kept of it: it hears the conversation's words first.
    New,
}

struct Open {
    conversation: String,
    settings: AgentSettings,
    agent: Agent,
    used: u64,
}

/// Whether `id` reads as a session's id (Claude Code's and Codex's are UUIDs) and not as
/// anything else a command line takes.
fn session_id(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) struct Sessions {
    store: Store,
    folder: PathBuf,
    open: Vec<Open>,
    clock: u64,
    /// The kept sessions (Claude Code's and Codex's ids) that no longer go on: a
    /// conversation's file still names one until a turn ends, and it is not gone back to.
    forgotten: Vec<String>,
}

impl Sessions {
    pub(crate) fn of(project: &Path) -> Self {
        Self {
            store: Store::of(project),
            folder: transcripts(project),
            open: Vec::new(),
            clock: 0,
            forgotten: Vec::new(),
        }
    }

    fn transcript(&self, conversation: &str) -> Option<PathBuf> {
        conversations::valid_id(conversation)
            .then(|| self.folder.join(format!("{conversation}.json")))
    }

    /// The session for `conversation` with `settings`: the open one, or one
    /// `open` makes, gone on from what was kept of it where anything was.
    pub(crate) fn get(
        &mut self,
        conversation: &str,
        settings: &AgentSettings,
        open: impl FnOnce() -> Result<Agent, String>,
    ) -> Result<(&mut Agent, Opened), String> {
        self.clock += 1;
        let clock = self.clock;
        if let Some(index) = self
            .open
            .iter()
            .position(|open| open.conversation == conversation)
        {
            if &self.open[index].settings == settings {
                let open = &mut self.open[index];
                open.used = clock;
                return Ok((&mut open.agent, Opened::Continued));
            }
            // Another model or provider: what this one knows is kept, and the
            // new one goes on from it.
            let closing = self.open.remove(index);
            self.keep(&closing);
        }
        let mut agent = open()?;
        let opened = self.restore(conversation, &mut agent);
        if self.open.len() >= MOST_OPEN
            && let Some(index) = self
                .open
                .iter()
                .enumerate()
                .min_by_key(|(_, open)| open.used)
                .map(|(index, _)| index)
        {
            let closing = self.open.remove(index);
            self.keep(&closing);
        }
        self.open.push(Open {
            conversation: conversation.to_owned(),
            settings: settings.clone(),
            agent,
            used: clock,
        });
        let open = self
            .open
            .last_mut()
            .expect("an Open was pushed on the line before");
        Ok((&mut open.agent, opened))
    }

    /// Go on in `agent` from what was kept of `conversation`.
    fn restore(&self, conversation: &str, agent: &mut Agent) -> Opened {
        let kept = self
            .store
            .load(conversation)
            .and_then(|kept| kept.claude_session)
            .filter(|id| !self.forgotten.contains(id))
            // The file is the project's, which may be another's: an id goes on a command
            // line, where one that reads as a flag would be taken for one.
            .filter(|id| session_id(id.strip_prefix(CODEX).unwrap_or(id)));
        match agent {
            Agent::Native(session, _) => match self.transcript(conversation) {
                Some(path) if path.is_file() && session.restore(&path).is_ok() => Opened::Restored,
                _ => Opened::New,
            },
            Agent::ClaudeCode(session) => match kept.filter(|id| !id.starts_with(CODEX)) {
                Some(id) => {
                    session.resume(id);
                    Opened::Restored
                }
                None => Opened::New,
            },
            Agent::Codex(session) => {
                match kept.and_then(|id| id.strip_prefix(CODEX).map(str::to_owned)) {
                    Some(id) => {
                        session.resume(id);
                        Opened::Restored
                    }
                    None => Opened::New,
                }
            }
        }
    }

    /// Open `conversation` afresh, forgetting what was kept of its session:
    /// for a kept session that no longer goes on.
    pub(crate) fn forget(&mut self, conversation: &str) {
        self.open.retain(|open| open.conversation != conversation);
        if let Some(id) = self
            .store
            .load(conversation)
            .and_then(|kept| kept.claude_session)
            && !self.forgotten.contains(&id)
        {
            self.forgotten.push(id);
        }
        if let Some(path) = self.transcript(conversation) {
            // None kept is as forgotten. One that stays is restored next time, and fails again.
            if let Err(error) = std::fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!("{} was not forgotten: {error}", path.display());
            }
        }
    }

    /// Keep what `conversation`'s session knows, at the end of its turn:
    /// Kerf's agent's transcript, or Claude Code's session id, which the
    /// conversation's file holds.
    pub(crate) fn kept(&self, conversation: &str) -> Option<String> {
        let open = self
            .open
            .iter()
            .find(|open| open.conversation == conversation)?;
        self.keep(open)
    }

    fn keep(&self, open: &Open) -> Option<String> {
        // A conversation deleted meanwhile is not written again.
        self.store.load(&open.conversation)?;
        match &open.agent {
            Agent::Native(session, _) => {
                if session.message_count() > 0
                    && let Some(path) = self.transcript(&open.conversation)
                    && let Err(error) = session.keep(&path)
                {
                    log::warn!(
                        "conversation {} goes on afresh next time: its transcript was \
                                 not kept: {error}",
                        open.conversation
                    );
                }
                None
            }
            Agent::ClaudeCode(session) => session.session().map(str::to_owned),
            Agent::Codex(session) => session.session().map(|id| format!("{CODEX}{id}")),
        }
    }
}

/// What begins the id kept of a Codex thread, in the place a Claude Code session's is kept:
/// a conversation goes on with the one it was had with, and afresh with the other.
const CODEX: &str = "codex:";

/// Where a project's agent transcripts are kept.
pub(crate) fn transcripts(project: &Path) -> PathBuf {
    project.join(conversations::FOLDER).join(FOLDER)
}

/// Remove what was kept of `conversation`'s session, with the conversation.
pub(crate) fn remove(project: &Path, conversation: &str) {
    if conversations::valid_id(conversation) {
        // A conversation with Claude Code keeps no transcript, and one left over is never read.
        let _ = std::fs::remove_file(transcripts(project).join(format!("{conversation}.json")));
    }
}
