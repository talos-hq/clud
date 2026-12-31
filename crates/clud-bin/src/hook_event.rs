//! The harness lifecycle event a hook invocation serves.

/// A `PreToolUse` verdict (`permissionDecision`), in every harness's spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    Deny,
    Ask,
    Allow,
}

impl PermissionDecision {
    /// The verdict in a hook's JSON; `None` when it is absent or unknown.
    #[must_use]
    pub fn read(value: Option<&serde_json::Value>) -> Option<Self> {
        serde::Deserialize::deserialize(value?).ok()
    }
}

crate::wire_enum::wire_enum! {
    /// A hook event, as `clud-cmd-scan --event` and `hookEventName` spell it.
    ///
    /// A repo may declare hooks for any event its harness fires, so an event
    /// clud has no behavior for is kept as text and still reaches those hooks.
    pub enum HookEvent {
        /// Also what a bare `clud-cmd-scan` line serves.
        PreToolUse = "PreToolUse",
        PostToolUse = "PostToolUse",
        PostToolUseFailure = "PostToolUseFailure",
        /// Antigravity's event before each model call. It carries
        /// `lastUserInput`, the closest equivalent to `UserPromptSubmit`.
        PreInvocation = "PreInvocation",
        /// Carries the user's prompt.
        UserPromptSubmit = "UserPromptSubmit",
        Stop = "Stop",
        SessionEnd = "SessionEnd",
        SubagentStart = "SubagentStart",
        SubagentStop = "SubagentStop",
        WorktreeCreate = "WorktreeCreate",
        WorktreeRemove = "WorktreeRemove",
        /// The session cwd moved, including by an alias or a script that
        /// chdirs, which the `PreToolUse` scanner never sees.
        CwdChanged = "CwdChanged",
    }
}
