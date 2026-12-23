//! HTTP proxy resolution (environment + Windows Internet Settings) and
//! bounded HTTP `CONNECT` tunneling for remote-assistance sessions (#3380).

use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::fmt;
use std::io::{self, Read, Write};
use url::Url;

const MAX_CONNECT_RESPONSE_BYTES: usize = 8192;

/// Parsed HTTP proxy endpoint. Credentials never appear in `Debug` output or
/// user-facing diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct HttpProxy {
    pub host: String,
    pub port: u16,
    pub auth_header: Option<String>,
    pub ureq_url: String,
}

impl HttpProxy {
    /// Host and port only, safe for diagnostics.
    pub(super) fn display_endpoint(&self) -> String {
        format_authority(&self.host, self.port)
    }
}

impl fmt::Debug for HttpProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpProxy")
            .field("endpoint", &self.display_endpoint())
            .field("has_auth", &self.auth_header.is_some())
            .finish()
    }
}

pub(super) fn format_authority(host: &str, port: u16) -> String {
    let bare = host.trim_matches(['[', ']']);
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

/// Resolve the HTTP proxy applicable to `url` from environment variables first,
/// then from the host OS system proxy settings (Windows `Internet Settings`).
pub(super) fn resolve_for_url(url: &Url) -> Option<HttpProxy> {
    resolve_from_sources(
        url,
        |key| std::env::var(key).ok(),
        crate::platform::remote_proxy::system_http_proxy,
    )
}

pub(super) fn resolve_from_sources(
    url: &Url,
    env: impl Fn(&str) -> Option<String>,
    system_proxy: impl FnOnce() -> Option<(String, Option<String>)>,
) -> Option<HttpProxy> {
    let host = url.host_str()?.trim_matches(['[', ']']);
    let port = url.port_or_known_default();
    let scheme = url.scheme();
    let no_proxy = env("NO_PROXY").or_else(|| env("no_proxy"));
    if no_proxy
        .as_deref()
        .is_some_and(|rules| matches_no_proxy(host, port, rules))
    {
        return None;
    }
    if let Some(proxy) = resolve_from_env(scheme, &env) {
        return Some(proxy);
    }
    let (server, override_list) = system_proxy()?;
    if override_list
        .as_deref()
        .is_some_and(|rules| matches_windows_override(host, port, rules))
    {
        return None;
    }
    parse_windows_proxy_server(&server, scheme)
}

fn resolve_from_env(scheme: &str, env: &impl Fn(&str) -> Option<String>) -> Option<HttpProxy> {
    let vars: &[&str] = match scheme {
        "https" | "wss" => &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"],
        "http" | "ws" => &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"],
        _ => return None,
    };
    for key in vars {
        if let Some(raw) = env(key) {
            if let Some(proxy) = parse_http_proxy(&raw) {
                return Some(proxy);
            }
        }
    }
    None
}

/// Parse an HTTP proxy URL (`http://[user[:pass]@]host[:port]` or `host:port`).
/// Non-HTTP schemes such as `socks5://` return `None`.
pub(super) fn parse_http_proxy(raw: &str) -> Option<HttpProxy> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if let Some((scheme, _)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = Url::parse(&normalized).ok()?;
    let host = parsed.host_str()?.trim_matches(['[', ']']).to_owned();
    if host.is_empty() {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let (auth_header, ureq_url) = if !parsed.username().is_empty() || parsed.password().is_some() {
        let user = percent_decode(parsed.username());
        let pass = parsed.password().map(percent_decode).unwrap_or_default();
        let encoded = STANDARD.encode(format!("{user}:{pass}"));
        let authority = format_authority(&host, port);
        // ureq::Proxy::new expects raw (unencoded) `user:pass@host:port` with a
        // colon even when the password is empty.
        (
            Some(format!("Basic {encoded}")),
            format!("http://{user}:{pass}@{authority}"),
        )
    } else {
        (None, format!("http://{}", format_authority(&host, port)))
    };
    Some(HttpProxy {
        host,
        port,
        auth_header,
        ureq_url,
    })
}

/// Parse Windows `Internet Settings\ProxyServer` (`host:port` or
/// `http=h1:p1;https=h2:p2;...`).
pub(super) fn parse_windows_proxy_server(server: &str, target_scheme: &str) -> Option<HttpProxy> {
    let trimmed = server.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return parse_http_proxy(trimmed);
    }
    let mut http_entry = None;
    let mut https_entry = None;
    for part in trimmed.split(';') {
        let Some((scheme, value)) = part.trim().split_once('=') else {
            continue;
        };
        let value = value.trim();
        if scheme.eq_ignore_ascii_case("https") {
            https_entry = Some(value);
        } else if scheme.eq_ignore_ascii_case("http") {
            http_entry = Some(value);
        }
    }
    let selected = match target_scheme {
        "https" | "wss" => https_entry.or(http_entry),
        "http" | "ws" => http_entry,
        _ => None,
    }?;
    parse_http_proxy(selected)
}

fn matches_no_proxy(host: &str, port: Option<u16>, rules: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    for token in rules.split([',', ' ', '\t']) {
        let entry = token.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (pattern, rule_port) = split_host_port(entry);
        if rule_port.is_some() && rule_port != port {
            continue;
        }
        let pattern = pattern.trim_start_matches('.').to_ascii_lowercase();
        if pattern.is_empty() {
            continue;
        }
        if host_lower == pattern
            || host_lower
                .strip_suffix(&pattern)
                .is_some_and(|prefix| prefix.ends_with('.'))
        {
            return true;
        }
    }
    false
}

fn matches_windows_override(host: &str, port: Option<u16>, rules: &str) -> bool {
    let host_lower = host.to_ascii_lowercase();
    for token in rules.split(';') {
        let entry = token.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.eq_ignore_ascii_case("<local>") {
            if is_local_host(&host_lower) {
                return true;
            }
            continue;
        }
        let stripped = entry
            .split_once("://")
            .map_or(entry, |(_, rest)| rest)
            .trim_end_matches('/');
        let (pattern, rule_port) = split_host_port(stripped);
        if rule_port.is_some() && rule_port != port {
            continue;
        }
        if wildcard_match(&pattern.to_ascii_lowercase(), &host_lower) {
            return true;
        }
    }
    false
}

fn is_local_host(host_lower: &str) -> bool {
    host_lower == "localhost"
        || host_lower == "127.0.0.1"
        || host_lower == "::1"
        || (!host_lower.contains('.') && !host_lower.contains(':'))
}

fn split_host_port(entry: &str) -> (&str, Option<u16>) {
    if let Some(rest) = entry.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|value| value.parse::<u16>().ok());
            return (host, port);
        }
    }
    if let Some((host, port_str)) = entry.rsplit_once(':') {
        if !host.contains(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                return (host, Some(port));
            }
        }
    }
    (entry, None)
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star = None;
    let mut matched = 0usize;
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            matched = ti;
        } else if let Some(star_idx) = star {
            pi = star_idx + 1;
            matched += 1;
            ti = matched;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Establish an HTTP `CONNECT` tunnel over `stream` to `target_host:target_port`.
/// Reads headers one byte at a time until `\r\n\r\n` so no post-tunnel TLS bytes
/// are ever over-read into an internal buffer.
pub(super) fn tunnel_connect<S: Read + Write>(
    stream: &mut S,
    target_host: &str,
    target_port: u16,
    proxy: &HttpProxy,
    user_agent: &str,
) -> io::Result<()> {
    let authority = format_authority(target_host, target_port);
    let mut request = format!(
        "CONNECT {authority} HTTP/1.1\r\n\
         Host: {authority}\r\n\
         User-Agent: {user_agent}\r\n\
         Proxy-Connection: Keep-Alive\r\n"
    );
    if let Some(auth) = &proxy.auth_header {
        request.push_str("Proxy-Authorization: ");
        request.push_str(auth);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let header = read_http_headers(stream)?;
    let status = parse_status_code(&header).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "proxy {} returned an invalid CONNECT response",
                proxy.display_endpoint()
            ),
        )
    })?;
    match status {
        200 => Ok(()),
        407 => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "proxy {} requires authentication (HTTP 407)",
                proxy.display_endpoint()
            ),
        )),
        code => Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!(
                "proxy {} rejected CONNECT (HTTP {code})",
                proxy.display_endpoint()
            ),
        )),
    }
}

fn read_http_headers<S: Read>(stream: &mut S) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while buf.len() < MAX_CONNECT_RESPONSE_BYTES {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "proxy closed connection during CONNECT",
                ));
            }
            Ok(_) => {
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    return Ok(buf);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "proxy CONNECT response exceeded header limit",
    ))
}

fn parse_status_code(header: &[u8]) -> Option<u16> {
    let first_line = header.split(|&b| b == b'\n').next()?;
    let line = std::str::from_utf8(first_line).ok()?.trim_end_matches('\r');
    let mut parts = line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Cursor;

    #[test]
    fn env_proxy_resolution_honors_scheme_and_no_proxy() {
        let target = Url::parse("wss://clud.bot/ws/client?token=secret").unwrap();
        let env: HashMap<&str, &str> = [("HTTPS_PROXY", "http://alice:s3cr3t@127.0.0.1:8080")]
            .into_iter()
            .collect();
        let proxy = resolve_from_sources(&target, |k| env.get(k).map(|v| (*v).to_owned()), || None)
            .expect("HTTPS_PROXY should resolve for wss://");
        assert_eq!(proxy.host, "127.0.0.1");
        assert_eq!(proxy.port, 8080);
        assert_eq!(proxy.display_endpoint(), "127.0.0.1:8080");
        assert!(proxy.auth_header.as_deref().unwrap().starts_with("Basic "));
        assert!(
            !format!("{proxy:?}").contains("s3cr3t"),
            "Debug must redact proxy credentials: {proxy:?}"
        );

        let bypassed: HashMap<&str, &str> = [
            ("HTTPS_PROXY", "http://127.0.0.1:8080"),
            ("NO_PROXY", "example.com, .clud.bot"),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            resolve_from_sources(
                &target,
                |k| bypassed.get(k).map(|v| (*v).to_owned()),
                || None
            ),
            None
        );
    }

    #[test]
    fn windows_internet_settings_proxy_formats_and_overrides_work() {
        let https = Url::parse("https://clud.bot/api/remote/sessions").unwrap();
        let wss = Url::parse("wss://clud.bot/ws/client").unwrap();
        let local = Url::parse("http://127.0.0.1:8080/").unwrap();
        let intranet = Url::parse("https://intranet/").unwrap();

        // Single host:port
        let p = resolve_from_sources(
            &https,
            |_| None,
            || Some(("10.0.0.5:3128".into(), Some("<local>".into()))),
        )
        .unwrap();
        assert_eq!(p.display_endpoint(), "10.0.0.5:3128");

        // Per-scheme Windows syntax prefers https= for https/wss and falls back to http=
        let p = resolve_from_sources(
            &wss,
            |_| None,
            || {
                Some((
                    "http=proxy-http:8080;https=proxy-https:8443;ftp=proxy-ftp:21".into(),
                    None,
                ))
            },
        )
        .unwrap();
        assert_eq!(p.display_endpoint(), "proxy-https:8443");

        let p = resolve_from_sources(
            &wss,
            |_| None,
            || Some(("http=proxy-http:8080".into(), None)),
        )
        .unwrap();
        assert_eq!(p.display_endpoint(), "proxy-http:8080");

        // `<local>` bypasses loopback and dotless hostnames, but never public IPv6 literals
        let public_v6 = Url::parse("https://[2001:db8::1]/").unwrap();
        assert_eq!(
            resolve_from_sources(
                &public_v6,
                |_| None,
                || Some(("10.0.0.5:3128".into(), Some("<local>".into()))),
            )
            .unwrap()
            .display_endpoint(),
            "10.0.0.5:3128"
        );
        // Decoded percent-encoded passwords and username-only proxies build valid ureq proxies.
        let encoded = parse_http_proxy("http://alice:p%40ss@127.0.0.1:8080").unwrap();
        assert_eq!(encoded.ureq_url, "http://alice:p@ss@127.0.0.1:8080");
        assert!(ureq::Proxy::new(&encoded.ureq_url).is_ok());
        let user_only = parse_http_proxy("http://alice@127.0.0.1:8080").unwrap();
        assert_eq!(user_only.ureq_url, "http://alice:@127.0.0.1:8080");
        assert!(ureq::Proxy::new(&user_only.ureq_url).is_ok());
        assert!(resolve_from_sources(
            &local,
            |_| None,
            || Some(("10.0.0.5:3128".into(), Some("<local>".into()))),
        )
        .is_none());
        assert!(resolve_from_sources(
            &intranet,
            |_| None,
            || Some(("10.0.0.5:3128".into(), Some("<local>".into()))),
        )
        .is_none());

        // Wildcard override bypasses matching domain
        assert!(resolve_from_sources(
            &https,
            |_| None,
            || Some(("10.0.0.5:3128".into(), Some("*.bot;corp.local".into()))),
        )
        .is_none());
    }

    struct DuplexMock {
        written: Vec<u8>,
        reply: Cursor<Vec<u8>>,
    }

    impl Read for DuplexMock {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reply.read(buf)
        }
    }

    impl Write for DuplexMock {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn tunnel_connect_preserves_post_header_bytes_and_reports_407_redacted() {
        let proxy = parse_http_proxy("http://bob:topsecret@127.0.0.1:8080").unwrap();
        let mut mock = DuplexMock {
            written: Vec::new(),
            reply: Cursor::new(b"HTTP/1.1 200 Connection Established\r\n\r\nTLS_BYTES".to_vec()),
        };
        tunnel_connect(&mut mock, "clud.bot", 443, &proxy, "clud/test").unwrap();
        let sent = String::from_utf8(mock.written).unwrap();
        assert!(
            sent.starts_with("CONNECT clud.bot:443 HTTP/1.1\r\n"),
            "{sent}"
        );
        assert!(sent.contains("Host: clud.bot:443\r\n"), "{sent}");
        assert!(sent.contains("User-Agent: clud/test\r\n"), "{sent}");
        assert!(sent.contains("Proxy-Authorization: Basic "), "{sent}");
        let mut rest = Vec::new();
        mock.reply.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"TLS_BYTES", "must not over-read tunneled bytes");

        let mut denied = DuplexMock {
            written: Vec::new(),
            reply: Cursor::new(b"HTTP/1.1 407 Proxy Auth Required\r\n\r\n".to_vec()),
        };
        let err = tunnel_connect(&mut denied, "clud.bot", 443, &proxy, "clud/test").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("HTTP 407"), "{msg}");
        assert!(!msg.contains("topsecret"), "must redact password: {msg}");
    }
}
