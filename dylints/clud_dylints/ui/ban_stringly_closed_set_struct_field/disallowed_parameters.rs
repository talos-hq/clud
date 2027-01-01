use std::borrow::Cow;

fn set_mode(mode: &str) -> bool {
    mode == "loop"
}

fn record(path: &str, exit_status: Option<&str>, role: String) -> usize {
    path.len() + exit_status.map_or(0, str::len) + role.len()
}

fn show(triple: Cow<'_, str>, reported_state: Option<String>) -> usize {
    triple.len() + reported_state.map_or(0, |state| state.len())
}

struct Board;

impl Board {
    fn insert(&mut self, kind: &str) -> bool {
        kind.is_empty()
    }

    fn parsed(backend: &str) -> bool {
        backend.is_empty()
    }
}

trait Prompter {
    fn ask(&self, harness: &str) -> bool;

    fn confirm(&self, policy: &str) -> bool {
        policy.is_empty()
    }
}

fn main() {
    let _ = (set_mode("loop"), record("", None, String::new()));
    let _ = show(Cow::Borrowed(""), None);
    let _ = (Board.insert(""), Board::parsed(""));
}
