//! Deadline-aware wire transport for the synchronous dashboard routes.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use kernal_api::async_engine::{self, OneshotSender, Runtime, RuntimeBuilder};
use kernal_api::http_server::{self, Limits, Response};
use tiny_http::Method;

use super::{
    DaemonActivity, DashboardCtx, HandlerSlot, TestRuntimeActivity, ACTIVE_HANDLERS,
    DASHBOARD_THREAD_STACK_BYTES, MAX_IN_FLIGHT_HANDLERS, MAX_REQUEST_BODY_BYTES,
    WORKER_REPLY_TIMEOUT,
};

const HEADER_BUDGET: Duration = Duration::from_secs(5);
const BODY_BUDGET: Duration = Duration::from_secs(5);
const WRITE_IDLE_BUDGET: Duration = Duration::from_secs(5);
const HANDLER_BUDGET: Duration = WORKER_REPLY_TIMEOUT.saturating_add(Duration::from_secs(10));
const CONNECTION_BUDGET: Duration = Duration::from_secs(90);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_secs(1);

pub(in crate::daemon) struct Request {
    inner: http_server::Request,
    method: Method,
    reply: OneshotSender<Response>,
}

impl Request {
    pub(super) fn method(&self) -> &Method {
        &self.method
    }

    pub(in crate::daemon) fn url(&self) -> &str {
        self.inner.target()
    }

    pub(in crate::daemon) fn header(&self, name: &str) -> Option<&str> {
        std::str::from_utf8(self.inner.header(name)?).ok()
    }

    pub(in crate::daemon) fn body(&self) -> &[u8] {
        self.inner.body()
    }

    pub(in crate::daemon) fn respond(self, status: u16, body: Vec<u8>, headers: &[(&str, &str)]) {
        let response = Response::new(status, body).and_then(|response| {
            headers
                .iter()
                .try_fold(response, |response, (name, value)| {
                    response.with_header(name, value)
                })
        });
        let response = response.unwrap_or_else(|error| {
            eprintln!("[clud] invalid dashboard response: {error}");
            error_response(500, r#"{"error":"invalid response"}"#)
        });
        let _ = self.reply.send(response);
    }
}

pub(super) struct DashboardServer {
    runtime: Runtime,
    server: http_server::Server,
}

impl DashboardServer {
    pub(super) fn bind() -> io::Result<(Self, u16)> {
        let runtime = RuntimeBuilder::current_thread().enable_all().build()?;
        let limits = Limits {
            // Incomplete requests consume network capacity. Keep separate
            // headroom for health and rejection ahead of application slots.
            max_connections: 2 * MAX_IN_FLIGHT_HANDLERS,
            max_request_body_bytes: MAX_REQUEST_BODY_BYTES,
            header_timeout: HEADER_BUDGET,
            body_timeout: BODY_BUDGET,
            handler_timeout: HANDLER_BUDGET + Duration::from_secs(1),
            write_timeout: WRITE_IDLE_BUDGET,
            connection_timeout: CONNECTION_BUDGET,
            ..Limits::default()
        };
        let address = SocketAddr::from(([127, 0, 0, 1], 0));
        let server = runtime
            .run_within(http_server::Server::bind(address, limits), HEADER_BUDGET)
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dashboard bind timed out"))??;
        let port = server.local_addr()?.port();
        Ok((Self { runtime, server }, port))
    }

    pub(super) fn serve(
        self,
        ctx: Arc<DashboardCtx>,
        test_activity: Option<TestRuntimeActivity>,
        activity: Option<DaemonActivity>,
        shutdown: Option<Arc<AtomicBool>>,
    ) {
        let mut serving = std::pin::pin!(self.server.serve(move |request| {
            dispatch(
                request,
                Arc::clone(&ctx),
                test_activity.clone(),
                activity.clone(),
            )
        }));
        // Keep this listener and its in-flight connections across timed polls.
        // Dropping the owned serving future closes the listener on daemon shutdown.
        while !shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            match self
                .runtime
                .run_within(serving.as_mut(), SHUTDOWN_POLL_INTERVAL)
            {
                Ok(Ok(())) => return,
                Ok(Err(error)) => {
                    eprintln!("[clud] dashboard listener stopped: {error}");
                    return;
                }
                Err(_) => {}
            }
        }
    }
}

async fn dispatch(
    inner: http_server::Request,
    ctx: Arc<DashboardCtx>,
    test_activity: Option<TestRuntimeActivity>,
    activity: Option<DaemonActivity>,
) -> Response {
    let (reply, mut receiver) = async_engine::oneshot_channel();
    let method = inner
        .method()
        .parse()
        .expect("HTTP parser validated the method token");
    let health = method == Method::Get && inner.path() == "/v1/health";
    let request = Request {
        inner,
        method,
        reply,
    };
    let connection_guard = activity.as_ref().map(DaemonActivity::start_connection);
    let activity_guard = test_activity
        .as_ref()
        .map(TestRuntimeActivity::start_request);
    if health {
        ctx.serve(request);
    } else {
        let Some(slot) = HandlerSlot::try_acquire(&ACTIVE_HANDLERS, MAX_IN_FLIGHT_HANDLERS) else {
            return error_response(
                503,
                r#"{"code":"busy","message":"too many requests in flight"}"#,
            );
        };
        if let Err(error) = thread::Builder::new()
            .name("clud-http-handler".to_string())
            .stack_size(DASHBOARD_THREAD_STACK_BYTES)
            .spawn(move || {
                let _slot = slot;
                let _connection_guard = connection_guard;
                let _activity_guard = activity_guard;
                ctx.serve(request);
            })
        {
            eprintln!("[clud] note: dashboard handler thread spawn failed: {error}");
        }
    }
    match receiver.recv_within(HANDLER_BUDGET).await {
        Ok(response) => response,
        Err(async_engine::RecvTimeoutError::TimedOut) => {
            error_response(504, r#"{"error":"request handler timed out"}"#)
        }
        Err(async_engine::RecvTimeoutError::Disconnected) => {
            error_response(500, r#"{"error":"request handler terminated"}"#)
        }
    }
}

fn error_response(status: u16, body: &str) -> Response {
    Response::new(status, body.as_bytes())
        .and_then(|response| response.with_header("Content-Type", "application/json"))
        .and_then(|response| response.with_header("Cache-Control", "no-store"))
        .expect("valid static dashboard error response")
}

#[cfg(test)]
pub(crate) struct TestHttpServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(test)]
impl TestHttpServer {
    pub(super) fn start(handler: impl Fn(Request) + Send + Sync + 'static) -> Self {
        let (server, port) = DashboardServer::bind().expect("bind test http server");
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let handler = Arc::new(handler);
        let thread = thread::spawn(move || {
            let mut serving = std::pin::pin!(server.server.serve(move |inner| {
                let handler = Arc::clone(&handler);
                async move {
                    let (reply, mut receiver) = async_engine::oneshot_channel();
                    let method = inner
                        .method()
                        .parse()
                        .expect("HTTP parser validated the method token");
                    handler(Request {
                        inner,
                        method,
                        reply,
                    });
                    match receiver.recv_within(HANDLER_BUDGET).await {
                        Ok(response) => response,
                        Err(async_engine::RecvTimeoutError::TimedOut) => {
                            error_response(504, r#"{"error":"request handler timed out"}"#)
                        }
                        Err(async_engine::RecvTimeoutError::Disconnected) => {
                            error_response(500, r#"{"error":"request handler terminated"}"#)
                        }
                    }
                }
            }));
            while !stop.load(Ordering::Acquire) {
                match server
                    .runtime
                    .run_within(serving.as_mut(), Duration::from_millis(50))
                {
                    Ok(Ok(())) | Ok(Err(_)) => return,
                    Err(_) => {}
                }
            }
        });
        Self {
            addr,
            shutdown,
            thread: Some(thread),
        }
    }

    pub(crate) fn addr(&self) -> SocketAddr {
        self.addr
    }
}

#[cfg(test)]
impl Drop for TestHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = crate::sync::join(handle, crate::sync::Deadline::after(Duration::from_secs(2)));
        }
    }
}
