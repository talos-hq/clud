#[allow(dead_code)]
enum LaunchMode {
    Subprocess,
    Pty,
}

#[allow(dead_code)]
enum ServiceTier {
    Priority,
}

#[allow(dead_code)]
struct TypedRecord {
    launch_mode: LaunchMode,
    service_tier: Option<ServiceTier>,
    description: String,
}

#[allow(dead_code)]
enum BackendKind {
    Codex,
    Other(String),
}

#[allow(dead_code)]
struct ExactlyNamedRecord {
    mode: LaunchMode,
    tier: Option<ServiceTier>,
    backend: BackendKind,
    // Only the whole word or a `_word` suffix names a closed set.
    remode: String,
    kinds: Vec<String>,
    format_note: String,
}

#[allow(dead_code)]
enum TypedRequest {
    Start {
        mode: LaunchMode,
        note: String,
    },
    List {
        backend: Option<BackendKind>,
    },
}

fn main() {
    let _ = TypedRecord {
        launch_mode: LaunchMode::Subprocess,
        service_tier: Some(ServiceTier::Priority),
        description: "free-form note".to_string(),
    };
}
