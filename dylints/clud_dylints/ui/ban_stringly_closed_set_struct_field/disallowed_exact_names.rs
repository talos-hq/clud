use std::borrow::Cow;

#[allow(dead_code)]
struct ExactNames<'a> {
    kind: String,
    mode: &'static str,
    state: Option<String>,
    status: Option<&'static str>,
    outcome: Cow<'a, str>,
    format: Option<Cow<'a, str>>,
    backend: String,
    tier: String,
    verdict: String,
    triple: String,
    provider: String,
    harness: String,
    channel: String,
    role: String,
    phase: String,
    policy: String,
}

fn main() {}
