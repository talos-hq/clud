use super::*;

/// The server as SPEC §4.2.7 describes it, between two clients.
struct Pair {
    sides: [Peer; 2],
    console: Console,
    /// Frames the relay saw: side they came from, event.
    relayed: Vec<(usize, Value)>,
    status: Vec<(usize, String)>,
    closed: Vec<(usize, String)>,
    epoch: u64,
    accepted: [bool; 2],
}

const LINK: &str = "link-1";

impl Peer {
    /// An event as it arrives from the server.
    fn on_event(
        &mut self,
        event: &Value,
        granted: bool,
        operator: &str,
        console: &Console,
    ) -> Option<Vec<Value>> {
        Some(self.handle(Event::parse(event)?, granted, operator, console))
    }
}

fn sink() -> Console {
    Console::with_sink(std::io::sink())
}

impl Pair {
    fn asked() -> Self {
        let mut pair = Self {
            sides: [Peer::new(), Peer::new()],
            console: sink(),
            relayed: Vec::new(),
            status: Vec::new(),
            closed: Vec::new(),
            epoch: 0,
            accepted: [false; 2],
        };
        for side in 0..2 {
            let host = ["box-b", "box-a"][side];
            let event =
                json!({"type":"peer_request", "link_id":LINK, "by":"Op", "peer":{"host":host}});
            assert_eq!(pair.event(side, &event), Vec::<Value>::new());
            pair.sides[side].poll(true, &pair.console);
            assert!(pair.sides[side].wants_line());
        }
        pair
    }

    fn linked() -> Self {
        let mut pair = Self::asked();
        pair.answer(0, "y");
        pair.answer(1, "y");
        assert!(pair.sealed(), "{:?}", pair.closed);
        pair
    }

    fn event(&mut self, side: usize, event: &Value) -> Vec<Value> {
        self.sides[side]
            .on_event(event, true, "Op", &self.console)
            .unwrap()
    }

    fn answer(&mut self, side: usize, line: &str) {
        let reply = self.sides[side].on_line(line, &self.console).unwrap();
        self.serve(vec![(side, reply)]);
    }

    /// Start an epoch on both sides; their replies, not yet relayed.
    fn open(&mut self) -> Vec<(usize, Value)> {
        self.epoch += 1;
        let mut out = Vec::new();
        for (side, role) in ["a", "b"].into_iter().enumerate() {
            let event =
                json!({"type":"peer_open", "link_id":LINK, "epoch":self.epoch, "role":role});
            out.extend(
                self.event(side, &event)
                    .into_iter()
                    .map(|reply| (side, reply)),
            );
        }
        out
    }

    fn serve(&mut self, mut queue: Vec<(usize, Value)>) {
        while !queue.is_empty() {
            let (side, event) = queue.remove(0);
            match event["type"].as_str().unwrap() {
                "peer_response" => {
                    self.accepted[side] = event["allow"] == true;
                    if self.accepted == [true, true] {
                        queue.extend(self.open());
                    }
                }
                "peer_frame" => {
                    self.relayed.push((side, event.clone()));
                    let replies = self.event(1 - side, &event);
                    queue.extend(replies.into_iter().map(|reply| (1 - side, reply)));
                }
                "peer_status" => {
                    self.status
                        .push((side, event["stage"].as_str().unwrap().to_owned()));
                }
                "peer_close" => {
                    self.closed
                        .push((side, event["reason"].as_str().unwrap().to_owned()));
                }
                other => panic!("unexpected {other}"),
            }
        }
    }

    fn sealed(&self) -> bool {
        self.sides.iter().all(is_sealed)
    }
}

fn is_sealed(peer: &Peer) -> bool {
    matches!(
        &peer.phase,
        Phase::Open(
            _,
            Epoch {
                keys: Keys::Sealed,
                ..
            }
        )
    )
}

fn is_idle(peer: &Peer) -> bool {
    matches!(peer.phase, Phase::Idle)
}

#[test]
fn both_users_accepting_makes_a_sealed_link() {
    let pair = Pair::linked();
    assert!(pair.closed.is_empty());
    for side in 0..2 {
        let stages: Vec<&str> = pair
            .status
            .iter()
            .filter(|(s, _)| *s == side)
            .map(|(_, stage)| &**stage)
            .collect();
        assert_eq!(stages, ["connecting", "checking"]);
    }
}

#[test]
fn the_question_names_the_other_computer_and_the_risk() {
    let [first, second, question] = consent_lines("Op", "box-b");
    assert!(first.contains("Op") && first.contains("box-b"), "{first}");
    assert!(
        second.contains("may run commands on this computer"),
        "{second}"
    );
    assert!(
        question.contains("box-b") && question.contains("[y/N]"),
        "{question}"
    );
}

#[test]
fn a_host_name_cannot_write_to_the_terminal() {
    let mut peer = Peer::new();
    let event =
        json!({"type":"peer_request", "link_id":LINK, "peer":{"host":"b\u{1b}[2J\nAllow? y"}});
    peer.on_event(&event, true, "Op", &sink()).unwrap();
    let host = &peer.request().unwrap().host;
    assert!(!host.contains(char::is_control), "{host:?}");
}

#[test]
fn nothing_opens_without_this_users_own_yes() {
    for line in ["n", "", "maybe"] {
        let mut pair = Pair::asked();
        pair.answer(0, line);
        pair.answer(1, "y");
        // A server that opens it anyway gets no key from the side that said no.
        assert!(pair.open().iter().all(|(side, _)| *side == 1), "{line:?}");
    }
    // Nor while the question is still open, nor for a link never asked about.
    assert!(Pair::asked().open().is_empty());
    let mut peer = Peer::new();
    let open = json!({"type":"peer_open", "link_id":LINK, "epoch":1, "role":"a"});
    assert!(peer
        .on_event(&open, true, "Op", &sink())
        .unwrap()
        .is_empty());
    assert!(is_idle(&peer));
}

#[test]
fn a_request_is_refused_without_control_or_while_linked() {
    let event = json!({"type":"peer_request", "link_id":"other", "peer":{}});
    let refused = vec![json!({"type":"peer_response", "link_id":"other", "allow":false})];
    let console = sink();
    assert_eq!(
        Peer::new().on_event(&event, false, "Op", &console),
        Some(refused.clone())
    );
    let mut pair = Pair::linked();
    assert_eq!(pair.event(0, &event), refused);
    assert!(pair.sealed());
}

#[test]
fn the_question_waits_for_another_open_question() {
    let mut peer = Peer::new();
    let console = sink();
    let event = json!({"type":"peer_request", "link_id":LINK, "peer":{}});
    peer.on_event(&event, true, "Op", &console).unwrap();
    peer.poll(false, &console);
    assert!(!peer.wants_line());
    peer.poll(true, &console);
    assert!(peer.wants_line());
}

#[test]
fn a_reconnect_starts_over_under_a_new_epoch() {
    let mut pair = Pair::linked();
    let old = pair.relayed.clone();
    let opened = pair.open();
    assert!(!pair.sealed());
    // A frame of the old epoch still in flight is not an attack.
    assert!(pair.event(1, &old[0].1).is_empty());
    pair.serve(opened);
    assert!(pair.sealed(), "{:?}", pair.closed);
    for (_, frame) in &pair.relayed[old.len()..] {
        assert!(old
            .iter()
            .all(|(_, before)| before["data"] != frame["data"]));
    }
    // An epoch that already started is not started again.
    pair.epoch -= 1;
    assert!(pair.open().is_empty());
}

/// Each way of tampering with the sealed frame `a` sends ends the link.
#[test]
fn replayed_reordered_altered_and_oversized_frames_are_refused() {
    type Tamper = fn(&mut Vec<u8>);
    let tampers: [(&str, Tamper); 5] = [
        ("altered", |bytes| *bytes.last_mut().unwrap() ^= 1),
        ("cut", |bytes| {
            bytes.pop();
        }),
        ("empty", Vec::clear),
        ("oversized", |bytes| bytes.resize(MAX_FRAME, 0)),
        ("none", |_| {}),
    ];
    for (name, tamper) in tampers {
        let mut pair = Pair::asked();
        pair.answer(0, "y");
        let reply = pair.sides[1].on_line("y", &pair.console).unwrap();
        assert_eq!(reply["allow"], true);
        let mut keys = pair.open();
        keys.retain(|(_, event)| event["type"] == "peer_frame");
        let [(_, key_a), (_, key_b)] = <[_; 2]>::try_from(keys).unwrap();
        let ready = pair.event(0, &key_b).remove(0);
        pair.event(1, &key_a);
        let mut bytes = STANDARD.decode(ready["data"].as_str().unwrap()).unwrap();
        tamper(&mut bytes);
        let replies = pair.event(1, &frame(LINK, 1, &bytes));
        if name == "none" {
            assert!(is_sealed(&pair.sides[1]));
            // The same record again: replayed, and so out of order.
            assert_eq!(pair.event(1, &ready), [close(LINK, "channel_failed")]);
        } else {
            assert_eq!(replies, [close(LINK, "channel_failed")], "{name}");
        }
        assert!(is_idle(&pair.sides[1]), "{name}");
    }
}

#[test]
fn sealed_records_open_only_in_order_and_only_on_the_other_side() {
    let (a, b) = (Handshake::new().unwrap(), Handshake::new().unwrap());
    let (key_a, key_b) = (a.peer_key(), b.peer_key());
    let mut a = a.finish_peer("x", true, &key_b).unwrap();
    let mut b = b.finish_peer("x", false, &key_a).unwrap();
    let first = a.seal(e2e::BINARY, b"secret-token").unwrap();
    let second = a.seal(e2e::BINARY, b"two").unwrap();
    assert!(!first.windows(12).any(|part| part == b"secret-token"));
    assert!(a.open(&first).is_err(), "reflected to its sender");
    assert!(b.open(&second).is_err(), "reordered");
    // A different link or epoch is a different key.
    let (c, d) = (Handshake::new().unwrap(), Handshake::new().unwrap());
    let (key_c, key_d) = (c.peer_key(), d.peer_key());
    let record = c
        .finish_peer("x", true, &key_d)
        .unwrap()
        .seal(e2e::BINARY, b"1")
        .unwrap();
    assert!(d
        .finish_peer("y", false, &key_c)
        .unwrap()
        .open(&record)
        .is_err());
    // A key that forces a known secret.
    assert!(Handshake::new()
        .unwrap()
        .finish_peer("x", true, &[0; 64])
        .is_none());
}

#[test]
fn the_server_closing_the_link_ends_it_in_every_phase() {
    for reason in ["refused", "operator", "disconnected", "rate", "revoked"] {
        let event = json!({"type":"peer_close", "link_id":LINK, "reason":reason});
        for mut pair in [Pair::asked(), Pair::linked()] {
            let other = json!({"type":"peer_close", "link_id":"other", "reason":reason});
            pair.event(0, &other);
            assert!(!is_idle(&pair.sides[0]));
            pair.event(0, &event);
            assert!(is_idle(&pair.sides[0]) && !pair.sides[0].wants_line());
        }
    }
}

#[test]
fn a_resume_settles_every_difference_with_the_server() {
    let console = sink();
    let record = |accepted: bool| json!({"state":"prompting", "link_id":LINK, "accepted":accepted});
    let none = json!({"state":"none"});

    // The answer was lost: it is sent again, and not once it is known.
    let mut pair = Pair::asked();
    pair.answer(0, "y");
    let again = pair.sides[0].on_resume(&record(false), &console);
    assert_eq!(again.unwrap()["allow"], true);
    assert_eq!(pair.sides[0].on_resume(&record(true), &console), None);

    // Still on screen: not asked twice.
    assert_eq!(pair.sides[1].on_resume(&record(false), &console), None);
    assert!(pair.sides[1].wants_line());

    // The server has forgotten the link, or never supported it.
    for record in [&none, &Value::Null] {
        let mut pair = Pair::linked();
        assert_eq!(pair.sides[0].on_resume(record, &console), None);
        assert!(is_idle(&pair.sides[0]));
    }

    // The question was lost: end it, so that the operator can ask again.
    let reply = Peer::new().on_resume(&record(false), &console);
    assert_eq!(reply, Some(close(LINK, "revoked")));
}

#[test]
fn other_events_are_left_to_their_own_flow() {
    let event = json!({"type":"sudo_request"});
    assert_eq!(Peer::new().on_event(&event, true, "Op", &sink()), None);
}
