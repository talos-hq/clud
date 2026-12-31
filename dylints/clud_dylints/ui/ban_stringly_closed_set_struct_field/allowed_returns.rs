#[derive(Clone, Copy)]
enum Kind {
    Message,
    Compaction,
}

impl Kind {
    // An enum's own wire text.
    fn label(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Compaction => "compaction",
        }
    }
}

trait Source {
    fn kind(&self) -> Kind;
}

// A trait impl does not choose its return type.
trait Described {
    fn describe(&self) -> &'static str;
}

impl Described for Kind {
    fn describe(&self) -> &'static str {
        self.label()
    }
}

impl Source for Kind {
    fn kind(&self) -> Kind {
        *self
    }
}

// Typed, borrowed from the caller, or not a closed-set name.
fn item_kind(empty: bool) -> Kind {
    if empty {
        Kind::Compaction
    } else {
        Kind::Message
    }
}

fn trimmed_status(line: &str) -> &str {
    line.trim()
}

fn heading() -> &'static str {
    "Status"
}

fn main() {
    let kind = item_kind(true).kind();
    let _ = (kind.describe(), trimmed_status(" ok "), heading());
}
