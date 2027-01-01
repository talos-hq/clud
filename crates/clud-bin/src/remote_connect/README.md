# remote_connect/

Native client for `clud clud.bot` (the fixed-host alias), `clud remote connect clud.bot` and `clud connect clud.bot`
(`connect.rs`: the mode prompt and the proxy-only session). See
[remote assistance](../../../../docs/architecture/remote-assistance.md) for the
consent boundary, protocol and executable integration check.

- `mod.rs`: CLI action, `clud-remote` / `zach-help-me` argv[0] download-alias entry (`run_download_alias`), foreground session (`Link`: connected and
  reconnecting phases), heartbeat and local consent state, including the
  consent reconciliation after a resume.
- `resume.rs`: reconnecting after an unexpected loss: the resume window,
  jittered backoff, close-code meaning, the bounded outage buffer and the
  background `Reconnector`. See
  [session resume](../../../../docs/architecture/remote-assistance.md#session-resume).
- `console.rs`: the stdout worker: mirrors shell output to the client, prints
  notices and the connection banner (drawn over the bottom row and erased
  without a trace), and restores the local terminal, never blocking the
  session loop.
- `mirror.rs`: what of the shell's output the local terminal may see: drops
  queries, clipboard writes and input-reporting modes, keeps all drawing.
- `transport.rs`: session creation and first connection (retried on network
  failures for up to 60 s), same-origin bearer validation, HTTP/WebSocket TLS
  with bundled plus system roots, automatic fallback ladder (WebSocket → HTTPS
  chunked streaming, unreachable HTTP proxy → direct, DNS → cached peer, OS
  cert store → bundled roots) with explicit token-redacted stderr warnings, and
  the non-blocking session socket that queues what a slow link cannot take yet
  (`Socket::pump`, `backed_up`) and the loops' idle wait (`Idle`). See
  [a slow link is waited out](../../../../docs/architecture/remote-assistance.md#a-slow-link-is-waited-out).
- `http_stream.rs`: HTTPS chunked streaming fallback (`GET /api/remote/stream`
  SSE downlink + `POST /api/remote/send` batched keep-alive uplink) behind
  `transport::Socket` when WebSocket upgrades are blocked, preserving full E2E
  encryption and strict ChaCha20-Poly1305 counter ordering. Only the blank line
  that ends an SSE event releases it, so a cut connection never delivers a
  fragment (`http_stream_tests.rs`).
- `tls.rs`: TLS for the non-blocking session socket (`TlsStream`: unbounded
  send buffer, reads not held back by a full uplink) and the plain/TLS
  `Stream` the socket runs on.
- `e2e.rs`: end-to-end encryption of the session socket inside TLS
  (ephemeral X25519, HKDF-SHA256, ChaCha20-Poly1305 records); `transport::Socket`
  seals and opens every frame. See
  [end-to-end encryption](../../../../docs/architecture/remote-assistance.md#end-to-end-encryption).
- `bridge.rs`: loopback model endpoint that carries the agent's requests over
  the session socket (channel 2), past the hosting edge's HTTPS body firewall.
  See [model requests ride the session socket](../../../../docs/architecture/remote-assistance.md#model-requests-ride-the-session-socket).
- `proxy.rs`: ephemeral inference environment, credential isolation and
  foreground-only nested launch selection before local credential access.
- `proxy_config.rs`: HTTP proxy resolution (environment variables plus Windows
  `Internet Settings` registry proxy) and bounded HTTP `CONNECT` tunneling for
  remote HTTP and WebSocket connections (#3380).
- `startup_alias.rs`: immediate startup `clud` (`clud.exe`) alias materialization
  for `clud-remote` download-alias launches (drops a non-symlink hardlink/copy
  beside `clud-remote(.exe)`, stages a private `clud-remote-bin-*` directory for
  `PATH`, and exports `CLUD_EXE`).
- `terminal.rs`: consented shell PTY, binary streams, resize and cleanup through
  running-process and the existing platform boundary. The shell gets the
  running clud's directory first on PATH and `CLUD_EXE` set
  ([contract](../../../../docs/architecture/remote-assistance.md#clud-in-the-operators-shell)).
- `size.rs`: whose terminal sets the PTY's size: the local terminal's, when
  there is one and the server follows (`pty_size`), else the operator's. See
  [DD-229](../../../../docs/DESIGN_DECISIONS.md#dd-229-the-consenting-users-terminal-sets-the-remote-sessions-size).
- `sudo.rs`: "Request sudo" on the client: the `[y/N]` consent, the hidden
  password prompt, and the closed `sudo_state` set the server may hear.
- `peer.rs`: the sealed link to another clud session: its `[y/N]` consent, the
  key exchange per epoch and what a resume settles (#3731)
- `desktop.rs`: "Request Desktop Control": the `[y/N]` consent, the action
  allowlist mapped to cua tools on the primary desktop, the driver's worker
  thread, snapshot JPEG chunking and the closed `desktop_state` set. See
  [Desktop control](../../../../docs/architecture/remote-assistance.md#desktop-control).
- `leader.rs`: the portable half of `clud-remote-shell`, the PTY's session
  leader (`platform::remote_shell`): the client <-> leader line protocol,
  sudo output classification, the 60 s keep-alive and the 4-hour cap. See
  [Request sudo](../../../../docs/architecture/remote-assistance.md#request-sudo).
- `open_url.rs`: "Open Address": opens an operator-sent URL in the user's
  browser only while remote control is granted, and only `https://` or a
  loopback `http://` origin; the console reports every open or refusal.
- `paste.rs`: drops bracketed-paste markers while `?2004` is off, drops all
  mouse reports while mouse tracking (`?9`/`?1000`..`?1003`) is off, and always
  drops pure hover-motion mouse reports (`(cb & 35) == 35`, e.g. `^[[<35;...M`).

Called by `main.rs` before backend selection; registered in `args.rs`.
