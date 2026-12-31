use std::str::FromStr;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Loop,
}

impl Mode {
    // The decoding edge: text comes in, the enum goes out.
    fn from_wire(mode: &str) -> Option<Self> {
        (mode == "loop").then_some(Self::Loop)
    }
}

fn parse_mode(mode: &str) -> Option<Mode> {
    Mode::from_wire(mode)
}

// A trait impl does not choose its parameter's type.
impl FromStr for Mode {
    type Err = ();

    fn from_str(mode: &str) -> Result<Self, ()> {
        parse_mode(mode).ok_or(())
    }
}

impl PartialEq<str> for Mode {
    fn eq(&self, mode: &str) -> bool {
        parse_mode(mode) == Some(*self)
    }
}

// Typed, not text, or not a closed-set name.
fn run(mode: Mode, status: i32, model: &str, stateful: &str, kinds: &[&str]) -> bool {
    mode == Mode::Loop && status == 0 && model == stateful && kinds.is_empty()
}

fn main() {
    let is_loop = |mode: &str| mode == "loop";
    let _ = (is_loop("loop"), "loop".parse::<Mode>().is_ok());
    let _ = (Mode::Loop == *"loop", run(Mode::Loop, 0, "", "", &[]));
}
