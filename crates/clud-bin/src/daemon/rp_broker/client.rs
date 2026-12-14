use std::io;
use std::path::Path;
use std::time::Duration;

use kernal_api::async_engine::{RuntimeBuilder, RuntimeHandle};
use kernal_api::{IpcAsyncStream, IpcEndpoint};
use prost::Message;
use running_process::broker::adopt::AdoptError;
use running_process::broker::backend_sdk::read_daemon_identity_file;
use running_process::broker::client::{
    broker_disabled_by_env, BrokerClientError, ConnectBackendRequest,
};
use running_process::broker::doctor::default_broker_endpoint;
use running_process::broker::protocol::{
    hello_reply, ErrorCode, FramingError, Hello, HelloReply, CONTROL_PAYLOAD_PROTOCOL,
    PROTOCOL_VERSION,
};
use running_process::daemon_frame_v1::{
    DaemonFrame, DaemonFrameCodec, DaemonFrameDecode, DaemonFrameKind, DaemonPayloadEncoding,
};

use super::super::types::{DaemonRequest, DaemonResponse};
use super::{
    daemon_identity_path, decode_frame_lane_response, encode_frame_lane_request,
    errors::log_adopt_miss, CLUD_PAYLOAD_PROTOCOL, RUNNING_PROCESS_SERVICE_NAME,
};
use crate::sync::Deadline;

const CONNECT_BUDGET: Duration = Duration::from_millis(500);
const BROKER_BUDGET: Duration = Duration::from_secs(2);
const REQUEST_ID: u64 = 1;

/// A miss before sending the daemon request permits TCP fallback. Once the
/// write starts, the daemon may have dispatched the request even on I/O error.
pub(in crate::daemon) fn try_send_via_frame_lane(
    state_dir: &Path,
    request: &DaemonRequest,
    deadline: Deadline,
) -> io::Result<Option<DaemonResponse>> {
    if !matches!(broker_disabled_by_env(), Ok(false)) {
        return Ok(None);
    }
    let Some(identity) = read_daemon_identity_file(&daemon_identity_path(state_dir)) else {
        return Ok(None);
    };
    // This synchronous entry point can also be called from an async task.
    // In that case let the caller proceed on the bounded TCP path.
    if RuntimeHandle::current().is_ok() {
        return Ok(None);
    }
    let runtime = RuntimeBuilder::current_thread().enable_all().build()?;
    runtime
        .run_within(
            async {
                let Some(mut stream) = connect_backend(&identity.ipc_endpoint.path, deadline).await
                else {
                    return Ok(None);
                };
                let payload =
                    encode_frame_lane_request(request, format!("cli-{}", std::process::id()))?;
                let response =
                    exchange(&mut stream, CLUD_PAYLOAD_PROTOCOL, payload, deadline).await?;
                decode_frame_lane_response(response.payload()).map(Some)
            },
            deadline.remaining(),
        )
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "daemon frame deadline expired"))?
}

async fn connect_backend(cached_endpoint: &str, deadline: Deadline) -> Option<IpcAsyncStream> {
    #[cfg(test)]
    if let Some(endpoint) =
        std::env::var_os(running_process::broker::client::RUNNING_PROCESS_FAKE_BACKEND_ENV)
            .filter(|endpoint| !endpoint.is_empty())
    {
        return connect(&endpoint.to_string_lossy(), deadline).await.ok();
    }

    if let Ok(stream) = connect(cached_endpoint, deadline).await {
        return Some(stream);
    }
    let broker_endpoint = default_broker_endpoint().ok()?;
    let endpoint = match broker_backend(&broker_endpoint, deadline).await {
        Ok(endpoint) => endpoint,
        Err(err) => {
            log_adopt_miss(&AdoptError::Connect(err));
            return None;
        }
    };
    connect(&endpoint, deadline).await.ok()
}

async fn connect(endpoint: &str, deadline: Deadline) -> io::Result<IpcAsyncStream> {
    let endpoint = IpcEndpoint::new(endpoint)?;
    IpcAsyncStream::connect_within(&endpoint, deadline.remaining().min(CONNECT_BUDGET)).await
}

async fn broker_backend(endpoint: &str, deadline: Deadline) -> Result<String, BrokerClientError> {
    let deadline = Deadline::after(deadline.remaining().min(BROKER_BUDGET));
    let mut stream = connect(endpoint, deadline)
        .await
        .map_err(BrokerClientError::BrokerConnect)?;
    let version = env!("CARGO_PKG_VERSION");
    let request =
        ConnectBackendRequest::new(endpoint, RUNNING_PROCESS_SERVICE_NAME, version, version);
    let hello = Hello {
        client_min_protocol: PROTOCOL_VERSION,
        client_max_protocol: PROTOCOL_VERSION,
        service_name: request.service_name.into(),
        wanted_version: request.wanted_version.into(),
        request_id: "hello".into(),
        peer_pid: std::process::id(),
        client_lib_name: request.client_lib_name.into(),
        client_lib_version: request.client_lib_version.into(),
        ..Hello::default()
    };
    let response = exchange(
        &mut stream,
        CONTROL_PAYLOAD_PROTOCOL,
        hello.encode_to_vec(),
        deadline,
    )
    .await
    .map_err(FramingError::Io)?;
    let reply =
        HelloReply::decode(response.payload()).map_err(BrokerClientError::DecodeHelloReply)?;
    match reply.result {
        Some(hello_reply::Result::Negotiated(negotiated)) => Ok(negotiated.backend_pipe),
        Some(hello_reply::Result::Refused(refused)) => Err(BrokerClientError::Refused {
            code: ErrorCode::try_from(refused.code).unwrap_or(ErrorCode::Unspecified),
            reason: refused.reason,
            retry_after_ms: refused.retry_after_ms,
        }),
        None => Err(BrokerClientError::MissingHelloReplyResult),
    }
}

async fn exchange(
    stream: &mut IpcAsyncStream,
    protocol: u32,
    payload: Vec<u8>,
    deadline: Deadline,
) -> io::Result<DaemonFrame> {
    let invalid_data = |err| io::Error::new(io::ErrorKind::InvalidData, err);
    let request =
        DaemonFrameCodec::encode_request(protocol, payload, REQUEST_ID).map_err(invalid_data)?;
    stream
        .write_all_within(&request, deadline.remaining())
        .await?;

    let mut buffer = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let len = stream.read_within(&mut chunk, deadline.remaining()).await?;
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "daemon frame ended before reply",
            ));
        }
        buffer.extend_from_slice(&chunk[..len]);
        if let DaemonFrameDecode::Frame { frame, .. } =
            DaemonFrameCodec::decode(&buffer).map_err(invalid_data)?
        {
            if frame.request_id() != REQUEST_ID
                || frame.envelope_version() != PROTOCOL_VERSION
                || frame.kind_classification() != DaemonFrameKind::Response
                || frame.payload_protocol() != protocol
                || frame.payload_encoding_classification() != DaemonPayloadEncoding::None
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected daemon response frame",
                ));
            }
            return Ok(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::async_engine::{join_within, timeout};
    use kernal_api::IpcAsyncListener;

    #[test]
    fn partial_frame_expires_while_peer_holds_connection_open() {
        let temp = kernal_api::platform::fs::TemporaryDirectory::new().unwrap();
        let endpoint = super::super::endpoint_for_state_dir(temp.path()).unwrap();
        let endpoint = IpcEndpoint::new(endpoint.path).unwrap();
        let runtime = RuntimeBuilder::current_thread()
            .enable_all()
            .build()
            .unwrap();
        let test_budget = Duration::from_secs(5);
        runtime
            .run_within(
                async {
                    let listener = IpcAsyncListener::bind(&endpoint).unwrap();
                    let server = async {
                        let mut peer = timeout(test_budget, listener.accept())
                            .await
                            .unwrap()
                            .unwrap();
                        let request = DaemonFrameCodec::encode_request(
                            CLUD_PAYLOAD_PROTOCOL,
                            Vec::new(),
                            REQUEST_ID,
                        )
                        .unwrap();
                        let mut received = vec![0; request.len()];
                        peer.read_exact_within(&mut received, test_budget)
                            .await
                            .unwrap();
                        assert_eq!(received, request);
                        let response = DaemonFrameCodec::encode_response_to(
                            &DaemonFrame::request(CLUD_PAYLOAD_PROTOCOL, Vec::new())
                                .with_request_id(REQUEST_ID),
                            vec![42],
                        )
                        .unwrap();
                        peer.write_all_within(&response[..response.len() - 1], test_budget)
                            .await
                            .unwrap();
                        // Hold the connection until the client has dropped its end.
                        let mut extra = [0];
                        let _ = peer.read_within(&mut extra, test_budget).await;
                    };
                    let client = async {
                        let mut stream = IpcAsyncStream::connect_within(&endpoint, test_budget)
                            .await
                            .unwrap();
                        let error = exchange(
                            &mut stream,
                            CLUD_PAYLOAD_PROTOCOL,
                            Vec::new(),
                            Deadline::after(Duration::from_millis(200)),
                        )
                        .await
                        .unwrap_err();
                        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
                    };
                    join_within(server, client, test_budget).await.unwrap();
                },
                test_budget,
            )
            .unwrap();
    }
}
