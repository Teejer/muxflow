//! The Freehand chat: `freehand acp` speaking ACP v1 on its own stdin and
//! stdout, which `chat-pipe` carries to the pane's socket, one JSON-RPC 2.0
//! message per line.
//!
//! The host asks (`initialize`, `session/new`, `session/load`,
//! `session/prompt`, `session/cancel`), the server tells (`session/update`).
//! Freehand's ACP surface is narrow: no permission requests, no elicitation,
//! no session list, no fork, no steering, and no config-option setter, so the
//! chat offers attachments only. Its `session/update` chunks carry no
//! `messageId`, so a turn's text is joined into one item per kind and split at
//! each tool call. A resumed conversation reads back through `session/load`,
//! which replays its history before its answer.

use std::collections::{BTreeMap, VecDeque};

use serde_json::{Value, json};
use tmux_agent_protocol::v1::{
    self, ChatConnection as Connection, ChatItemKind as Kind, ChatToolKind as ToolKind,
    ChatToolStatus as Status, ChatTurnState as Turn,
};

use super::{
    attach::Attached,
    convert::{Arguments, Takes},
    items,
    pane::{self, Tag},
    provider::{
        Change, ChatError, ChatProvider, ChatSession, ChatSink, Launch, PaneCommand, Resume,
        SessionCommand,
    },
    session::{Dialect, Framing, Out, Session},
};

pub(super) const ADAPTER_ID: &str = "freehand";
/// User messages waiting for the session to be ready for them.
const MAX_HELD: usize = 32;

/// The flags of `freehand` this reads. Anything else makes the command line
/// unreadable, and its pane stays a terminal.
const OPTIONS: &[(&[&str], Takes)] = &[
    (&["--resume"], Takes::Maybe),
    (&["--fork", "--fork-session"], Takes::Nothing),
    (&["-c", "--continue"], Takes::Nothing),
    (&["--model"], Takes::One),
    (&["--effort"], Takes::One),
    (&["--provider"], Takes::One),
    (&["--api-base"], Takes::One),
    (&["--api-key-env"], Takes::One),
    (&["-p", "--print"], Takes::One),
    (&["--json"], Takes::Nothing),
    (&["-V", "--version"], Takes::Nothing),
    (&["-h", "--help"], Takes::Nothing),
];

pub(super) struct FreehandProvider;

impl ChatProvider for FreehandProvider {
    fn adapter_id(&self) -> &'static str {
        ADAPTER_ID
    }

    fn capabilities(&self) -> v1::ChatCapabilities {
        v1::ChatCapabilities {
            // No revert: a conversation only goes forward.
            rewind: false,
            // A second prompt in a busy session is refused, not turned into a
            // steering message: a follow-up waits for the turn.
            send_mid_turn: false,
            // ACP model/mode selectors are not exposed in this version, and
            // `session/new` returns no config options.
            model: false,
            effort: false,
            speed: false,
            // Freehand runs commands with the user's permissions and asks
            // nothing over ACP.
            permission: false,
            // There is no session-list or fork API.
            fork: false,
            // The ACP surface carries no elicitation.
            questions: false,
            // Images (up to eight per prompt) and file references are accepted.
            attachments: true,
        }
    }

    /// The server's to give, once the session has reached it: a resumed
    /// conversation's history arrives as a `session/load` replay, not from a
    /// file the host reads here.
    fn load_history(&self, _pane_id: &str) -> Vec<v1::ChatItem> {
        Vec::new()
    }

    fn connect(&self, _pane_id: &str, sink: ChatSink) -> Box<dyn ChatSession> {
        Box::new(Session::start(ADAPTER_ID, Freehand::default(), sink))
    }

    fn launch(&self, arguments: &[String], resumed: Option<&str>) -> Option<Launch> {
        let read = Arguments::read(arguments, OPTIONS)?;
        // A headless run, a version, or help: not an interactive chat.
        if read.has("-p")
            || read.has("--print")
            || read.has("--json")
            || read.has("-V")
            || read.has("--version")
            || read.has("-h")
            || read.has("--help")
        {
            return None;
        }
        // Any positional is Freehand's own: a subcommand (`acp`, `web`,
        // `login`, ...) or a first word treated as the session's opening
        // prompt. The chat reads neither.
        if !read.positional.is_empty() {
            return None;
        }
        let fork = read.has("--fork") || read.has("--fork-session");
        // The agent's own word for the session it resumed wins over the
        // command line, which may name only a prefix or nothing at all.
        let resume_id = resumed
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                read.value("--resume")
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
            });
        let resume = match resume_id {
            Some(id) => Resume::Session { id, fork },
            // A bare `--resume` or `-c` continues the most recent, which over
            // ACP there is no list to find: the pane's own session, if it has
            // one, else a new conversation.
            None if read.has("-c") || read.has("--continue") || read.has("--resume") => {
                Resume::Latest
            }
            None => Resume::Fresh,
        };
        Some(Launch {
            resume,
            ..Default::default()
        })
    }

    fn pane_command(&self, launch: &Launch, _socket: &std::path::Path) -> Option<PaneCommand> {
        let mut argv = launch.program.clone();
        argv.push("acp".to_owned());
        Some(PaneCommand {
            argv,
            piped: true,
            // The session is opened over the link; the pane notes its id when
            // the agent has one.
            session: String::new(),
        })
    }

    fn terminal_options(&self, options: &v1::ChatOptions) -> Vec<String> {
        // The chat picks no model or effort (the capabilities say so), so
        // there is nothing to carry into a fork's terminal launch.
        let mut out = Vec::new();
        if !options.model.is_empty() {
            out.extend(["--model".to_owned(), options.model.clone()]);
        }
        if !options.effort.is_empty() {
            out.extend(["--effort".to_owned(), options.effort.clone()]);
        }
        out
    }

    /// Swapping a chat back to its terminal resumes the conversation:
    /// `freehand --resume ID`, or a bare `freehand` for a fresh one.
    fn interactive_command(
        &self,
        launch: &Launch,
        _arguments: &[String],
        session: &str,
    ) -> Vec<String> {
        let mut argv = launch.program.clone();
        if !session.is_empty() {
            argv.extend(["--resume".to_owned(), session.to_owned()]);
        }
        argv
    }
}

/// A message held for the session that is not ready for it yet.
#[derive(Clone)]
struct Held {
    text: String,
    item_id: String,
    attachments: Vec<Attached>,
}

impl Held {
    /// The message as the chat shows it. `queued` when it waits behind a turn.
    fn item(&self, queued: bool) -> v1::ChatItem {
        let mut item = items::text(self.item_id.clone(), Kind::User, self.text.clone());
        item.attachments = self.attachments.iter().map(Attached::wire).collect();
        item.at_unix_millis = super::now_unix_millis();
        item.queued = queued;
        // Not `rewindable`: the capabilities say the agent has no revert.
        item
    }
}

/// A request of the host's, waiting for its answer.
enum Asked {
    Initialize,
    /// `session/new` or `session/load`.
    Session,
    /// `session/prompt`: its answer ends the turn.
    Prompt,
}

#[derive(Default)]
pub(super) struct Freehand {
    launch: Launch,
    cwd: String,
    /// The ACP session the chat speaks on.
    session: String,
    ready: bool,
    noted: bool,
    ended: bool,
    asked: BTreeMap<String, Asked>,
    held: VecDeque<Held>,
    /// The prompt is running.
    turn: bool,
    /// This turn was already running when the link reconnected.
    recovered: bool,
    /// The link reconnected to the same live ACP session, which stays open.
    reconnected: bool,
    stop_wanted: bool,
    /// A `session/load` is replaying its history before its answer.
    loading: bool,
    /// The replay collected here, set as the whole timeline when the load
    /// answers.
    replayed: Vec<v1::ChatItem>,
    state: v1::ChatState,
    /// Tools still running and text still streaming, by item id.
    open: BTreeMap<String, v1::ChatItem>,
    /// The open assistant and reasoning text items, if any. Freehand's chunks
    /// carry no id, so each turn's text of a kind joins one item until a tool
    /// call or the turn's end closes it.
    open_assistant: Option<String>,
    open_reasoning: Option<String>,
    next_item: u64,
}

pub(super) enum Job {
    /// Note the session's id on the pane, for the daemon that comes next.
    Tag { pane_id: String, session: String },
}

pub(super) enum Done {
    Tagged,
}

impl Dialect for Freehand {
    const FRAMING: Framing = Framing::Lines;
    type Job = Job;
    type Done = Done;

    fn run(job: Job) -> Done {
        match job {
            Job::Tag { pane_id, session } => {
                let _ = pane::set(&pane_id, &[(pane::SESSION, &session)]);
                Done::Tagged
            }
        }
    }

    fn done(&mut self, _done: Done, _out: &mut Out<Job>) {}

    fn connected(&mut self, tag: &Tag, out: &mut Out<Job>) -> Option<Job> {
        if self.ended {
            return None;
        }
        self.launch = tag.launch.clone();
        self.cwd.clone_from(&tag.cwd);
        // A link can drop without restarting either endpoint. The pipe keeps
        // the same ACP process and its session stays active; loading it again
        // would be refused, so reuse it.
        let same_session = !self.session.is_empty() && self.session == tag.session;
        self.reconnected = same_session;
        if same_session {
            self.asked.retain(|_, asked| matches!(asked, Asked::Prompt));
        } else {
            self.asked.clear();
            self.turn = false;
            self.recovered = false;
        }
        self.session.clone_from(&tag.session);
        self.noted = !self.session.is_empty();
        self.ready = false;
        self.stop_wanted = false;
        self.loading = false;
        self.replayed.clear();
        self.open.clear();
        self.open_assistant = None;
        self.open_reasoning = None;
        self.state.history_complete = false;
        self.state.connection = Connection::Connecting.into();
        self.state.native_session_id.clone_from(&self.session);
        self.publish_state(out);
        self.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
            Asked::Initialize,
            out,
        );
        None
    }

    fn message(&mut self, message: &str, out: &mut Out<Job>) {
        let Ok(payload) = serde_json::from_str::<Value>(message) else {
            return;
        };
        let method = payload.get("method").and_then(Value::as_str);
        match (method, payload.get("id")) {
            (Some(method), Some(id)) if id.is_number() || id.is_string() => {
                // Freehand never asks the client anything over ACP: no
                // permission request, no elicitation. Answer anything unexpected
                // as unserved rather than hanging.
                out.send(
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("The method {method} is not served.")}})
                        .to_string(),
                );
            }
            (Some(method), None) => {
                self.notification(
                    method,
                    payload.get("params").cloned().unwrap_or(Value::Null),
                    out,
                );
            }
            (None, Some(_)) => self.answered(&payload, out),
            _ => {}
        }
    }

    fn command(&mut self, command: SessionCommand, out: &mut Out<Job>) -> Result<(), ChatError> {
        if self.ended {
            return Err(ChatError::new("chat_unavailable", "The agent has exited."));
        }
        if !self.ready
            && matches!(
                command,
                SessionCommand::Interrupt | SessionCommand::Answer { .. }
            )
        {
            return Err(ChatError::new(
                "chat_not_ready",
                "The chat is still connecting. Try again.",
            ));
        }
        match command {
            SessionCommand::Send {
                text,
                item_id,
                attachments,
            } => self.send(text, item_id, attachments, out),
            SessionCommand::Interrupt => {
                if !self.turn {
                    return Err(ChatError::new(
                        "chat_turn_busy",
                        "There is no turn running to stop.",
                    ));
                }
                self.stop_wanted = true;
                self.notify("session/cancel", json!({"sessionId": self.session}), out);
                Ok(())
            }
            SessionCommand::SendNow => Err(ChatError::new(
                "chat_turn_busy",
                "Freehand can take follow-ups only after its current turn finishes.",
            )),
            SessionCommand::Answer { .. } => Err(ChatError::new(
                "chat_request_not_pending",
                "Freehand does not ask for approval over ACP.",
            )),
            SessionCommand::Rewind { .. } => Err(ChatError::new(
                "chat_item_not_rewindable",
                "Freehand conversations only go forward.",
            )),
            // The capabilities offer no model, effort, permission or speed, so
            // the runtime refuses any change before it reaches here; an empty
            // ask just republishes the current state.
            SessionCommand::SetOptions(_) => {
                self.publish_state(out);
                Ok(())
            }
            SessionCommand::StopTask { .. } => Err(ChatError::new(
                "chat_task_not_stoppable",
                "Freehand has no background task to stop here.",
            )),
            SessionCommand::Rename { item_id, name } => {
                out.publish(Change::Item(super::naming::notice(item_id, &name)));
                out.name(&name);
                Ok(())
            }
        }
    }

    fn disconnected(&mut self, out: &mut Out<Job>) {
        if self.ended {
            return;
        }
        self.ready = false;
        self.state.history_complete = false;
        self.state.connection = Connection::Connecting.into();
        self.publish_state(out);
    }

    fn ended(&mut self, failure: &str, out: &mut Out<Job>) {
        if self.ended {
            return;
        }
        self.ended = true;
        self.ready = false;
        self.turn = false;
        self.finalize_open(out);
        let queued = self.held.len();
        super::session::end_state(&mut self.state, failure, queued);
        self.publish_state(out);
    }
}

impl Freehand {
    fn request(&mut self, method: &str, params: Value, asked: Asked, out: &mut Out<Job>) {
        let id = format!("{method}:{}", uuid::Uuid::new_v4());
        self.asked.insert(id.clone(), asked);
        out.send(
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string(),
        );
    }

    fn notify(&mut self, method: &str, params: Value, out: &mut Out<Job>) {
        out.send(json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string());
    }

    /// One of the host's requests was answered.
    fn answered(&mut self, payload: &Value, out: &mut Out<Job>) {
        let Some(id) = payload.get("id").and_then(Value::as_str) else {
            return;
        };
        let asked = match self.asked.remove(id) {
            Some(asked) => asked,
            // The prompt answer of a turn already running when the link
            // reconnected.
            None if self.recovered && id.starts_with("session/prompt:") => Asked::Prompt,
            None => return,
        };
        if let Some(error) = payload.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the request failed");
            match asked {
                Asked::Initialize => self.ended(message, out),
                Asked::Session => {
                    if self.loading {
                        // The saved conversation could not be loaded (its
                        // directory is gone, or the folder does not match):
                        // start a fresh one rather than ending the chat.
                        self.loading = false;
                        self.replayed.clear();
                        self.noted = false;
                        self.notice(
                            out,
                            "The saved conversation could not be opened. Starting a new one.",
                        );
                        self.new_session(out);
                    } else {
                        self.notice(out, "The conversation could not be opened.");
                        self.ended(message, out);
                    }
                }
                Asked::Prompt => self.finish_turn(Some(message), out),
            }
            return;
        }
        let result = payload.get("result").cloned().unwrap_or(Value::Null);
        match asked {
            Asked::Initialize => {
                self.notify("initialized", json!({}), out);
                self.open_session(out);
            }
            Asked::Session => {
                let was_loading = std::mem::replace(&mut self.loading, false);
                self.session_opened(result, out, was_loading);
            }
            Asked::Prompt => {
                let interrupted = result["stopReason"] == "cancelled";
                self.finish_turn(interrupted.then_some("Interrupted"), out);
            }
        }
    }

    /// The conversation to open: the one the launch names, else the one the
    /// pane already carries, else a new one.
    fn open_session(&mut self, out: &mut Out<Job>) {
        // A link that dropped without restarting the process still has its
        // session open on the server. Loading it again is refused, so keep it.
        if self.reconnected {
            self.reconnected = false;
            self.ready = true;
            self.state.history_complete = true;
            self.state.connection = Connection::Ready.into();
            self.publish_state(out);
            self.advance(out);
            return;
        }
        let to_load = match &self.launch.resume {
            Resume::Session { id, .. } if !id.is_empty() => Some(id.clone()),
            // No session list over ACP: the pane's own session, if it has one.
            Resume::Latest => {
                if !self.session.is_empty() {
                    Some(self.session.clone())
                } else {
                    None
                }
            }
            _ if !self.session.is_empty() => Some(self.session.clone()),
            _ => None,
        };
        match to_load {
            Some(id) => self.load_session(id, out),
            None => self.new_session(out),
        }
    }

    fn new_session(&mut self, out: &mut Out<Job>) {
        self.loading = false;
        self.request(
            "session/new",
            json!({"cwd": self.cwd, "mcpServers": []}),
            Asked::Session,
            out,
        );
    }

    fn load_session(&mut self, id: String, out: &mut Out<Job>) {
        self.session = id.clone();
        self.loading = true;
        self.replayed.clear();
        self.request(
            "session/load",
            json!({"sessionId": id, "cwd": self.cwd, "mcpServers": []}),
            Asked::Session,
            out,
        );
    }

    /// `session/new` or `session/load` answered. A load's history arrived over
    /// the link as a replay and is set as the whole timeline here.
    fn session_opened(&mut self, result: Value, out: &mut Out<Job>, was_loading: bool) {
        if let Some(id) = result.get("sessionId").and_then(Value::as_str) {
            self.session = id.to_owned();
        }
        self.ready = true;
        self.loading = false;
        if was_loading {
            let items = std::mem::take(&mut self.replayed);
            out.reset(items, true);
        }
        self.state.history_complete = true;
        self.state.connection = Connection::Ready.into();
        if !self.noted && !self.session.is_empty() {
            self.noted = true;
            out.job(Job::Tag {
                pane_id: out.pane_id().to_owned(),
                session: self.session.clone(),
            });
        }
        self.publish_state(out);
        self.advance(out);
    }

    /// A message the user sent: now, behind the turn that runs, or held for
    /// the session that is not ready yet.
    fn send(
        &mut self,
        text: String,
        item_id: String,
        attachments: Vec<Attached>,
        out: &mut Out<Job>,
    ) -> Result<(), ChatError> {
        if text.is_empty() && attachments.is_empty() {
            return Err(ChatError::new(
                "chat_invalid_request",
                "The message is empty.",
            ));
        }
        let held = Held {
            text,
            item_id,
            attachments,
        };
        if self.held.len() >= MAX_HELD {
            return Err(ChatError::new(
                "chat_queue_full",
                "Too many messages are waiting.",
            ));
        }
        let first = self.held.is_empty();
        if !self.ready || self.turn || !first || self.loading {
            out.publish(Change::Item(held.item(true)));
        }
        self.held.push_back(held);
        if first {
            self.advance(out);
        }
        Ok(())
    }

    fn advance(&mut self, out: &mut Out<Job>) {
        if !self.ready || self.stop_wanted || self.turn || self.loading {
            return;
        }
        let Some(held) = self.held.pop_front() else {
            return;
        };
        let params = json!({"sessionId": self.session, "prompt": self.prompt_parts(&held)});
        out.publish(Change::Item(held.item(false)));
        self.turn = true;
        // A new turn starts fresh text items; close any the last one left open.
        self.close_open_text(out);
        self.request("session/prompt", params, Asked::Prompt, out);
        self.publish_state(out);
    }

    /// The message as ACP content blocks: text, then images inline, then other
    /// files as a path reference. Freehand takes up to eight images per prompt.
    fn prompt_parts(&self, held: &Held) -> Vec<Value> {
        let mut parts = Vec::new();
        if !held.text.is_empty() {
            parts.push(json!({"type": "text", "text": held.text}));
        }
        for attachment in &held.attachments {
            match attachment.inline.as_deref() {
                Some(data) if attachment.media_type.starts_with("image/") => parts.push(json!({
                    "type": "image",
                    "data": data,
                    "mimeType": attachment.media_type,
                })),
                _ => {
                    if attachment.path.is_empty() {
                        continue;
                    }
                    parts.push(json!({"type": "text", "text": attachment.path}));
                }
            }
        }
        parts
    }

    fn finish_turn(&mut self, notice: Option<&str>, out: &mut Out<Job>) {
        self.turn = false;
        self.stop_wanted = false;
        self.finalize_open(out);
        self.state.turns_ended += 1;
        if let Some(message) = notice {
            self.notice(out, message);
        }
        self.publish_state(out);
        self.advance(out);
    }

    /// One notification of the server's.
    fn notification(&mut self, method: &str, params: Value, out: &mut Out<Job>) {
        if method == "session/update" {
            self.session_update(&params, out);
        }
    }

    /// One ACP session update.
    fn session_update(&mut self, params: &Value, out: &mut Out<Job>) {
        let Some(update) = params.get("update") else {
            return;
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if self.loading {
            // A `session/load` replays before its answer: fold the replay into
            // the timeline being collected, not the live one.
            self.replay_update(kind, update);
            return;
        }
        // A turn already running when the link reconnected shows up as updates
        // with no prompt of ours outstanding.
        if self.ready
            && !self.turn
            && matches!(
                kind,
                "agent_message_chunk" | "agent_thought_chunk" | "tool_call"
            )
        {
            self.turn = true;
            self.recovered = true;
            self.publish_state(out);
        }
        match kind {
            "agent_message_chunk" => self.stream(update, Kind::Assistant, out),
            "agent_thought_chunk" => self.stream(update, Kind::Reasoning, out),
            "tool_call" => self.tool_call(update, out),
            "tool_call_update" => self.tool_call_update(update, out),
            // Freehand sends user_message_chunk only while replaying a load,
            // never live; the user's own message is published by the host.
            _ => {}
        }
    }

    /// One streamed text update. Freehand's chunks carry no `messageId`, so a
    /// turn's text of a kind joins the open item for that kind; a tool call or
    /// the turn's end closes it and the next chunk starts a fresh one.
    fn stream(&mut self, update: &Value, kind: Kind, out: &mut Out<Job>) {
        let text = update
            .pointer("/content/text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if text.is_empty() {
            return;
        }
        let reasoning = kind == Kind::Reasoning;
        let current = if reasoning {
            self.open_reasoning.clone()
        } else {
            self.open_assistant.clone()
        };
        let item_id = match current {
            Some(id) if self.open.contains_key(&id) => id,
            _ => {
                self.next_item += 1;
                let prefix = if reasoning { "r" } else { "a" };
                let id = format!("freehand-{prefix}{}", self.next_item);
                let mut item = items::text(id.clone(), kind, text.to_owned());
                item.streaming = true;
                item.at_unix_millis = super::now_unix_millis();
                self.open.insert(id.clone(), item.clone());
                out.publish(Change::Item(item));
                if reasoning {
                    self.open_reasoning = Some(id.clone());
                } else {
                    self.open_assistant = Some(id.clone());
                }
                id
            }
        };
        if let Some(item) = self.open.get_mut(&item_id) {
            item.text.push_str(text);
        }
        out.publish(Change::Delta(v1::ChatItemDelta {
            item_id,
            text_append: text.to_owned(),
        }));
    }

    /// Closes the open assistant and reasoning text items: a tool call or a
    /// new turn begins, so the next chunk of text starts a fresh item.
    fn close_open_text(&mut self, out: &mut Out<Job>) {
        for open in [self.open_assistant.take(), self.open_reasoning.take()] {
            if let Some(mut item) = open.and_then(|id| self.open.remove(&id)) {
                item.streaming = false;
                out.publish(Change::Updated(item));
            }
        }
    }

    /// A tool call the agent starts: one row, as ACP names it. It ends the
    /// current text segment.
    fn tool_call(&mut self, update: &Value, out: &mut Out<Job>) {
        let Some(item) = build_tool(update) else {
            return;
        };
        self.close_open_text(out);
        self.track(&item);
        out.publish(Change::Item(item));
    }

    /// A tool call the agent moves on: its row changes, whole.
    fn tool_call_update(&mut self, update: &Value, out: &mut Out<Job>) {
        let Some(tool_call_id) = update.get("toolCallId").and_then(Value::as_str) else {
            return;
        };
        let Some(mut item) = self.open.get(tool_call_id).cloned() else {
            return;
        };
        if apply_tool_update(&mut item, update) {
            self.track(&item);
            out.publish(Change::Updated(item));
        }
    }

    /// Keeps `item` among the open ones while it streams or runs.
    fn track(&mut self, item: &v1::ChatItem) {
        if item.streaming || items::is_running(item) {
            self.open.insert(item.id.clone(), item.clone());
        } else {
            self.open.remove(&item.id);
        }
    }

    /// Ends everything still streaming or running: the turn is over.
    fn finalize_open(&mut self, out: &mut Out<Job>) {
        self.open_assistant = None;
        self.open_reasoning = None;
        let open = std::mem::take(&mut self.open);
        for (_, mut item) in open {
            items::stop(&mut item);
            out.publish(Change::Updated(item));
        }
    }

    /// Folds one update of a `session/load` replay into the timeline being
    /// collected. Each replayed event is one chunk, so each becomes its own
    /// item; a user message's images join its text item.
    fn replay_update(&mut self, kind: &str, update: &Value) {
        match kind {
            "user_message_chunk" => {
                let content = update.get("content").unwrap_or(&Value::Null);
                match content.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = content
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !text.is_empty() {
                            self.push_replay(Kind::User, text);
                        }
                    }
                    Some("image") => {
                        if let Some(last) = self.replayed.last_mut()
                            && last.kind == i32::from(Kind::User)
                        {
                            last.attachments.push(v1::ChatAttachment {
                                path: String::new(),
                                name: "Image".to_owned(),
                                media_type: content
                                    .get("mimeType")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                size_bytes: 0,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "agent_message_chunk" | "agent_thought_chunk" => {
                let kind = if kind == "agent_thought_chunk" {
                    Kind::Reasoning
                } else {
                    Kind::Assistant
                };
                let text = update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !text.is_empty() {
                    self.push_replay(kind, text);
                }
            }
            "tool_call" => {
                if let Some(item) = build_tool(update) {
                    self.replayed.push(item);
                }
            }
            "tool_call_update" => {
                let Some(tool_call_id) = update.get("toolCallId").and_then(Value::as_str) else {
                    return;
                };
                if let Some(item) = self
                    .replayed
                    .iter_mut()
                    .rev()
                    .find(|item| item.id == tool_call_id)
                {
                    apply_tool_update(item, update);
                }
            }
            _ => {}
        }
    }

    fn push_replay(&mut self, kind: Kind, text: &str) {
        self.next_item += 1;
        let mut item = items::text(format!("freehand-h{}", self.next_item), kind, text);
        item.at_unix_millis = 0;
        self.replayed.push(item);
    }

    fn notice(&mut self, out: &mut Out<Job>, text: &str) {
        self.next_item += 1;
        let mut item = items::text(format!("freehand-n{}", self.next_item), Kind::Notice, text);
        item.at_unix_millis = super::now_unix_millis();
        out.publish(Change::Item(item));
    }

    fn publish_state(&mut self, out: &mut Out<Job>) {
        // Freehand never waits on the user over ACP: no permission request, no
        // elicitation. The turn is only Working or Idle.
        let turn = if self.turn { Turn::Working } else { Turn::Idle };
        self.state.turn = turn.into();
        self.state.native_session_id.clone_from(&self.session);
        self.state.pane_id = out.pane_id().to_owned();
        self.state.adapter_id = ADAPTER_ID.to_owned();
        out.publish(Change::State(self.state.clone()));
    }
}

/// ACP's tool kinds as the chat's rows. Freehand marks only its bash tool
/// `execute`; everything else is `other`, guessed from its name.
fn tool_kind(kind: &str) -> ToolKind {
    match kind {
        "read" => ToolKind::Read,
        "edit" | "delete" | "move" => ToolKind::Edit,
        "execute" => ToolKind::Command,
        "fetch" => ToolKind::Web,
        "search" => ToolKind::Search,
        _ => ToolKind::Other,
    }
}

fn tool_verb(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Command => "run",
        ToolKind::Web => "fetch",
        ToolKind::Search => "search",
        _ => "tool",
    }
}

/// Freehand names each tool call with its argument description or its tool
/// name. Map the common names onto the chat's kinds so the row reads as what
/// it did.
fn kind_for_name(name: &str) -> ToolKind {
    let lower = name.to_ascii_lowercase();
    if lower.contains("bash") || lower.contains("shell") || lower.contains("exec") {
        ToolKind::Command
    } else if lower.contains("read") {
        ToolKind::Read
    } else if lower.contains("edit") || lower.contains("write") || lower.contains("patch") {
        ToolKind::Edit
    } else if lower.contains("search") || lower.contains("grep") || lower.contains("glob") {
        ToolKind::Search
    } else if lower.contains("fetch") || lower.contains("web") {
        ToolKind::Web
    } else {
        ToolKind::Other
    }
}

/// What the row acted on: the call's input, in a line.
fn detail_from_value(input: &Value) -> Option<String> {
    if let Some(object) = input.as_object() {
        for key in [
            "command",
            "cmd",
            "path",
            "file_path",
            "filePath",
            "pattern",
            "query",
            "url",
        ] {
            if let Some(text) = object.get(key).and_then(Value::as_str) {
                let one_line = text.lines().next().unwrap_or_default().trim().to_owned();
                if !one_line.is_empty() {
                    return Some(one_line.chars().take(200).collect());
                }
            }
        }
    }
    let text = match input {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let one_line = text.lines().next().unwrap_or_default().trim().to_owned();
    if one_line.is_empty() {
        None
    } else {
        Some(one_line.chars().take(200).collect())
    }
}

fn tool_detail(update: &Value) -> Option<String> {
    update.get("rawInput").and_then(detail_from_value)
}

fn status_of(status: &str) -> Status {
    match status {
        "completed" => Status::Ok,
        "failed" => Status::Failed,
        _ => Status::Running,
    }
}

/// A `tool_call` as a fresh row.
fn build_tool(update: &Value) -> Option<v1::ChatItem> {
    let tool_call_id = update.get("toolCallId").and_then(Value::as_str)?;
    let name = update
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.is_empty())
        .unwrap_or_default();
    let kind = match update.get("kind").and_then(Value::as_str) {
        Some("other") | None => kind_for_name(name),
        Some(kind) => tool_kind(kind),
    };
    let title = if kind == ToolKind::Other && !name.is_empty() {
        name.to_owned()
    } else {
        tool_verb(kind).to_owned()
    };
    let detail = tool_detail(update)
        .or_else(|| (!name.is_empty()).then(|| name.to_owned()))
        .unwrap_or_default();
    let mut item = items::tool(tool_call_id, kind, &title, detail);
    item.at_unix_millis = super::now_unix_millis();
    item.tool.as_mut().expect("a tool item").status = status_of(
        update
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )
    .into();
    Some(item)
}

/// Folds a `tool_call_update` into an existing row. Freehand's tool output
/// arrives as `content[0].content.text`.
fn apply_tool_update(item: &mut v1::ChatItem, update: &Value) -> bool {
    let Some(tool) = item.tool.as_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(status) = update.get("status").and_then(Value::as_str) {
        tool.status = status_of(status).into();
        changed = true;
    }
    if let Some(output) = update
        .pointer("/content/0/content/text")
        .and_then(Value::as_str)
    {
        let bounded: String = output.chars().take(16 * 1024).collect();
        tool.output_truncated = output.chars().count() > 16 * 1024;
        tool.output_preview = bounded;
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_reads_resume_continue_and_fork() {
        let provider = FreehandProvider;
        let plain = provider.launch(&[], None).expect("bare freehand is a chat");
        assert_eq!(plain.resume, Resume::Fresh);

        let resumed = provider
            .launch(&["--resume".to_owned(), "abc".to_owned()], None)
            .expect("--resume is a chat");
        assert_eq!(
            resumed.resume,
            Resume::Session {
                id: "abc".to_owned(),
                fork: false
            }
        );

        let forked = provider
            .launch(
                &["--resume".to_owned(), "abc".to_owned(), "--fork".to_owned()],
                None,
            )
            .expect("--resume --fork is a chat");
        assert_eq!(
            forked.resume,
            Resume::Session {
                id: "abc".to_owned(),
                fork: true
            }
        );

        let continued = provider
            .launch(&["-c".to_owned()], None)
            .expect("-c is a chat");
        assert_eq!(continued.resume, Resume::Latest);

        // The agent's own word for the session wins over the command line.
        let reported = provider
            .launch(&["--resume".to_owned(), "cli".to_owned()], Some("hook"))
            .expect("a reported session is a chat");
        assert_eq!(
            reported.resume,
            Resume::Session {
                id: "hook".to_owned(),
                fork: false
            }
        );
    }

    #[test]
    fn launch_refuses_subcommands_headless_and_version() {
        let provider = FreehandProvider;
        for arguments in [
            vec!["acp".to_owned()],
            vec!["web".to_owned()],
            vec!["login".to_owned()],
            vec!["sessions".to_owned()],
            vec!["-p".to_owned(), "fix the test".to_owned()],
            vec!["--version".to_owned()],
            vec!["fix the failing test".to_owned()],
        ] {
            assert!(
                provider.launch(&arguments, None).is_none(),
                "{arguments:?} should stay a terminal"
            );
        }
    }

    #[test]
    fn a_bash_tool_call_is_a_command_row() {
        let item = build_tool(&json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t1",
            "title": "Run the tests",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {"command": "cargo test", "description": "Run the tests"},
        }))
        .expect("a tool row");
        let tool = item.tool.expect("a tool");
        assert_eq!(tool.kind, i32::from(ToolKind::Command));
        assert_eq!(tool.status, i32::from(Status::Running));
        assert_eq!(tool.detail, "cargo test");
    }

    #[test]
    fn an_other_tool_call_guesses_its_kind_and_keeps_an_unmatched_name() {
        // A name carrying a keyword maps onto a kind and takes that kind's
        // verb as the title, as the DeepSeek Harness rows do.
        let searched = build_tool(&json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t2",
            "title": "Search the web",
            "kind": "other",
            "status": "in_progress",
        }))
        .expect("a tool row");
        assert_eq!(
            searched.tool.expect("a tool").kind,
            i32::from(ToolKind::Search)
        );

        // A name with no keyword stays an "other" row and keeps its name.
        let item = build_tool(&json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "t3",
            "title": "Summarize the document",
            "kind": "other",
            "status": "in_progress",
        }))
        .expect("a tool row");
        let tool = item.tool.expect("a tool");
        assert_eq!(tool.kind, i32::from(ToolKind::Other));
        assert_eq!(tool.title, "Summarize the document");
    }

    #[test]
    fn a_tool_update_folds_its_status_and_output() {
        let mut item = build_tool(&json!({
            "toolCallId": "t1", "title": "run", "kind": "execute", "status": "in_progress",
        }))
        .expect("a tool row");
        let changed = apply_tool_update(
            &mut item,
            &json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t1",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "all green"}}],
            }),
        );
        assert!(changed);
        let tool = item.tool.expect("a tool");
        assert_eq!(tool.status, i32::from(Status::Ok));
        assert_eq!(tool.output_preview, "all green");
    }

    #[test]
    fn prompt_parts_carry_text_and_inline_images() {
        let provider = FreehandProvider;
        let _ = provider;
        let held = Held {
            text: "look at this".to_owned(),
            item_id: "u1".to_owned(),
            attachments: vec![Attached {
                path: "/tmp/a.png".to_owned(),
                name: "a.png".to_owned(),
                media_type: "image/png".to_owned(),
                size: 10,
                inline: Some("Zm9v".to_owned()),
            }],
        };
        let freehand = Freehand::default();
        let parts = freehand.prompt_parts(&held);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image");
        assert_eq!(parts[1]["mimeType"], "image/png");
    }
}
