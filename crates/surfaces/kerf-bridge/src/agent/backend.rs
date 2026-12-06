//! What every agent behind a chat is to the bridge: Kerf's own loop on a model API, Claude
//! Code, Codex, and whichever comes next.
//!
//! A turn is run the same way on each. Where they differ is declared here, once, as what a
//! backend can do ([`Capabilities`]) and what it hands the bridge to stop and steer it by,
//! and not asked of it by name where a turn is run: a new backend answers these and nothing
//! else is taught about it.

use super::{chosen_permissions, Abort, Steer};
use crate::{claude_code, codex};
use kerf_agent::{AgentEvent, AgentSession};
use kerf_mcp::permissions::Mode;
use kerf_mcp::KerfMcpRouter;
use std::path::Path;

/// What a backend can do, for the bridge to go by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Capabilities {
    /// What its context is counted in: the model's `tokens` where the backend says how many
    /// a request read, or Kerf's own `units` of its input allowance.
    pub(crate) context_unit: &'static str,
}

/// Which program a session kept by a conversation is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
    ClaudeCode,
    Codex,
}

/// A backend's own name for its session or thread, as a conversation keeps it: never the
/// conversation's id, which is Kerf's, and only ever handed back to the backend it is of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderRef {
    driver: Driver,
    id: String,
}

/// What begins a kept Codex thread's id. A Claude Code session's has nothing before it, as
/// it was kept before there was another.
const CODEX: &str = "codex:";

impl ProviderRef {
    /// The ref `kept` writes, if it is one. The file is the project's, which may be
    /// another's: an id goes on a command line, where one that reads as a flag would be
    /// taken for one.
    pub(crate) fn read(kept: &str) -> Option<Self> {
        let (driver, id) = match kept.strip_prefix(CODEX) {
            Some(id) => (Driver::Codex, id),
            None => (Driver::ClaudeCode, kept),
        };
        let plain = id.len() <= 128
            && id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        plain.then(|| Self {
            driver,
            id: id.to_owned(),
        })
    }

    /// As a conversation's file keeps it.
    pub(crate) fn written(&self) -> String {
        match self.driver {
            Driver::ClaudeCode => self.id.clone(),
            Driver::Codex => format!("{CODEX}{}", self.id),
        }
    }

    fn of(driver: Driver, id: Option<&str>) -> Option<Self> {
        id.map(|id| Self {
            driver,
            id: id.to_owned(),
        })
    }
}

/// An agent behind a chat.
pub(crate) trait Backend {
    fn capabilities(&self) -> Capabilities;

    /// What stops its turn.
    fn abort_handle(&self) -> Abort;

    /// What takes something said while its turn runs.
    fn steer_handle(&self) -> Steer;

    /// What the next turn may do without asking: the mode the person chose in the editor,
    /// or their own file's with none. The session goes on, so a change of mode keeps what
    /// the agent knows of the conversation.
    fn set_permissions(&mut self, mode: Option<Mode>);

    /// One turn: `text` goes to the agent, and what it does comes back as events.
    fn run_with_events(
        &mut self,
        text: &str,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), String>;

    /// Go on from what was kept of a conversation: its `kept` session where that is this
    /// backend's, or the transcript at `transcript`. Whether it does go on from it.
    fn restore(&mut self, kept: Option<&ProviderRef>, transcript: Option<&Path>) -> bool;

    /// Keep what the session knows, at the end of a turn: in `transcript`, or as the ref
    /// given back for the conversation's file to hold.
    fn keep(&self, transcript: Option<&Path>) -> Result<Option<ProviderRef>, String>;
}

/// Kerf's own loop on a model API, with the router its tools run on.
pub(super) struct Native(pub(super) Box<AgentSession>, pub(super) KerfMcpRouter);

impl Backend for Native {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            context_unit: "units",
        }
    }

    fn abort_handle(&self) -> Abort {
        Abort::Flag(self.0.abort_handle())
    }

    fn steer_handle(&self) -> Steer {
        Steer::BetweenSteps(self.0.steer_handle())
    }

    fn set_permissions(&mut self, mode: Option<Mode>) {
        self.1.set_permissions(mode.map(chosen_permissions));
    }

    fn run_with_events(
        &mut self,
        text: &str,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), String> {
        self.0
            .run_with_events(text, emit)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn restore(&mut self, _kept: Option<&ProviderRef>, transcript: Option<&Path>) -> bool {
        transcript.is_some_and(|path| path.is_file() && self.0.restore(path).is_ok())
    }

    fn keep(&self, transcript: Option<&Path>) -> Result<Option<ProviderRef>, String> {
        if self.0.message_count() > 0
            && let Some(path) = transcript
        {
            self.0.keep(path).map_err(|error| error.to_string())?;
        }
        Ok(None)
    }
}

impl Backend for claude_code::ClaudeCodeSession {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            context_unit: "tokens",
        }
    }

    fn abort_handle(&self) -> Abort {
        Abort::Sidecar(claude_code::ClaudeCodeSession::abort_handle(self))
    }

    fn steer_handle(&self) -> Steer {
        Steer::Live(claude_code::ClaudeCodeSession::steer_handle(self))
    }

    fn set_permissions(&mut self, mode: Option<Mode>) {
        claude_code::ClaudeCodeSession::set_permissions(self, mode);
    }

    fn run_with_events(
        &mut self,
        text: &str,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), String> {
        claude_code::ClaudeCodeSession::run_with_events(self, text, emit)
    }

    fn restore(&mut self, kept: Option<&ProviderRef>, _transcript: Option<&Path>) -> bool {
        match kept.filter(|kept| kept.driver == Driver::ClaudeCode) {
            Some(kept) => {
                self.resume(kept.id.clone());
                true
            }
            None => false,
        }
    }

    fn keep(&self, _transcript: Option<&Path>) -> Result<Option<ProviderRef>, String> {
        Ok(ProviderRef::of(Driver::ClaudeCode, self.session()))
    }
}

impl Backend for codex::CodexSession {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            context_unit: "tokens",
        }
    }

    fn abort_handle(&self) -> Abort {
        Abort::Sidecar(codex::CodexSession::abort_handle(self))
    }

    fn steer_handle(&self) -> Steer {
        Steer::NextTurn
    }

    fn set_permissions(&mut self, mode: Option<Mode>) {
        codex::CodexSession::set_permissions(self, mode);
    }

    fn run_with_events(
        &mut self,
        text: &str,
        emit: &mut dyn FnMut(AgentEvent),
    ) -> Result<(), String> {
        codex::CodexSession::run_with_events(self, text, emit)
    }

    fn restore(&mut self, kept: Option<&ProviderRef>, _transcript: Option<&Path>) -> bool {
        match kept.filter(|kept| kept.driver == Driver::Codex) {
            Some(kept) => {
                self.resume(kept.id.clone());
                true
            }
            None => false,
        }
    }

    fn keep(&self, _transcript: Option<&Path>) -> Result<Option<ProviderRef>, String> {
        Ok(ProviderRef::of(Driver::Codex, self.session()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What conversations already keep goes on being read: a Claude Code session's id as it
    /// is, a Codex thread's after `codex:`. Each is written back as it was read, and what
    /// would read as a flag on a command line is no ref at all.
    #[test]
    fn a_kept_session_reads_as_its_own_backends_and_writes_back_the_same() {
        let id = "0198c2f4-7d1e-7b62-9a3f-5e2c1d0b9a87";
        for (kept, driver) in [
            (id.to_owned(), Driver::ClaudeCode),
            (format!("codex:{id}"), Driver::Codex),
        ] {
            let read = ProviderRef::read(&kept).expect("a ref");
            assert_eq!((read.driver, read.id.as_str()), (driver, id));
            assert_eq!(read.written(), kept);
        }
        for not_one in ["", "--model", "codex:", "codex:--full-auto", "a b", "../x"] {
            assert_eq!(ProviderRef::read(not_one), None, "{not_one:?}");
        }
    }
}
