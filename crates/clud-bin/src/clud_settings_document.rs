use super::*;

pub(super) fn set_default_model_provider(document: &mut Value, provider: ModelProvider) {
    object_entry(document, "backend").insert(
        "default".to_string(),
        Value::String(provider.as_str().to_string()),
    );
}

pub(super) fn set_default_harness(document: &mut Value, harness: HarnessSelection) {
    object_entry(document, "harness").insert(
        "default".to_string(),
        Value::String(harness.as_str().to_string()),
    );
}

pub(super) fn set_provider_profile_patch(
    document: &mut Value,
    provider: ModelProvider,
    patch: ProviderProfilePatch,
) {
    let providers = object_entry(document, "providers");
    let entry = providers
        .entry(provider.as_str().to_string())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    let profile = entry.as_object_mut().unwrap();
    if let Some(model) = patch.model {
        profile.insert("model".to_string(), Value::String(model));
    }
    if let Some(harness) = patch.harness {
        profile.insert(
            "harness".to_string(),
            Value::String(harness.as_str().to_string()),
        );
    }
    if let Some(effort) = patch.effort {
        if let Some(effort) = effort {
            profile.insert(
                "effort".to_string(),
                Value::String(effort.as_str().to_string()),
            );
        } else {
            profile.remove("effort");
        }
    }
    if let Some(context_window) = patch.context_window {
        if let Some(context_window) = context_window {
            profile.insert("context_window".to_string(), Value::String(context_window));
        } else {
            profile.remove("context_window");
        }
    }
}

pub(super) fn set_launch_setup_scope(
    document: &mut Value,
    backend: Backend,
    scope: LaunchSetupScope,
) {
    let launch_setup = object_entry(document, "launch_setup");
    let entry = launch_setup
        .entry(launch_setup_settings_key(backend).to_string())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut().unwrap().insert(
        "scope".to_string(),
        Value::String(scope.as_str().to_string()),
    );
}

fn launch_setup_scope_by_key(document: &Value, key: &str) -> Option<LaunchSetupScope> {
    document
        .get("launch_setup")
        .and_then(|item| item.get(key))
        .and_then(|item| item.get("scope"))
        .and_then(Value::as_str)
        .and_then(LaunchSetupScope::from_settings_str)
}

pub(super) fn launch_setup_scope_for_target(
    document: &Value,
    target: crate::skills::SkillTarget,
) -> Option<LaunchSetupScope> {
    launch_setup_scope_by_key(document, target.settings_key()).or_else(|| {
        (target == crate::skills::SkillTarget::Antigravity)
            .then(|| launch_setup_scope_by_key(document, "agy"))
            .flatten()
    })
}

pub(super) fn launch_setup_scope_for_backend(
    document: &Value,
    backend: Backend,
) -> Option<LaunchSetupScope> {
    match crate::skills::SkillTarget::from_backend(backend) {
        Some(target) => launch_setup_scope_for_target(document, target),
        None => launch_setup_scope_by_key(document, backend_settings_key(backend)),
    }
}

pub(super) fn infer_default_backend_from_launch_setup(document: &Value) -> Option<Backend> {
    let mut inferred = None;
    for backend in [Backend::Claude, Backend::Codex] {
        let is_global =
            launch_setup_scope_for_backend(document, backend) == Some(LaunchSetupScope::Global);
        if is_global {
            if inferred.is_some() {
                return None;
            }
            inferred = Some(backend);
        }
    }
    inferred
}

pub(super) fn launch_setup_settings_key(backend: Backend) -> &'static str {
    match crate::skills::SkillTarget::from_backend(backend) {
        Some(target) => target.settings_key(),
        None => backend_settings_key(backend),
    }
}

pub(super) fn object_entry<'a>(document: &'a mut Value, key: &str) -> &'a mut Map<String, Value> {
    if !document.is_object() {
        *document = json!({});
    }
    let root = document.as_object_mut().unwrap();
    let entry = root.entry(key.to_string()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry.as_object_mut().unwrap()
}

pub(super) fn seed_object_entry<'a>(
    document: &'a mut Value,
    key: &str,
) -> Option<&'a mut Map<String, Value>> {
    if !document.is_object() {
        *document = json!({});
    }
    let root = document.as_object_mut().unwrap();
    if !root.contains_key(key) {
        root.insert(key.to_string(), json!({}));
    }
    root.get_mut(key).and_then(Value::as_object_mut)
}

pub(super) fn backend_settings_key(backend: Backend) -> &'static str {
    backend.executable_name()
}
