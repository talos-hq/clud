fn item_kind(item: &str) -> &'static str {
    if item.is_empty() {
        "compaction"
    } else {
        "message"
    }
}

fn parse_mode(text: &str) -> Option<&'static str> {
    (text == "loop").then_some("loop")
}

struct Key(String);

impl Key {
    fn auxiliary_role(&self) -> Option<&'static str> {
        self.0.contains("-side-").then_some("side")
    }
}

trait Source {
    fn phase(&self) -> &'static str;
}

// Flagged once, at the trait: an impl does not choose its return type.
impl Source for Key {
    fn phase(&self) -> &'static str {
        "start"
    }
}

fn main() {
    let _ = (item_kind(""), parse_mode("loop"));
    let _ = (Key(String::new()).auxiliary_role(), Key(String::new()).phase());
}
