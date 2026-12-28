use std::borrow::Cow;

#[allow(dead_code)]
struct StringlyRecord<'a> {
    launch_mode: String,
    installer_kind: &'static str,
    service_tier: Option<String>,
    current_phase: Option<&'static str>,
    model_provider: Cow<'a, str>,
    target_triple: String,
}

fn main() {
    let _ = StringlyRecord {
        launch_mode: "subprocess".to_string(),
        installer_kind: "native",
        service_tier: Some("priority".to_string()),
        current_phase: Some("scan"),
        model_provider: Cow::Borrowed("claude"),
        target_triple: "x86_64-unknown-linux-gnu".to_string(),
    };
}
