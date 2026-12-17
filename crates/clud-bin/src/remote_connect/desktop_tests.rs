use super::*;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Shared {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// A starter whose driver records every call and answers with `answer`.
fn fake(
    calls: Calls,
    answer: fn(&str) -> Result<Value, String>,
) -> Box<dyn Fn() -> Starter + Send> {
    Box::new(move || {
        let calls = Arc::clone(&calls);
        Box::new(move || {
            Ok(Box::new(move |tool: &str, args: &Value| {
                calls.lock().unwrap().push((tool.to_owned(), args.clone()));
                answer(tool)
            }) as Caller)
        }) as Starter
    })
}

fn ok_answer(_: &str) -> Result<Value, String> {
    Ok(json!({"content":[{"type":"text","text":"done"}]}))
}

fn refusing(_: &str) -> Result<Value, String> {
    Err("SECRET-driver-text".to_owned())
}

/// Poll until `n` events arrived or two seconds passed.
fn poll_for(desktop: &mut Desktop, console: &Console, n: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while events.len() < n && Instant::now() < deadline {
        events.extend(desktop.poll(console));
        std::thread::sleep(Duration::from_millis(2));
    }
    events
}

struct Harness {
    desktop: Desktop,
    console: Console,
    screen: Shared,
    calls: Calls,
}

impl Harness {
    fn new(answer: fn(&str) -> Result<Value, String>) -> Self {
        let calls = Calls::default();
        let screen = Shared::default();
        Self {
            desktop: Desktop::with(fake(Arc::clone(&calls), answer), true),
            console: Console::with_sink(screen.clone()),
            screen,
            calls,
        }
    }

    fn shown(&self) -> String {
        self.console.settle();
        self.screen.text()
    }

    fn request(&mut self) -> Option<Value> {
        self.desktop
            .on_request(Some("r1"), true, "Zach Vorhies", &self.console)
    }

    /// Request, say yes, and wait for the driver to start.
    fn activate(&mut self) -> Value {
        self.request();
        assert_eq!(self.desktop.on_line("y\n", &self.console), None);
        let events = poll_for(&mut self.desktop, &self.console, 1);
        assert_eq!(events.len(), 1, "{events:?}");
        events[0].clone()
    }

    fn act(&mut self, id: &str, action: Value) -> Option<Value> {
        self.desktop
            .on_action(&json!({"type":"desktop_action", "action_id":id, "action":action}))
    }
}

#[test]
fn state_events_carry_until_and_reason_and_nothing_else() {
    assert_eq!(
        state_event(Some("r"), Wire::Active(42)),
        json!({"type":"desktop_state","request_id":"r","state":"active","until":42})
    );
    assert_eq!(
        state_event(None, Wire::Unavailable(Reason::NoDesktop)),
        json!({"type":"desktop_state","state":"unavailable","reason":"no_desktop"})
    );
    assert_eq!(
        state_event(None, Wire::Denied),
        json!({"type":"desktop_state","state":"denied"})
    );
}

#[test]
fn every_action_is_aimed_at_the_primary_desktop() {
    for action in [
        json!({"kind":"click","x":10,"y":20}),
        json!({"kind":"key","key":"enter"}),
        json!({"kind":"hotkey","keys":["ctrl","c"]}),
        json!({"kind":"type","text":"hello"}),
        json!({"kind":"scroll","direction":"down"}),
    ] {
        let call = tool_call(&action).unwrap();
        assert_eq!(
            call.args["target"],
            json!({"kind":"desktop","display_id":"primary"}),
            "{action}"
        );
        assert!(!call.snapshot);
    }
}

#[test]
fn click_maps_button_count_and_modifiers() {
    let call = tool_call(&json!({
        "kind":"click","x":5.5,"y":7,"button":"right","count":2,"modifiers":["Shift"]
    }))
    .unwrap();
    assert_eq!(call.tool, "click");
    assert_eq!(call.args["x"], json!(5.5));
    assert_eq!(call.args["button"], "right");
    assert_eq!(call.args["count"], 2);
    assert_eq!(call.args["modifier"], json!(["shift"]));
}

#[test]
fn snapshot_dimension_is_clamped() {
    let call = tool_call(&json!({"kind":"snapshot","max_dimension":99_999})).unwrap();
    assert_eq!(call.tool, "get_desktop_state");
    assert!(call.snapshot);
    assert_eq!(call.args["max_image_dimension"], SNAPSHOT_MAX_DIM);
    let call = tool_call(&json!({"kind":"snapshot"})).unwrap();
    assert_eq!(call.args["max_image_dimension"], SNAPSHOT_DEFAULT_DIM);
}

#[test]
fn anything_off_the_allowlist_is_invalid() {
    for action in [
        json!({"kind":"kill_app","pid":1}),
        json!({"kind":"launch_app","name":"sh"}),
        json!({}),
        json!({"kind":"click","x":-1,"y":0}),
        json!({"kind":"click","x":1,"y":30000}),
        json!({"kind":"click","x":1,"y":1,"button":"back"}),
        json!({"kind":"click","x":1,"y":1,"count":4}),
        json!({"kind":"click","x":1,"y":1,"modifiers":["hyper"]}),
        json!({"kind":"key","key":"rm -rf"}),
        json!({"kind":"key","key":"f13"}),
        json!({"kind":"hotkey","keys":[]}),
        json!({"kind":"hotkey","keys":["a","b","c","d","e","f"]}),
        json!({"kind":"type","text":""}),
        json!({"kind":"type","text":"a\u{1b}[31m"}),
        json!({"kind":"type","text":"x".repeat(MAX_TEXT_CHARS + 1)}),
        json!({"kind":"scroll","direction":"sideways"}),
        json!({"kind":"scroll","direction":"up","amount":99}),
        json!({"kind":"scroll","direction":"up","x":1}),
    ] {
        assert_eq!(tool_call(&action).err(), Some("invalid"), "{action}");
    }
}

#[test]
fn keys_accept_named_function_and_printable_keys() {
    for key in ["Enter", "tab", "F1", "f12", "a", "7", "/", "super"] {
        assert!(valid_key(key), "{key}");
    }
    for key in ["", "f0", "enterr", "ab", "\u{7}"] {
        assert!(!valid_key(key), "{key:?}");
    }
}

#[test]
fn a_request_without_shell_control_is_unavailable_and_asks_nothing() {
    let mut h = Harness::new(ok_answer);
    let event = h
        .desktop
        .on_request(Some("r1"), false, "Zach Vorhies", &h.console);
    assert_eq!(event.unwrap()["reason"], "not_granted");
    assert!(!h.desktop.wants_line());
    assert!(h.shown().is_empty());
}

#[test]
fn a_host_without_a_desktop_is_unavailable() {
    let calls = Calls::default();
    let console = Console::with_sink(Shared::default());
    let mut desktop = Desktop::with(fake(calls, ok_answer), false);
    let event = desktop.on_request(Some("r1"), true, "Zach Vorhies", &console);
    assert_eq!(event.unwrap()["reason"], "no_desktop");
}

#[test]
fn the_question_names_the_operator_and_no_declines() {
    let mut h = Harness::new(ok_answer);
    assert_eq!(h.request().unwrap()["state"], "prompting");
    assert!(h.desktop.wants_line());
    let screen = h.shown();
    assert!(screen.contains("Zach Vorhies is asking to control your mouse and keyboard"));
    assert!(screen.contains("Allow mouse and keyboard control for Zach Vorhies?"));
    let event = h.desktop.on_line("\n", &h.console).unwrap();
    assert_eq!(event["state"], "denied");
    assert_eq!(event["request_id"], "r1");
    assert!(h.calls.lock().unwrap().is_empty());
}

#[test]
fn a_repeated_request_while_asking_changes_nothing() {
    let mut h = Harness::new(ok_answer);
    h.request();
    assert_eq!(h.request(), None);
}

#[test]
fn yes_starts_the_driver_and_reports_active_with_a_one_hour_cap() {
    let mut h = Harness::new(ok_answer);
    let event = h.activate();
    assert_eq!(event["state"], "active");
    let until = event["until"].as_u64().unwrap();
    let now = unix_now();
    assert!(until > now + CAP.as_secs() - 5 && until <= now + CAP.as_secs());
    assert!(h.desktop.is_active());
    assert!(h.shown().contains("now controls your mouse and keyboard"));
    // Asked again while active: the state, not a second question.
    assert_eq!(h.request().unwrap()["state"], "active");
}

#[test]
fn actions_before_activation_are_refused_without_touching_the_driver() {
    let mut h = Harness::new(ok_answer);
    let event = h.act("a1", json!({"kind":"key","key":"enter"})).unwrap();
    assert_eq!(
        event,
        json!({"type":"desktop_result","action_id":"a1","ok":false,"code":"not_active"})
    );
    h.request();
    let event = h.act("a2", json!({"kind":"key","key":"enter"})).unwrap();
    assert_eq!(event["code"], "not_active");
    assert!(h.calls.lock().unwrap().is_empty());
}

#[test]
fn an_active_action_reaches_the_driver_and_is_answered() {
    let mut h = Harness::new(ok_answer);
    h.activate();
    assert_eq!(h.act("a1", json!({"kind":"click","x":3,"y":4})), None);
    let events = poll_for(&mut h.desktop, &h.console, 1);
    assert_eq!(
        events,
        vec![json!({"type":"desktop_result","action_id":"a1","ok":true})]
    );
    let calls = h.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "click");
}

#[test]
fn an_invalid_action_is_answered_invalid_and_not_sent() {
    let mut h = Harness::new(ok_answer);
    h.activate();
    let event = h.act("a1", json!({"kind":"kill_app"})).unwrap();
    assert_eq!(event["code"], "invalid");
    assert!(h.calls.lock().unwrap().is_empty());
}

#[test]
fn a_driver_refusal_reports_only_a_code() {
    let mut h = Harness::new(refusing);
    h.activate();
    h.act("a1", json!({"kind":"type","text":"x"}));
    let events = poll_for(&mut h.desktop, &h.console, 1);
    assert_eq!(
        events,
        vec![json!({"type":"desktop_result","action_id":"a1","ok":false,"code":"refused"})]
    );
    assert!(!events[0].to_string().contains("SECRET"));
}

#[test]
fn a_driver_that_cannot_start_reports_unavailable() {
    let console = Console::with_sink(Shared::default());
    let starter: Box<dyn Fn() -> Starter + Send> =
        Box::new(|| Box::new(|| Err("no build for this OS".to_owned())) as Starter);
    let mut desktop = Desktop::with(starter, true);
    desktop.on_request(Some("r1"), true, "Zach Vorhies", &console);
    desktop.on_line("yes", &console);
    let events = poll_for(&mut desktop, &console, 1);
    assert_eq!(events[0]["state"], "unavailable");
    assert_eq!(events[0]["reason"], "driver_failed");
    assert!(!desktop.is_active());
}

#[test]
fn drop_turns_it_off_and_later_actions_are_refused() {
    let mut h = Harness::new(ok_answer);
    h.activate();
    let event = h.desktop.on_drop(&h.console).unwrap();
    assert_eq!(event["state"], "dropped");
    assert!(h.shown().contains("is off"));
    assert_eq!(
        h.act("a1", json!({"kind":"key","key":"a"})).unwrap()["code"],
        "not_active"
    );
    assert_eq!(h.desktop.report(), None);
}

#[test]
fn it_expires_after_the_cap() {
    let mut h = Harness::new(ok_answer);
    h.activate();
    h.desktop.force_expiry();
    let events = h.desktop.poll(&h.console);
    assert_eq!(events[0]["state"], "expired");
    assert!(!h.desktop.is_active());
}

#[test]
fn shutdown_cancels_an_open_question() {
    let mut h = Harness::new(ok_answer);
    h.request();
    h.desktop.shutdown(&h.console);
    assert!(!h.desktop.wants_line());
    assert!(h.shown().contains("request cancelled"));
}

#[test]
fn report_restates_where_it_stands_for_a_resumed_server() {
    let mut h = Harness::new(ok_answer);
    assert_eq!(h.desktop.report(), None);
    h.request();
    assert_eq!(h.desktop.report().unwrap()["state"], "prompting");
    h.desktop.on_line("y", &h.console);
    poll_for(&mut h.desktop, &h.console, 1);
    assert_eq!(h.desktop.report().unwrap()["state"], "active");
}

fn png_base64(width: u32, height: u32) -> String {
    let image = image::RgbImage::from_pixel(width, height, image::Rgb([10, 200, 30]));
    let mut png = Vec::new();
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut io::Cursor::new(&mut png), image::ImageFormat::Png)
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(png)
}

#[test]
fn a_snapshot_is_sent_as_jpeg_chunks_then_a_result() {
    let result = json!({"content":[
        {"type":"image","mimeType":"image/png","data":png_base64(640, 400)},
        {"type":"text","text":"Visible windows: pid=1 \"private title\""},
    ]});
    let events = result_events("s1", true, Ok(result));
    let (chunks, rest) = events.split_at(events.len() - 1);
    assert_eq!(
        rest[0],
        json!({"type":"desktop_result","action_id":"s1","ok":true})
    );
    assert!(!chunks.is_empty());
    assert!(chunks.last().unwrap()["last"].as_bool().unwrap());
    assert_eq!(chunks[0]["width"], 640);
    assert_eq!(chunks[0]["height"], 400);
    assert_eq!(chunks[0]["mime"], "image/jpeg");
    let joined: String = chunks.iter().map(|c| c["data"].as_str().unwrap()).collect();
    let jpeg = base64::engine::general_purpose::STANDARD
        .decode(joined)
        .unwrap();
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    // The driver's window list never leaves.
    assert!(!events
        .iter()
        .any(|e| e.to_string().contains("private title")));
}

#[test]
fn a_snapshot_without_an_image_is_refused() {
    let events = result_events(
        "s1",
        true,
        Ok(json!({"content":[{"type":"text","text":"x"}]})),
    );
    assert_eq!(
        events,
        vec![json!({"type":"desktop_result","action_id":"s1","ok":false,"code":"refused"})]
    );
}

/// The real driver end to end, read-only: start it the way a session does,
/// take one desktop snapshot, and check what the server would be sent.
/// Needs a display and the driver (downloaded on first use), so opt-in:
/// `soldr cargo test -p clud --lib -- --ignored real_driver_snapshot`.
#[test]
#[ignore = "needs an interactive desktop and the real cua-driver"]
fn real_driver_snapshot_round_trip() {
    let mut caller = driver_starter()().expect("driver starts");
    let call = tool_call(&json!({"kind":"snapshot","max_dimension":800})).unwrap();
    let result = caller(call.tool, &call.args);
    let events = result_events("live", true, result);
    let last = events.last().unwrap();
    assert_eq!(last["ok"], true, "{last}");
    let first = &events[0];
    assert_eq!(first["mime"], "image/jpeg");
    let (width, height) = (
        first["width"].as_u64().unwrap(),
        first["height"].as_u64().unwrap(),
    );
    assert!(
        width.max(height) <= 800 && width > 0 && height > 0,
        "{width}x{height}"
    );
    eprintln!(
        "live snapshot: {width}x{height}, {} frame(s)",
        events.len() - 1
    );
}
