//! Request bodies shared by the daemon HTTP server and its clients.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::session_origin::SessionOrigin;

use super::api_session_inject::InjectionKind;
use super::api_sessions::ApiSessionBackend;

#[derive(Deserialize, Serialize)]
pub(super) struct CreateSessionRequest {
    pub(super) backend: ApiSessionBackend,
    pub(super) cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) safe: bool,
    /// The creating client declares its own origin. A request that does not
    /// is created by the daemon's own API entry point: `daemon`. `unknown` is
    /// reserved for records written before origins existed.
    #[serde(default = "daemon_origin")]
    pub(super) origin: SessionOrigin,
    /// Board id of the creating agent. The daemon files the new session's
    /// card on the bulletin board under it (docs/architecture/agent-board.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) board_parent: Option<String>,
}
fn daemon_origin() -> SessionOrigin {
    SessionOrigin::Daemon
}

#[derive(Deserialize)]
pub(super) struct SubmitTurnRequest {
    pub(super) message: String,
    #[serde(default)]
    pub(super) interrupt_running: bool,
}
#[derive(Deserialize, Serialize)]
pub(super) struct InjectTurnRequest {
    pub(super) message: String,
    #[serde(default)]
    pub(super) client_msg_id: Option<String>,
    #[serde(default)]
    pub(super) interrupt: bool,
    #[serde(default)]
    pub(super) from: Option<String>,
    #[serde(default)]
    pub(super) ticket: Option<String>,
    #[serde(default)]
    pub(super) kind: InjectionKind,
}
