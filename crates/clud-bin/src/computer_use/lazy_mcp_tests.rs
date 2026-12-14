use std::io::Cursor;
use std::sync::{mpsc, Mutex as TestMutex};

use super::*;

#[derive(Clone, Default)]
struct Buf(Arc<TestMutex<Vec<u8>>>);

impl Write for Buf {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Buf {
    fn messages(&self) -> Vec<Value> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
    fn out(&self) -> Out {
        Arc::new(Mutex::new(Box::new(self.clone())))
    }
}

fn snapshot() -> Snapshot {
    Snapshot::parse(
        r#"{"driver_version":"9.9.9",
            "initialize":{"protocolVersion":"2025-06-18","serverInfo":{"name":"cua-driver","version":"9.9.9"},"capabilities":{"tools":{}}},
            "tools/list":{"tools":[{"name":"list_windows","inputSchema":{"type":"object"}}]},
            "resources/list":{"resources":[]}}"#,
    )
    .unwrap()
}

/// A fake `cua-driver mcp`: answers initialize, tools/call and tools/list,
/// and records every line it received.
fn fake_driver(seen: Arc<TestMutex<Vec<Value>>>) -> DriverLink {
    let (to_driver, driver_in) = mpsc::channel::<Vec<u8>>();
    let (driver_out, from_driver) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        for line in driver_in {
            let message: Value = serde_json::from_slice(&line).unwrap();
            seen.lock().unwrap().push(message.clone());
            let result = match message["method"].as_str() {
                Some("initialize") => json!({ "serverInfo": { "version": "1.2.3" } }),
                Some("tools/call") => json!({ "content": [{ "type": "text", "text": "real" }] }),
                Some("tools/list") => json!({ "tools": [] }),
                Some("resources/list") => json!({ "resources": [] }),
                _ => continue,
            };
            let answer = json!({ "jsonrpc": "2.0", "id": message["id"], "result": result });
            driver_out
                .send(serde_json::to_vec(&answer).unwrap())
                .unwrap();
        }
    });
    DriverLink {
        send: Box::new(move |line| {
            to_driver
                .send(line.to_vec())
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        }),
        recv: Box::new(move |budget| match from_driver.recv_timeout(budget) {
            Ok(line) => ReadStatus::Line(line),
            Err(mpsc::RecvTimeoutError::Timeout) => ReadStatus::Timeout,
            Err(mpsc::RecvTimeoutError::Disconnected) => ReadStatus::Eof,
        }),
        finish: Box::new(|| 7),
        on_exit: Box::new(|| {}),
    }
}

struct Calls {
    provisions: Arc<TestMutex<u32>>,
    seen: Arc<TestMutex<Vec<Value>>>,
}

fn hooks(results: Vec<Result<(), String>>) -> (Hooks, Calls) {
    let provisions = Arc::new(TestMutex::new(0));
    let seen = Arc::new(TestMutex::new(Vec::new()));
    let calls = Calls {
        provisions: Arc::clone(&provisions),
        seen: Arc::clone(&seen),
    };
    let mut results = results.into_iter();
    let hooks = Hooks {
        provision: Box::new(move |sink| {
            *provisions.lock().unwrap() += 1;
            if let Some(mut sink) = sink {
                sink("computer use: cua-driver download: 1 MiB of 2 MiB");
            }
            results
                .next()
                .unwrap_or(Ok(()))
                .map(|()| PathBuf::from("/fake/cua-driver"))
        }),
        spawn: Box::new(move |_| Ok(fake_driver(Arc::clone(&seen)))),
    };
    (hooks, calls)
}

fn input(lines: &[Value]) -> Cursor<Vec<u8>> {
    let mut text = String::new();
    for line in lines {
        text.push_str(&line.to_string());
        text.push('\n');
    }
    Cursor::new(text.into_bytes())
}

fn initialize() -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "clientInfo": { "name": "claude" } } })
}

fn call(id: u64, token: Option<&str>) -> Value {
    let mut params = json!({ "name": "list_windows", "arguments": {} });
    if let Some(token) = token {
        params["_meta"] = json!({ "progressToken": token });
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params })
}

#[test]
fn listing_tools_never_downloads_the_driver() {
    let buf = Buf::default();
    let (hooks, calls) = hooks(vec![]);
    let lines = input(&[
        initialize(),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 3, "method": "ping" }),
    ]);
    assert_eq!(serve(lines, buf.out(), &snapshot(), hooks), 0);
    assert_eq!(*calls.provisions.lock().unwrap(), 0);
    let out = buf.messages();
    assert_eq!(out[0]["result"]["serverInfo"]["name"], "cua-driver");
    assert_eq!(
        out[0]["result"]["capabilities"]["tools"]["listChanged"],
        true
    );
    assert_eq!(out[1]["result"]["tools"][0]["name"], "list_windows");
    assert_eq!(out[2]["result"], json!({}));
}

#[test]
fn the_first_tool_call_installs_replays_initialize_and_proxies() {
    let buf = Buf::default();
    let (hooks, calls) = hooks(vec![]);
    let lines = input(&[
        initialize(),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        call(2, Some("tok")),
        call(3, None),
    ]);
    assert_eq!(serve(lines, buf.out(), &snapshot(), hooks), 7);
    assert_eq!(*calls.provisions.lock().unwrap(), 1);
    let seen = calls.seen.lock().unwrap().clone();
    let methods: Vec<_> = seen.iter().map(|m| m["method"].clone()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "tools/call"
        ]
    );
    assert_eq!(seen[0]["params"]["clientInfo"]["name"], "claude");
    let out = buf.messages();
    let progress = out
        .iter()
        .find(|m| m["method"] == "notifications/progress")
        .expect("progress notification");
    assert_eq!(progress["params"]["progressToken"], "tok");
    assert!(out
        .iter()
        .any(|m| m["method"] == "notifications/tools/list_changed"));
    for id in [2, 3] {
        let answer = out.iter().find(|m| m["id"] == id).expect("proxied answer");
        assert_eq!(answer["result"]["content"][0]["text"], "real");
    }
    assert!(
        !out.iter().any(|m| m["id"] == REPLAY_ID),
        "the replayed initialize answer must not reach the client"
    );
}

#[test]
fn a_failed_install_is_a_tool_error_and_the_next_call_retries() {
    let buf = Buf::default();
    let (hooks, calls) = hooks(vec![Err("stalled for 120 s".into())]);
    let lines = input(&[initialize(), call(2, None), call(3, None)]);
    serve(lines, buf.out(), &snapshot(), hooks);
    assert_eq!(*calls.provisions.lock().unwrap(), 2);
    let out = buf.messages();
    let failed = out.iter().find(|m| m["id"] == 2).unwrap();
    assert_eq!(failed["result"]["isError"], true);
    let text = failed["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("stalled for 120 s"), "{text}");
    assert!(text.contains("clud computer-use install"), "{text}");
    let retried = out.iter().find(|m| m["id"] == 3).unwrap();
    assert_eq!(retried["result"]["content"][0]["text"], "real");
}

#[test]
fn a_failed_install_on_a_non_tool_request_is_a_json_rpc_error() {
    let buf = Buf::default();
    let (hooks, _) = hooks(vec![Err("offline".into())]);
    let read = json!({ "jsonrpc": "2.0", "id": 4, "method": "resources/read",
                       "params": { "uri": "skill://cua-driver/SKILL.md" } });
    serve(input(&[initialize(), read]), buf.out(), &snapshot(), hooks);
    let out = buf.messages();
    let failed = out.iter().find(|m| m["id"] == 4).unwrap();
    assert_eq!(failed["error"]["code"], -32603);
}

#[test]
fn capture_snapshot_reads_the_drivers_answers() {
    let mut link = fake_driver(Arc::new(TestMutex::new(Vec::new())));
    let captured = capture_snapshot(&mut link).unwrap();
    assert_eq!(captured.driver_version, "1.2.3");
    assert_eq!(
        Snapshot::parse(&captured.to_document().to_string())
            .unwrap()
            .driver_version,
        "1.2.3"
    );
}

#[test]
fn bundled_snapshot_parses_and_lists_tools() {
    let bundled = Snapshot::bundled().unwrap();
    let tools = bundled.tools["tools"].as_array().unwrap();
    assert!(tools.len() > 10, "{} tools", tools.len());
    assert!(tools.iter().all(|tool| tool["name"].is_string()));
}

/// Bumping `pin::VERSION` without regenerating the snapshot fails here:
/// run `clud computer-use mcp-snapshot > crates/clud-bin/assets/computer-use/mcp-snapshot.json`
/// with the new driver installed.
#[test]
fn snapshot_matches_the_pin() {
    assert_eq!(
        Snapshot::bundled().unwrap().driver_version,
        crate::computer_use::pin::VERSION
    );
}

#[test]
fn timed_out_driver_initialization_finishes_the_child_and_answers_the_client() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let finished = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&finished);
    let output = Buf::default();
    let hooks = Hooks {
        provision: Box::new(|_| Ok(PathBuf::from("/fake/cua-driver"))),
        spawn: Box::new(move |_| {
            let flag = Arc::clone(&flag);
            Ok(DriverLink {
                send: Box::new(|_| Ok(())),
                recv: Box::new(|budget| {
                    assert!(!budget.is_zero());
                    assert!(budget <= DRIVER_REPLY_BUDGET);
                    ReadStatus::Timeout
                }),
                finish: Box::new(move || {
                    flag.store(true, Ordering::Release);
                    1
                }),
                on_exit: Box::new(|| panic!("failed initialization must not start the pump")),
            })
        }),
    };
    assert_eq!(
        serve(
            input(&[initialize(), call(2, None)]),
            output.out(),
            &snapshot(),
            hooks
        ),
        0
    );
    assert!(finished.load(Ordering::Acquire));
    let messages = output.messages();
    let reply = messages.iter().find(|message| message["id"] == 2).unwrap();
    assert_eq!(reply["result"]["isError"], true);
    assert!(reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("the cua driver reply timed out"));
}
