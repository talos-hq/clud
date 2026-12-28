//! TCP request framing and peer I/O deadlines for the daemon.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::sync::{Deadline, DeadlineTcpStream};

use super::super::activity::DaemonActivity;
use super::super::api_session_lifecycle::ApiSessionLifecycle;
use super::super::checkout_claims::{
    enrich_reply_from_board, CheckoutClaimRegistry, CheckoutReply, CheckoutRequest,
    CLAIM_REGISTRY_BUSY,
};
use super::super::client_leases::ClientLeaseRegistry;
use super::super::daemon_events;
use super::super::gc_service::RegistryMsg;
use super::super::proc_sampler::ProcSamplerHandle;
use super::super::session_flags::{
    handle_session_flag_connection, SessionFlagRegistry, SessionFlagRequest,
};
use super::super::types::{DaemonRequest, DaemonResponse};
use super::super::wire_prost::{
    decode_daemon_request_line, encode_daemon_response_line, DaemonWireFormat, WireError,
};
use super::super::worker_registry::WorkerRegistry;
use super::{dispatch_daemon_request_with_id, request_op, response_op};

const REQUEST_READ_BUDGET: Duration = Duration::from_secs(5);
const RESPONSE_WRITE_BUDGET: Duration = Duration::from_secs(5);
const PRESENCE_POLL_INTERVAL: Duration = Duration::from_millis(500);

pub(super) struct TcpConnectionServices<'a> {
    pub(super) state_dir: &'a Path,
    pub(super) workers: &'a Arc<WorkerRegistry>,
    pub(super) gc_tx: Option<&'a mpsc::Sender<RegistryMsg>>,
    pub(super) shutdown_requested: &'a Arc<AtomicBool>,
    pub(super) proc_sampler: &'a ProcSamplerHandle,
    pub(super) client_leases: &'a ClientLeaseRegistry,
    pub(super) checkout_claims: &'a CheckoutClaimRegistry,
    pub(super) session_flags: &'a SessionFlagRegistry,
    pub(super) activity: &'a DaemonActivity,
    pub(super) api_lifecycle: &'a Arc<ApiSessionLifecycle>,
}

pub(super) fn handle_daemon_connection(
    stream: TcpStream,
    services: &TcpConnectionServices<'_>,
) -> io::Result<()> {
    let read = Deadline::after(REQUEST_READ_BUDGET);
    let mut reader = BufReader::new(DeadlineTcpStream::from_stream(stream, read, read));
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    if let Ok(request) = serde_json::from_str::<CheckoutRequest>(&line) {
        return handle_checkout_connection(
            &mut reader,
            services.checkout_claims,
            request,
            services.shutdown_requested,
        );
    }
    if let Ok(request) = serde_json::from_str::<SessionFlagRequest>(&line) {
        let stream = reader.get_mut();
        stream.set_write_deadline(Deadline::after(RESPONSE_WRITE_BUDGET));
        return handle_session_flag_connection(stream, services.session_flags, request);
    }
    let (request, response_format) = decode_daemon_request_line(&line).map_err(wire_error_to_io)?;
    let request_id = daemon_events::request_id();
    daemon_events::log_event(
        services.state_dir,
        "request_received",
        [
            ("request_id", json!(request_id)),
            ("request_op", json!(request_op(&request))),
            ("wire_format", json!(response_format_name(response_format))),
        ],
    );
    let started = Instant::now();
    let _job_guard = matches!(
        &request,
        DaemonRequest::Gc { .. } | DaemonRequest::ReapOrphans | DaemonRequest::AdoptKill { .. }
    )
    .then(|| services.activity.start_job());
    let response = dispatch_daemon_request_with_id(
        services.state_dir,
        services.workers,
        services.gc_tx,
        Some(services.proc_sampler),
        services.client_leases,
        services.api_lifecycle,
        request_id,
        request,
    );
    let is_shutdown = matches!(response, DaemonResponse::ShutdownAck { .. });
    let stream = reader.get_mut();
    stream.set_write_deadline(Deadline::after(RESPONSE_WRITE_BUDGET));
    let result = write_daemon_response(stream, &response, response_format);
    daemon_events::log_event(
        services.state_dir,
        "request_replied",
        [
            ("request_id", json!(request_id)),
            ("response_op", json!(response_op(&response))),
            ("duration_ms", json!(started.elapsed().as_millis())),
            (
                "write_error",
                json!(result.as_ref().err().map(|err| err.to_string())),
            ),
        ],
    );
    if is_shutdown {
        let _ = stream.shutdown(std::net::Shutdown::Write);
        services.shutdown_requested.store(true, Ordering::SeqCst);
    }
    result
}

pub(super) fn handle_checkout_connection(
    reader: &mut BufReader<DeadlineTcpStream>,
    claims: &CheckoutClaimRegistry,
    request: CheckoutRequest,
    shutdown_requested: &AtomicBool,
) -> io::Result<()> {
    let connection_id = daemon_events::request_id();
    let lookup_checkout = match &request {
        CheckoutRequest::Present { checkout, .. } | CheckoutRequest::Who { checkout, .. } => {
            Some(checkout.clone())
        }
        _ => None,
    };
    let (mut reply, presence) = claims.respond(connection_id, request).unwrap_or_else(|_| {
        (
            CheckoutReply::Refused {
                reason: CLAIM_REGISTRY_BUSY.into(),
                holder: None,
            },
            None,
        )
    });
    enrich_reply_from_board(&mut reply, lookup_checkout.as_ref());
    let stream = reader.get_mut();
    stream.set_write_deadline(Deadline::after(RESPONSE_WRITE_BUDGET));
    let mut result = serde_json::to_writer(&mut *stream, &reply)
        .map_err(io::Error::from)
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush());
    if result.is_ok() {
        if let Some(_presence) = presence {
            result = wait_for_presence_disconnect(reader, shutdown_requested);
        }
    }
    result
}

// Presence belongs to the live connection. Poll for daemon shutdown while
// preserving registrations for peers that remain connected and idle.
fn wait_for_presence_disconnect(
    reader: &mut BufReader<DeadlineTcpStream>,
    shutdown_requested: &AtomicBool,
) -> io::Result<()> {
    let mut bytes = [0; 1024];
    while !shutdown_requested.load(Ordering::SeqCst) {
        reader
            .get_mut()
            .set_read_deadline(Deadline::after(PRESENCE_POLL_INTERVAL));
        match reader.read(&mut bytes) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn write_daemon_response(
    stream: &mut DeadlineTcpStream,
    response: &DaemonResponse,
    format: DaemonWireFormat,
) -> io::Result<()> {
    let bytes = encode_daemon_response_line(response, format).map_err(wire_error_to_io)?;
    stream.write_all(&bytes)?;
    stream.flush()
}

fn wire_error_to_io(err: WireError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err)
}

fn response_format_name(format: DaemonWireFormat) -> &'static str {
    match format {
        DaemonWireFormat::Json => "json",
        DaemonWireFormat::Prost => "prost",
    }
}
