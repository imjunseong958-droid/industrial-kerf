//! The bridge served to another program: its commands in and its events out as lines of
//! JSON on stdin and stdout, for a window that is no part of this program (another
//! language's, another machine's) or a program that drives a project as the editor does.
//!
//! The first line out says what is spoken, before any project is read:
//!
//! ```text
//! {"hello":{"wire":1,"kerf":"0.1.7"}}
//! ```
//!
//! Then each line in is one of
//!
//! ```text
//! {"hello":{"wire":1}}                 what the other side was written against
//! {"command":{"type":"refresh"}}       a command, as `Command` writes it
//! {"id":7,"command":{...}}             the same, named by the sender
//! ```
//!
//! and each line out one of
//!
//! ```text
//! {"seq":1,"event":{"type":"connection",...}}   an event, as `Event` writes it
//! {"taken":{"id":7,"line":2}}                   a command that gave an `id` was taken
//! {"error":{"code":"UNREADABLE","message":"...","line":3}}
//! ```
//!
//! `seq` counts the events written from 1, so a reader knows it has read every line there
//! was. `taken` says a command is the bridge's to do; what it did is said by the events
//! that follow, as it is to the editor. Commands are taken in the order they came, but for
//! those that stop or move what is running (`abort`, `preview_stop`, `preview_exit`,
//! `media_make_cancel`, `seek`, `play`, `pause`), which are taken as they are read, ahead
//! of any that wait for room. An `error` here is about a line, not about the project
//! (those are `error` events), and carries the line's number, and its `id` where the line
//! said one:
//!
//! - `UNREADABLE`: the line is no `hello` and no command this bridge knows.
//! - `INVALID`: the command cannot be taken as it is, whenever it is sent (a seek before 0).
//! - `BUSY`: it cannot be taken now, for what the bridge is doing (an agent turn while one
//!   runs). Sent again once that is over, it may be.
//! - `FULL`: there has been no room for it. A command waits for room, those after it
//!   behind it, so this is said only of a bridge that takes nothing for half a minute, or
//!   of one with thousands of commands waiting.
//! - `GONE`: what would do it has stopped, and takes nothing more.
//! - `WIRE_MISMATCH`: a `hello` of another version, after which the bridge ends.
//!
//! A `hello` in is for a program that would rather be turned away than misread; one that
//! reads the first line out and checks it itself need send none.
//!
//! What is spoken is [`WIRE_VERSION`](crate::WIRE_VERSION) and nothing else: every command
//! and event is one filed in `fixtures/protocol/bridge-v1`, in an envelope. Playback's
//! frames and the scopes' are pixels, kept beside the events for a window in this process
//! ([`Bridge::frame`], [`Bridge::signal`]), and are not on this wire.
//!
//! The bridge ends when its input does, once the commands it has read are taken or
//! refused: it does not wait for what they do, which is said by events, so a program keeps
//! its input open until it has read what it waited for.

use crate::{Bridge, Command, Refused, WIRE_VERSION};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

/// What the bridge says first, and all `--wire` says: the wire's version and Kerf's.
pub fn hello() -> Value {
    json!({ "hello": { "wire": WIRE_VERSION, "kerf": env!("CARGO_PKG_VERSION") } })
}

/// Why the bridge ended before its input did.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    /// The other side was written against another version of the wire.
    WireMismatch {
        /// The version it said, as it said it.
        theirs: String,
    },
}

impl std::fmt::Display for Ended {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::WireMismatch { theirs } => write!(
                f,
                "the other side speaks version {theirs} of the bridge's wire, and this bridge \
                 speaks {WIRE_VERSION}"
            ),
        }
    }
}

/// Serve the project in `directory` over `input` and `output` until `input` ends; see the
/// module for what is said. Nothing more is written once `output` takes no more.
pub fn serve(
    directory: &Path,
    kerfd: &Path,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
) -> Result<(), Ended> {
    if said(&mut output, &hello()).is_err() {
        return Ok(());
    }
    let mut bridge = Bridge::open(directory, kerfd);
    let wake = bridge.wake();
    let (lines, read) = mpsc::channel();
    let reader_wake = wake.clone();
    std::thread::spawn(move || {
        let mut input = input;
        let mut line = Vec::new();
        // Read as bytes: a line that is not UTF-8 is a line to answer, not the end.
        while input
            .read_until(b'\n', &mut line)
            .is_ok_and(|read| read > 0)
        {
            let said = String::from_utf8_lossy(&line).into_owned();
            line.clear();
            if lines.send(said).is_err() {
                return;
            }
            reader_wake.ring();
        }
        // Dropping `lines` is how the end is said; the bell is how it is heard.
        drop(lines);
        reader_wake.ring();
    });

    let mut served = Served {
        line: 0,
        seq: 0,
        waiting: VecDeque::new(),
        output,
    };
    let mut over = None;
    let ended = loop {
        if served.waiting.is_empty() {
            wake.wait_blocking();
        } else {
            // No bell rings as a queue gets room: look again in a moment.
            std::thread::sleep(LOOKS_AGAIN);
        }
        // Every line there is is read, so that what acts at once is not kept behind a
        // command that waits for room.
        while over.is_none() {
            match read.try_recv() {
                Ok(line) => {
                    if let Err(ended) = served.take(&mut bridge, &line) {
                        over = Some(Err(ended));
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => over = Some(Ok(())),
            }
        }
        served.offer_waiting(&mut bridge);
        // Pixels are not on this wire: taken so that none is held for a reader that never
        // comes.
        let _ = bridge.frame();
        let _ = bridge.signal();
        let mut heard = true;
        while let Some(event) = bridge.poll() {
            // An event that does not write as JSON is none on this wire, and takes no number.
            let Ok(event) = serde_json::to_value(event) else {
                continue;
            };
            served.seq += 1;
            heard &= said(
                &mut served.output,
                &json!({ "seq": served.seq, "event": event }),
            )
            .is_ok();
        }
        match over {
            Some(Err(ended)) => break Err(ended),
            // What was read is offered before the bridge ends.
            Some(Ok(())) if served.waiting.is_empty() => break Ok(()),
            _ => {}
        }
        if !heard {
            break Ok(());
        }
    };
    drop(bridge);
    // A process that exits under a frame still being drawn can die as it ends.
    let _ = kerf_playback::drawing_settled(Duration::from_secs(30));
    ended
}

/// How long a command waits for room in its queue before it is refused as `FULL`: longer
/// than kerfd takes to start on a slow machine, which is when a queue is full for longest.
const WAITS_FOR_ROOM: Duration = Duration::from_secs(30);

/// How often a command waiting for room is offered again.
const LOOKS_AGAIN: Duration = Duration::from_millis(2);

/// How many commands wait behind one that waits for room before the next is refused.
const WAITING_AT_MOST: usize = 4096;

/// A command read and not yet taken.
struct Held {
    id: Option<Value>,
    line: u64,
    command: Command,
    /// When it was first found to have no room.
    since: Option<Instant>,
}

struct Served<W> {
    line: u64,
    seq: u64,
    /// The commands not yet taken, in the order they came.
    waiting: VecDeque<Held>,
    output: W,
}

/// Whether `command` is one the bridge does as it is sent, behind no queue of work: what
/// stops or moves what is running. It is not kept behind a command that waits for room.
fn acts_at_once(command: &Command) -> bool {
    matches!(
        command,
        Command::Abort
            | Command::PreviewStop
            | Command::PreviewExit
            | Command::MediaMakeCancel { .. }
            | Command::Seek { .. }
            | Command::Play
            | Command::Pause
    )
}

impl<W: Write> Served<W> {
    /// One line in: a command to the bridge, or what is said of a line that is none.
    fn take(&mut self, bridge: &mut Bridge, line: &str) -> Result<(), Ended> {
        self.line += 1;
        // A first line may begin with a byte-order mark, as some programs begin a pipe.
        let line = line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() {
            return Ok(());
        }
        let mut read = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(read)) => read,
            Ok(_) => {
                self.refuse(None, "UNREADABLE", "a line is an object");
                return Ok(());
            }
            Err(error) => {
                self.refuse(None, "UNREADABLE", &error.to_string());
                return Ok(());
            }
        };
        let id = read.remove("id");
        let (hello, command) = (read.remove("hello"), read.remove("command"));
        if let Some(other) = read.keys().next() {
            self.refuse(id, "UNREADABLE", &format!("a line has no `{other}`"));
            return Ok(());
        }
        match (hello, command) {
            (Some(hello), None) => {
                let theirs = hello.get("wire");
                if theirs.and_then(Value::as_u64) != Some(u64::from(WIRE_VERSION)) {
                    let theirs = theirs.map_or_else(|| "none".to_owned(), Value::to_string);
                    let ended = Ended::WireMismatch { theirs };
                    self.refuse(id, "WIRE_MISMATCH", &ended.to_string());
                    return Err(ended);
                }
            }
            (None, Some(command)) => match serde_json::from_value::<Command>(command) {
                Ok(command) => {
                    let held = Held {
                        id,
                        line: self.line,
                        command,
                        since: None,
                    };
                    if acts_at_once(&held.command) {
                        if let Err(refused) = self.offer(bridge, &held) {
                            self.refused(held, refused);
                        }
                    } else if self.waiting.len() < WAITING_AT_MOST {
                        self.waiting.push_back(held);
                        // With room it is taken now, so that what is said of the lines
                        // comes in the lines' order.
                        self.offer_waiting(bridge);
                    } else {
                        self.refused(held, Refused::Full);
                    }
                }
                Err(error) => self.refuse(id, "UNREADABLE", &error.to_string()),
            },
            _ => self.refuse(id, "UNREADABLE", "a line is one `hello` or one `command`"),
        }
        Ok(())
    }

    /// Offer `held` to the bridge: taken, it is acknowledged where it gave an `id`.
    fn offer(&mut self, bridge: &mut Bridge, held: &Held) -> Result<(), Refused> {
        bridge.offer(held.command.clone())?;
        if let Some(id) = &held.id {
            let taken = json!({ "taken": { "id": id, "line": held.line } });
            let _ = said(&mut self.output, &taken);
        }
        Ok(())
    }

    /// Offer the commands that wait, in their order, up to the first there is no room for
    /// yet: that one goes on waiting, for a while, and the rest behind it.
    fn offer_waiting(&mut self, bridge: &mut Bridge) {
        while let Some(mut held) = self.waiting.pop_front() {
            match self.offer(bridge, &held) {
                Ok(()) => {}
                Err(Refused::Full)
                    if held.since.get_or_insert_with(Instant::now).elapsed() < WAITS_FOR_ROOM =>
                {
                    self.waiting.push_front(held);
                    return;
                }
                Err(refused) => self.refused(held, refused),
            }
        }
    }

    /// Say that `held` was not taken, and why.
    fn refused(&mut self, held: Held, refused: Refused) {
        let (code, message) = match refused {
            Refused::Invalid => ("INVALID", "the command cannot be taken as it is"),
            Refused::Busy => (
                "BUSY",
                "the bridge cannot take the command now, for what it is doing",
            ),
            Refused::Full => ("FULL", "the bridge has had no room for the command"),
            Refused::Gone => (
                "GONE",
                "what would do the command has stopped; open the project again",
            ),
        };
        self.refuse_line(held.id, held.line, code, message);
    }

    fn refuse(&mut self, id: Option<Value>, code: &str, message: &str) {
        self.refuse_line(id, self.line, code, message);
    }

    fn refuse_line(&mut self, id: Option<Value>, line: u64, code: &str, message: &str) {
        let mut error = json!({ "code": code, "message": message, "line": line });
        if let Some(id) = id {
            error["id"] = id;
        }
        let _ = said(&mut self.output, &json!({ "error": error }));
    }
}

/// One line out, handed over at once: whoever reads it is waiting for it.
fn said(output: &mut impl Write, line: &Value) -> std::io::Result<()> {
    writeln!(output, "{line}")?;
    output.flush()
}

/// The `kerf-bridge` program: `--wire` says what it speaks and ends; `--dir <project>
/// [--kerfd <program>]` serves that project on stdin and stdout. `args` are the program's,
/// without its name. Returns the status to exit with.
pub fn serve_stdio(args: &[String]) -> i32 {
    const USAGE: &str = "usage: kerf-bridge --dir <project> [--kerfd <program>] | --wire";
    if args == ["--wire"] {
        // Whoever asked may have stopped reading; that is no failure of this program's.
        let _ = said(&mut std::io::stdout().lock(), &hello());
        return 0;
    }
    let mut directory = None;
    let mut kerfd = None;
    let mut rest = args.iter();
    while let Some(option) = rest.next() {
        let slot = match option.as_str() {
            "--dir" => &mut directory,
            "--kerfd" => &mut kerfd,
            _ => {
                eprintln!("kerf-bridge: unknown argument {option}\n{USAGE}");
                return 2;
            }
        };
        let Some(value) = rest.next() else {
            eprintln!("kerf-bridge: {option} needs a value\n{USAGE}");
            return 2;
        };
        *slot = Some(PathBuf::from(value));
    }
    let Some(directory) = directory else {
        eprintln!("{USAGE}");
        return 2;
    };
    // The editor makes a project where there is none; a program that names a folder
    // that is not there has more likely misnamed it.
    if !directory.is_dir() {
        eprintln!(
            "kerf-bridge: {} is no folder; `kerf new` makes a project",
            directory.display()
        );
        return 1;
    }
    let kerfd = match crate::tasks::kerfd_binary(kerfd.as_deref()) {
        Ok(kerfd) => kerfd,
        Err(error) => {
            eprintln!("kerf-bridge: {error}");
            return 1;
        }
    };
    let input = std::io::BufReader::new(std::io::stdin());
    match serve(&directory, &kerfd, input, std::io::stdout().lock()) {
        Ok(()) => 0,
        Err(ended) => {
            eprintln!("kerf-bridge: {ended}");
            1
        }
    }
}
