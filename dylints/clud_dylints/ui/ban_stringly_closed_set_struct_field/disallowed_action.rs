struct Outcome {
    action: &'static str,
}

enum Event {
    Removed { last_action: String },
}

fn report(action: &str) -> usize {
    action.len()
}

fn main() {
    let outcome = Outcome { action: "purged" };
    let Event::Removed { last_action } = (Event::Removed {
        last_action: String::new(),
    });
    let _ = report(outcome.action) + last_action.len();
}
