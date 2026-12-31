//! The harness lifecycle event a hook invocation serves.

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
