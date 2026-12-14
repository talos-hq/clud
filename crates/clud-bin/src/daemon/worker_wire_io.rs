//! Deadline-aware framing for an established worker attachment.

use std::io::{self, BufRead, BufReader};
use std::time::Duration;

use crate::sync::{Deadline, DeadlineTcpStream};

const ATTACH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const LINE_COMPLETION_BUDGET: Duration = Duration::from_secs(5);

// A quiet attach can stay open for the life of the session. Once a line has
// started, preserve its bytes across polls and enforce a completion deadline.
pub(super) fn read_attached_line(
    reader: &mut BufReader<DeadlineTcpStream>,
    line: &mut Vec<u8>,
    mut active: impl FnMut() -> io::Result<bool>,
) -> io::Result<usize> {
    let mut completion: Option<Deadline> = None;
    while active()? {
        let budget = completion.map_or(ATTACH_POLL_INTERVAL, |deadline| {
            deadline.remaining().min(ATTACH_POLL_INTERVAL)
        });
        reader.get_mut().set_read_deadline(Deadline::after(budget));
        match reader.read_until(b'\n', line) {
            Ok(_) => return active().map(|owns| if owns { line.len() } else { 0 }),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                if !line.is_empty() {
                    let deadline =
                        completion.get_or_insert_with(|| Deadline::after(LINE_COMPLETION_BUDGET));
                    if deadline.remaining().is_zero() {
                        return Err(error);
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(0)
}
