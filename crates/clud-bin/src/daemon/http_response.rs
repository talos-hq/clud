use super::*;

pub(super) fn respond_capability_bootstrap(request: Request, access: &DashboardAccess, path: &str) {
    let location = if path.is_empty() { "/" } else { path };
    request.respond(
        302,
        Vec::new(),
        &[
            ("Location", location),
            ("Set-Cookie", &access.cookie_header_value()),
            ("Cache-Control", "no-store"),
        ],
    );
}

pub(super) fn respond_html(request: Request, status: u16, body: &[u8]) {
    respond_with_content_type(request, status, body, "text/html; charset=utf-8");
}

pub(in crate::daemon) fn respond_json(request: Request, status: u16, body: &[u8]) {
    respond_with_content_type(request, status, body, "application/json");
}

pub(super) fn respond_text(request: Request, status: u16, body: &[u8]) {
    respond_with_content_type(request, status, body, "text/plain; charset=utf-8");
}

fn respond_with_content_type(request: Request, status: u16, body: &[u8], content_type: &str) {
    request.respond(
        status,
        body.to_vec(),
        &[
            ("Content-Type", content_type),
            ("Cache-Control", "no-store"),
        ],
    );
}

pub(in crate::daemon) fn read_body(request: &mut Request) -> io::Result<Vec<u8>> {
    // The HTTP server buffers the complete body within its deadline before
    // dispatch and rejects any body over the configured size limit.
    Ok(request.body().to_vec())
}

pub(super) fn json_error_bytes(message: &str) -> Vec<u8> {
    let payload = serde_json::json!({ "error": message });
    serde_json::to_vec(&payload).unwrap_or_else(|_| b"{\"error\":\"unknown\"}".to_vec())
}

pub(super) fn find_body_start(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
}
