use super::env_file::{add_peer, remove_peer, remove_port, Listener};
use super::fake::FakeHermes;
use super::*;
use std::io::{Read as _, Write as _};

fn token(fill: char) -> Token {
    Token::parse(&String::from(fill).repeat(43)).unwrap()
}

fn peer() -> Peer {
    Peer::new(
        "Box.B",
        "http://192.0.2.7:9900".into(),
        token('i'),
        token('o'),
    )
}

const SERVING: &str =
    "A2A_PORT=9900\nA2A_HOST=0.0.0.0\nA2A_PEER_TOKENS=al:altoken\nA2A_TRUSTED_PEERS=al\n";

fn local(env: &str) -> Local<FakeHermes> {
    Local::open(FakeHermes::new("box-a", env)).unwrap()
}

/// The verdict when the peer presents `sent` from another machine.
fn verdict(local: &Local<FakeHermes>, given: &Token, sent: &Token) -> Verdict {
    judge(&Evidence {
        callee: local.self_probe(given).unwrap(),
        caller: local.host().answer(sent.expose(), true),
        card: Some("box-a"),
        expected: "box-a",
    })
}

#[test]
fn every_row_of_the_verdict_table() {
    use Probe::{NoAnswer, Status};
    let rows = [
        (NoAnswer, Status(200), Some("a"), Verdict::GatewayDown),
        (Status(401), Status(401), Some("a"), Verdict::TokenNotLoaded),
        // A token without a name: the gateway stops listening to others.
        (Status(401), NoAnswer, None, Verdict::TokenNotLoaded),
        (
            Status(403),
            Status(403),
            Some("a"),
            Verdict::PeerNameNotTrusted,
        ),
        (Status(200), NoAnswer, None, Verdict::Unreachable),
        (
            Status(200),
            Status(200),
            Some("third"),
            Verdict::WrongMachine,
        ),
        (Status(200), Status(401), None, Verdict::WrongMachine),
        (
            Status(200),
            Status(401),
            Some("a"),
            Verdict::TokenDiffersBetweenSides,
        ),
        (Status(200), Status(200), Some("a"), Verdict::Ok),
        (Status(200), Status(500), Some("a"), Verdict::Unknown),
        (Status(500), Status(200), Some("a"), Verdict::Unknown),
    ];
    for (callee, caller, card, want) in rows {
        let got = judge(&Evidence {
            callee,
            caller,
            card,
            expected: "a",
        });
        assert_eq!(got, want, "{callee:?} {caller:?} {card:?}");
    }
}

#[test]
fn adding_a_peer_works_both_ways_and_keeps_the_others() {
    let local = local(SERVING);
    local.add(&peer()).unwrap();
    let hermes = local.host();
    assert_eq!(verdict(&local, &token('i'), &token('i')), Verdict::Ok);
    assert_eq!(hermes.answer("altoken", true), Probe::Status(200));
    let yaml = hermes.yaml.borrow();
    assert_eq!(yaml["a2a_agents.clud-box-b.url"], "http://192.0.2.7:9900");
    assert_eq!(yaml["a2a_agents.clud-box-b.auth.type"], "bearer");
    assert_eq!(
        yaml["a2a_agents.clud-box-b.auth.token"],
        "${A2A_TOKEN_CLUD_BOX_B}"
    );
    assert_eq!(hermes.value("A2A_TOKEN_CLUD_BOX_B"), token('o').expose());
}

#[test]
fn each_fault_gets_its_own_verdict() {
    let local = local(SERVING);
    local.add(&peer()).unwrap();
    let (good, other) = (token('i'), token('x'));
    assert_eq!(
        verdict(&local, &good, &other),
        Verdict::TokenDiffersBetweenSides
    );
    let hermes = local.host();
    let env = hermes.settings();
    std::fs::write(hermes.path(), env.replace("al,clud-box-b", "al")).unwrap();
    // Written but not applied: the recorded meeting failure, mirrored.
    assert_eq!(verdict(&local, &good, &good), Verdict::Ok);
    hermes.apply();
    assert_eq!(verdict(&local, &good, &good), Verdict::PeerNameNotTrusted);
    std::fs::write(
        hermes.path(),
        env.replace("clud-box-b:", "").replace("al:altoken,", ""),
    )
    .unwrap();
    hermes.apply();
    assert_eq!(verdict(&local, &good, &good), Verdict::TokenNotLoaded);
    hermes.running.set(false);
    assert_eq!(verdict(&local, &good, &good), Verdict::GatewayDown);
}

#[test]
fn a_gateway_that_is_not_told_gets_until_its_next_look() {
    for (looks_after, want) in [(Some(15), Verdict::Ok), (None, Verdict::TokenNotLoaded)] {
        let local = local(SERVING);
        local.host().applies_on_set.set(false);
        local.host().looks_after.set(looks_after);
        local.add(&peer()).unwrap();
        assert_eq!(verdict(&local, &token('i'), &token('i')), want);
    }
}

#[test]
fn a_stopped_gateway_is_configured_without_waiting() {
    let local = local(SERVING);
    local.host().running.set(false);
    local.host().looks_after.set(Some(0));
    local.add(&peer()).unwrap();
    assert_eq!(local.host().looks_after.get(), Some(0), "it paused");
    assert_eq!(
        verdict(&local, &token('i'), &token('i')),
        Verdict::GatewayDown
    );
}

#[test]
fn removing_a_peer_revokes_its_token_at_once_and_restores_everything() {
    for env in [
        "",
        "# mine\nOTHER=1\n",
        SERVING,
        "A2A_PORT=\"9901\" # keep\r\nexport A2A_HOST='localhost'\r\n",
        "A2A_PORT=9900\nA2A_PEER_TOKENS=al:altoken",
        "A2A_HOST=192.0.2.1\nA2A_PORT=9900\nA2A_PEER_TOKENS=al:altoken\n",
    ] {
        let local = local(env);
        let added = local.add(&peer()).unwrap();
        assert_eq!(
            verdict(&local, &token('i'), &token('i')),
            Verdict::Ok,
            "{env:?}"
        );
        local.remove(&added).unwrap();
        let want = if env.is_empty() || env.ends_with('\n') {
            env.to_owned()
        } else {
            format!("{env}\n")
        };
        // A file without a final newline may gain one; nothing else changes.
        assert!(
            [env, &want].contains(&local.host().settings().as_str()),
            "{env:?}"
        );
        assert!(local.host().yaml.borrow().is_empty());
        assert_ne!(
            local.host().answer(token('i').expose(), true),
            Probe::Status(200),
            "{env:?}"
        );
    }
}

#[test]
fn a_failure_at_any_command_leaves_nothing_behind() {
    for part in [".url", ".auth.type", ".auth.token", "A2A_PORT"] {
        let local = local(SERVING);
        *local.host().fail_on.borrow_mut() = Some(part.to_owned());
        assert!(local.add(&peer()).is_err(), "{part}");
        assert_eq!(local.host().settings(), SERVING, "{part}");
        assert!(local.host().yaml.borrow().is_empty(), "{part}");
    }
}

#[test]
fn no_command_line_or_debug_output_carries_a_token() {
    let local = local(SERVING);
    let added = local.add(&peer()).unwrap();
    local.remove(&added).unwrap();
    let seen = format!(
        "{:?} {:?} {added:?}",
        local.host().commands.borrow(),
        peer()
    );
    for secret in [token('i'), token('o')] {
        assert!(!seen.contains(secret.expose()), "{seen}");
    }
}

#[test]
fn adding_again_replaces_the_peers_old_token() {
    let local = local(SERVING);
    local.add(&peer()).unwrap();
    let again = Peer::new("box.b", peer().url, token('n'), token('o'));
    local.add(&again).unwrap();
    assert_eq!(verdict(&local, &token('n'), &token('n')), Verdict::Ok);
    assert_eq!(
        local.host().answer(token('i').expose(), true),
        Probe::Status(401)
    );
    assert_eq!(local.host().value("A2A_TRUSTED_PEERS"), "al,clud-box-b");
}

fn trust_after(env: &str, yaml: &[&str]) -> String {
    let yaml: Vec<String> = yaml.iter().map(|name| (*name).to_owned()).collect();
    let (text, undo) = add_peer(env, "p", &token('i'), &token('o'), &yaml).unwrap();
    let back = remove_port(&remove_peer(&text, "p", &undo).unwrap(), &undo);
    assert_eq!(back, env);
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("A2A_TRUSTED_PEERS="));
    line.unwrap().to_owned()
}

#[test]
fn a_new_trust_list_neither_locks_out_nor_lets_in_anyone_else() {
    // On loopback without a list, every token holder was trusted.
    assert_eq!(trust_after("A2A_PEER_TOKENS=al:t,bo:u\n", &[]), "al,bo,p");
    assert_eq!(trust_after("A2A_BEARER_TOKEN=t\n", &[]), "ip:127.0.0.1,p");
    // On a network address without a list, nobody was.
    assert_eq!(
        trust_after("A2A_HOST=0.0.0.0\nA2A_PEER_TOKENS=al:t\n", &[]),
        "p"
    );
    // The list in config.yaml is what counted.
    assert_eq!(trust_after("A2A_PEER_TOKENS=al:t,bo:u\n", &["bo"]), "bo,p");
}

#[test]
fn removal_keeps_what_the_user_changed_meanwhile() {
    let (text, undo) = add_peer("", "p", &token('i'), &token('o'), &[]).unwrap();
    let edited = text
        .replace("0.0.0.0", "192.0.2.1")
        .replace("PEERS=p", "PEERS=p,new")
        + "MORE=1\n";
    let left = remove_port(&remove_peer(&edited, "p", &undo).unwrap(), &undo);
    assert_eq!(left, "A2A_HOST=192.0.2.1\nA2A_TRUSTED_PEERS=new\nMORE=1\n");
}

#[test]
fn a_value_clud_cannot_rewrite_is_left_alone() {
    let env = "A2A_PEER_TOKENS=\"al:to ken\"\n";
    let local = local(env);
    assert!(matches!(local.add(&peer()), Err(Error::Unsupported(_))));
    assert_eq!(local.host().settings(), env);
}

#[test]
fn the_last_assignment_wins_like_in_hermes() {
    let listener =
        Listener::read("A2A_PORT=\"9901\" # c\nexport A2A_HOST=0.0.0.0\nA2A_PORT=9902\n");
    assert_eq!(
        listener,
        Listener {
            host: "0.0.0.0".into(),
            port: 9902
        }
    );
    assert_eq!(listener.local_url(), "http://127.0.0.1:9902");
    assert_eq!(Listener::read("A2A_PORTS=1\n").port, 9900);
    assert_eq!(
        Listener::read("A2A_HOST=::1").local_url(),
        "http://[::1]:9900"
    );
}

#[test]
fn names_and_tokens_from_another_machine_are_checked() {
    assert_eq!(peer_name("Ann's PC, token:x"), "clud-ann-s-pc--token-x");
    assert_eq!(peer_name("\u{65e5}"), "clud-peer");
    for bad in [
        "",
        "short",
        &"a b".repeat(20),
        &"a".repeat(200),
        &"a,b:c".repeat(10),
    ] {
        assert!(Token::parse(bad).is_err(), "{bad:?}");
    }
    let fresh = Token::generate().unwrap();
    assert_ne!(fresh, Token::generate().unwrap());
    assert_eq!(Token::parse(fresh.expose()).unwrap(), fresh);
}

/// One canned HTTP answer, and the request it got.
fn serve(status: &str, body: &str) -> (String, std::thread::JoinHandle<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let served = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !request.ends_with(b"{}}") && !request.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut chunk).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&chunk[..read]);
        }
        stream.write_all(reply.as_bytes()).unwrap();
        String::from_utf8(request).unwrap()
    });
    (url, served)
}

#[test]
fn the_real_probe_reads_the_status_and_the_card() {
    let hermes = command::Installed::at("hermes");
    for (status, want) in [
        ("200 OK", 200),
        ("401 Unauthorized", 401),
        ("403 Forbidden", 403),
    ] {
        let (url, served) = serve(status, "{}");
        assert_eq!(hermes.probe(&url, &token('i')), Probe::Status(want));
        let request = served.join().unwrap();
        assert!(request.contains("tasks/list"), "{request}");
        assert!(
            request.contains(&format!("Bearer {}", token('i').expose())),
            "{request}"
        );
    }
    let (url, served) = serve("200 OK", r#"{"name":"box-b","url":"http://x/"}"#);
    assert_eq!(hermes.card_name(&url).as_deref(), Some("box-b"));
    assert!(served
        .join()
        .unwrap()
        .starts_with("GET /.well-known/agent-card.json "));
    // Nothing listens on a port that was just closed.
    let gone = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    assert_eq!(
        hermes.probe(&format!("http://{gone}"), &token('i')),
        Probe::NoAnswer
    );
}
