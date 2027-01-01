//! The SSE reader must act on whole events only (#3729). Inputs are in-memory
//! byte streams, so nothing here waits on a clock or a socket.

use super::*;

/// Serves its chunks one `read` at a time, like packets from a socket.
struct Chunks(std::vec::IntoIter<Vec<u8>>);

impl Chunks {
    fn split_at(wire: &[u8], at: usize) -> Self {
        Self(vec![wire[..at].to_vec(), wire[at..].to_vec()].into_iter())
    }
}

impl Read for Chunks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // An empty chunk is not EOF; skip to the next one that has bytes.
        let Some(chunk) = self.0.by_ref().find(|chunk| !chunk.is_empty()) else {
            return Ok(0);
        };
        buf[..chunk.len()].copy_from_slice(&chunk);
        Ok(chunk.len())
    }
}

/// Everything the reader thread would deliver, with errors reduced to their kind.
fn deliver(source: impl Read + Send) -> Vec<Result<Message, io::ErrorKind>> {
    let (tx, rx) = mpsc::sync_channel(INBOUND_CHANNEL_CAPACITY);
    std::thread::scope(|scope| {
        // Read while it runs: a reader with too much to say must fail, not block.
        scope.spawn(move || {
            run_reader(BufReader::new(source), tx, Arc::new(AtomicBool::new(false)));
        });
        rx.iter().map(|item| item.map_err(|e| e.kind())).collect()
    })
}

fn close(code: u16) -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: "".into(),
    }))
}

const CUT: Result<Message, io::ErrorKind> = Err(io::ErrorKind::UnexpectedEof);

#[test]
fn an_event_cut_at_any_byte_delivers_nothing() {
    for wire in [
        "data: t:aGVsbG8gd29ybGQ=\n\n",
        "data: b:aGVsbG8gd29ybGQ=\n\n",
        "data: c:1012\n\n",
        "data: c:1012\r\n\r\n",
    ] {
        // Stop before the blank line's own `\n`; the last byte completes the event.
        for cut in 0..wire.len() - 1 {
            let got = deliver(&wire.as_bytes()[..cut]);
            assert_eq!(got, [CUT], "{wire:?} cut at byte {cut}");
        }
    }
}

#[test]
fn every_split_point_and_line_ending_gives_the_same_messages() {
    let want = [
        Ok(Message::Text("h\u{e9}llo".into())),
        Ok(Message::Binary(vec![0, 255, 7].into())),
        Ok(close(1012)),
    ];
    let wire = format!(
        ": ping\n\ndata: t:{}\n\ndata:b:{}\n\ndata: c:1012\n\n",
        STANDARD.encode("h\u{e9}llo"),
        STANDARD.encode([0, 255, 7]),
    );
    for wire in [wire.clone(), wire.replace('\n', "\r\n")] {
        for at in 0..=wire.len() {
            let got = deliver(Chunks::split_at(wire.as_bytes(), at));
            assert_eq!(got, want, "{wire:?} split at byte {at}");
        }
    }
}

#[test]
fn an_endless_line_or_event_is_refused() {
    let endless_line = io::repeat(b'x');
    assert_eq!(deliver(endless_line), [Err(io::ErrorKind::InvalidData)]);
    let many_lines = "data: t:aGk=\n".repeat(MAX_SSE_EVENT_BYTES / 8);
    assert_eq!(
        deliver(many_lines.as_bytes()),
        [Err(io::ErrorKind::InvalidData)]
    );
}

#[test]
fn heartbeats_never_count_towards_the_event_cap() {
    let pings = ": ping\n\n".repeat(MAX_SSE_EVENT_BYTES / 4);
    let wire = format!("{pings}data: t:aGk=\n\n");
    assert_eq!(
        deliver(wire.as_bytes()),
        [Ok(Message::Text("hi".into())), CUT]
    );
}

#[test]
fn unknown_fields_and_payloads_are_ignored_and_close_ends_the_stream() {
    let wire = "id: 7\nretry: 10\ndata: t:aGk=\n\nevent: later\ndata: z:?\n\n\
                data: c:4409\n\ndata: t:aGk=\n\n";
    assert_eq!(
        deliver(wire.as_bytes()),
        [Ok(Message::Text("hi".into())), Ok(close(4409))]
    );
}

fn open(wire: &str) -> Result<String, ConnectError> {
    read_open_stream_id(&mut BufReader::new(wire.as_bytes()), None)
}

#[test]
fn the_open_event_counts_only_once_complete() {
    let wire = ": hi\n\nevent: open\ndata: {\"stream_id\":\"abc\"}\n\n";
    assert_eq!(open(wire).ok().as_deref(), Some("abc"));
    for cut in 0..wire.len() - 1 {
        assert!(open(&wire[..cut]).is_err(), "cut at byte {cut}");
    }
    assert!(open("data: t:aGk=\n\n").is_err(), "data before open");
    assert!(open(&": hi\n\n".repeat(100)).is_err(), "endless preamble");
}

#[test]
fn bytes_read_with_the_open_event_still_reach_the_stream() {
    let wire = "event: open\ndata: {\"stream_id\":\"abc\"}\n\ndata: t:aGk=\n\n";
    let mut reader = BufReader::new(wire.as_bytes());
    assert!(read_open_stream_id(&mut reader, None).is_ok());
    assert_eq!(deliver(reader), [Ok(Message::Text("hi".into())), CUT]);
}
