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

fn main() {
    let _ = TypedRecord {
        launch_mode: LaunchMode::Subprocess,
        service_tier: Some(ServiceTier::Priority),
        description: "free-form note".to_string(),
    };
}
