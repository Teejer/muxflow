use serde_json::Value;
use tmux_agent_protocol::v1;

use super::{AgentAdapter, HookEntryShape, LaunchSpec, ParsedHook};

/// Microsoft's Freehand harness (`freehand`). Its lifecycle hooks live in the
/// `hooks` key of `~/.freehand/config.json`, in Freehand's own flat shape (one
/// `{command, timeout_s}` object per event), so this adapter uses
/// [`HookEntryShape::FlatCommands`] rather than the nested groups Claude Code
/// and Codex merge.
///
/// Freehand's hook surface is narrow. It has no permission prompts — its bash
/// tool runs with the user's permissions and nothing asks first — so it never
/// reports Blocked. It has no turn-start hook, so a turn that runs no command
/// is Idle the whole way through; only `post_bash` marks a turn as Working. The
/// gaps are documented in docs/agent-hooks.md.
pub(crate) struct FreehandAdapter;

impl AgentAdapter for FreehandAdapter {
    fn kind(&self) -> &'static str {
        "freehand"
    }

    fn legacy_kind(&self) -> v1::AgentAdapterKind {
        v1::AgentAdapterKind::Freehand
    }

    fn id(&self) -> &'static str {
        "freehand"
    }

    fn display_name(&self) -> &'static str {
        "Freehand"
    }

    fn executable(&self) -> &'static str {
        "freehand"
    }

    /// Freehand's whole configuration, including the `hooks` key the installer
    /// merges into. It is the user's file; the installer merges alongside it and
    /// never replaces it.
    fn hook_relative_path(&self) -> &'static str {
        ".freehand/config.json"
    }

    /// The Freehand hook events this app installs. Freehand also offers
    /// `pre_bash`, which is blocking (a non-zero exit refuses the command); it
    /// is left out so a Muxflow hook never adds latency to the model's commands.
    /// Freehand fires these from both the interactive TUI and `freehand acp`
    /// (its controller wires them), so a chat pane reports through them too.
    fn hook_events(&self) -> &'static [&'static str] {
        &[
            "on_session_start",
            "post_bash",
            "post_turn",
            "on_session_end",
        ]
    }

    /// Freehand's entries are flat `{command, timeout_s}` objects, not the
    /// nested `{hooks: [{type, command, timeout}]}` groups.
    fn hook_entry_shape(&self) -> HookEntryShape {
        HookEntryShape::FlatCommands
    }

    fn hook_trust_guidance(&self) -> &'static str {
        "Freehand runs the hook with your permissions and does not ask first. It reports only lifecycle state to muxflow; prompts, command output and model text never leave Freehand. The hooks are merged into the `hooks` key of ~/.freehand/config.json alongside your own settings."
    }

    /// Freehand is a Python console script (or a `uv tool` shim) whose process is
    /// `freehand`, in the interactive TUI, in `freehand acp`, or in
    /// `freehand web`. The executable's basename is the whole test; a
    /// `python -m freehand` is not detected.
    fn identifies_process(&self, command: &str) -> bool {
        let executable = command.split_ascii_whitespace().next().unwrap_or_default();
        executable.rsplit('/').next() == Some("freehand")
    }

    /// The interactive TUI is the default. `--resume ID` continues a named
    /// session; with no id, `freehand` starts a fresh one in the folder.
    fn launch(&self, native_session_id: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            program: self.executable(),
            arguments: native_session_id
                .map(|id| vec!["--resume".to_owned(), id.to_owned()])
                .unwrap_or_default(),
        }
    }

    /// `freehand --resume ID --fork` goes on in a copy; the source session stays
    /// as it was. Freehand names the copy itself, so there is no display-name
    /// option to pass.
    fn branch(&self, native_session_id: &str, _source_title: &str) -> LaunchSpec {
        LaunchSpec {
            program: self.executable(),
            arguments: vec![
                "--resume".to_owned(),
                native_session_id.to_owned(),
                "--fork".to_owned(),
            ],
        }
    }

    /// Freehand's hook payload carries its own event name under `event` (which
    /// [`super::hook_event_name`] already reads) and the session under
    /// `session`, not `session_id`. The mapping is coarse: Freehand has no
    /// turn-start hook and no permission prompts, so only `post_bash` marks a
    /// turn Working and every other event is Idle.
    fn parse_hook(&self, payload: &Value) -> Result<ParsedHook, &'static str> {
        let event = super::hook_event_name(payload)?;
        let lifecycle = match event {
            "on_session_start" | "post_turn" | "on_session_end" => v1::AgentLifecycleState::Idle,
            "post_bash" => v1::AgentLifecycleState::Working,
            _ => v1::AgentLifecycleState::Unknown,
        };
        Ok(ParsedHook {
            native_session_id: payload
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            lifecycle,
            authority_millis: super::HOOK_AUTHORITY_MILLIS,
            event_name: event.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freehand_events_map_to_lifecycle_states() {
        for (event, expected) in [
            ("on_session_start", v1::AgentLifecycleState::Idle),
            ("post_bash", v1::AgentLifecycleState::Working),
            ("post_turn", v1::AgentLifecycleState::Idle),
            ("on_session_end", v1::AgentLifecycleState::Idle),
            ("pre_bash", v1::AgentLifecycleState::Unknown),
        ] {
            let parsed = FreehandAdapter
                .parse_hook(&serde_json::json!({
                    "event": event,
                    "session": "freehand-session",
                    "cwd": "/tmp",
                }))
                .unwrap();
            assert_eq!(parsed.lifecycle, expected, "{event}");
            assert_eq!(parsed.native_session_id, "freehand-session");
            assert_eq!(parsed.event_name, event);
        }
    }

    #[test]
    fn freehand_process_detection_is_the_console_script() {
        for command in [
            "freehand",
            "/home/user/.local/bin/freehand acp",
            "/usr/local/bin/freehand --resume abc",
            "freehand web --port 8123",
        ] {
            assert!(FreehandAdapter.identifies_process(command), "{command}");
        }
        for command in ["freehandish", "/usr/bin/dash", "python -m freehand"] {
            assert!(!FreehandAdapter.identifies_process(command), "{command}");
        }
    }

    #[test]
    fn freehand_launches_the_tui_and_forks_with_resume() {
        assert!(FreehandAdapter.launch(None).arguments.is_empty());
        assert_eq!(
            FreehandAdapter.launch(Some("ses_1")).arguments,
            ["--resume", "ses_1"]
        );
        assert_eq!(
            FreehandAdapter.branch("ses_1", "Fix tests").arguments,
            ["--resume", "ses_1", "--fork"]
        );
        assert_eq!(
            FreehandAdapter.hook_entry_shape(),
            HookEntryShape::FlatCommands
        );
    }
}
