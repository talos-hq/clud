use std::cell::Cell;
use std::io::Write;
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher as Sha256;

use super::pin::{self, Artifact};
use super::provision;
use crate::args::Args;
use crate::backend::{
    Backend, HarnessSelection, LaunchTargetError, ModelProvider, PreferenceSource,
    ResolvedLaunchTarget, RoutingMode,
};
use crate::computer_use::pin::ArchiveKind;

fn leak(value: String) -> &'static str {
    Box::leak(value.into_boxed_str())
}

/// A gzip'd tar holding `entries` (path, bytes), as Charm ships Crush.
fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (path, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder.append_data(&mut header, path, *bytes).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

fn zip_archive(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut cursor);
        for (path, bytes) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            writer.start_file(*path, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }
    cursor.into_inner()
}

/// An artifact whose pin matches `bytes`, so the real verify-and-unpack path runs.
fn artifact_for(bytes: &[u8], kind: ArchiveKind, binary: &'static str) -> Artifact {
    Artifact {
        target: "linux-x64",
        asset: "fake.tar.gz",
        sha256: leak(format!("{:x}", Sha256::digest(bytes))),
        size: bytes.len() as u64,
        kind,
        binary,
    }
}

fn temp_home() -> kernal_api::platform::fs::TemporaryDirectory {
    kernal_api::platform::fs::TemporaryDirectory::new().unwrap()
}

// ---- provisioning (no network: every fetch is a closure) ------------------

#[test]
fn install_from_tar_gz_publishes_the_wrapper_directory_contents() {
    let home = temp_home();
    let archive = tar_gz(&[
        ("crush_1.2.1_Linux_x86_64/crush", b"ELF"),
        ("crush_1.2.1_Linux_x86_64/LICENSE", b"FSL"),
    ]);
    let artifact = artifact_for(&archive, ArchiveKind::TarGz, "crush");
    let path =
        provision::install_with_fetch(home.path(), &artifact, |_| Ok(archive.clone())).unwrap();
    let dir = provision::install_dir(home.path(), &artifact);
    assert_eq!(path, dir.join("crush"));
    assert_eq!(std::fs::read(&path).unwrap(), b"ELF");
    assert!(dir.join("LICENSE").is_file());
}

#[test]
fn install_from_zip_publishes_crush_exe() {
    let home = temp_home();
    let archive = zip_archive(&[("crush_1.2.1_Windows_x86_64/crush.exe", b"MZ")]);
    let artifact = artifact_for(&archive, ArchiveKind::Zip, "crush.exe");
    let path =
        provision::install_with_fetch(home.path(), &artifact, |_| Ok(archive.clone())).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"MZ");
}

#[test]
fn wrong_digest_or_size_is_refused_and_publishes_nothing() {
    let home = temp_home();
    let archive = tar_gz(&[("crush_1.2.1_Linux_x86_64/crush", b"good")]);
    let artifact = artifact_for(&archive, ArchiveKind::TarGz, "crush");
    let dir = provision::install_dir(home.path(), &artifact);

    let mut flipped = archive.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0xff;
    let digest_error =
        provision::install_with_fetch(home.path(), &artifact, |_| Ok(flipped.clone())).unwrap_err();
    assert!(
        digest_error
            .to_string()
            .starts_with("crush archive digest mismatch"),
        "{digest_error}"
    );
    assert!(!dir.exists());

    let size_error =
        provision::install_with_fetch(home.path(), &artifact, |_| Ok(vec![0; archive.len() + 1]))
            .unwrap_err();
    assert!(
        size_error.to_string().starts_with("crush archive is"),
        "{size_error}"
    );
    assert!(!dir.exists());
}

#[test]
fn an_installed_copy_is_reused_without_calling_fetch() {
    let home = temp_home();
    let archive = tar_gz(&[("crush_1.2.1_Linux_x86_64/crush", b"ELF")]);
    let artifact = artifact_for(&archive, ArchiveKind::TarGz, "crush");
    let calls = Cell::new(0);
    let fetch = |_: &Artifact| {
        calls.set(calls.get() + 1);
        Ok(archive.clone())
    };
    provision::install_with_fetch(home.path(), &artifact, fetch).unwrap();
    let again = provision::install_with_fetch(home.path(), &artifact, |_| {
        panic!("an installed Crush must not be downloaded again")
    })
    .unwrap();
    assert_eq!(calls.get(), 1);
    assert_eq!(
        again,
        provision::install_dir(home.path(), &artifact).join("crush")
    );
}

#[test]
fn a_copy_published_during_our_download_is_reused_not_replaced() {
    let home = temp_home();
    let archive = tar_gz(&[("crush_1.2.1_Linux_x86_64/crush", b"ELF")]);
    let artifact = artifact_for(&archive, ArchiveKind::TarGz, "crush");
    let path = provision::install_with_fetch(home.path(), &artifact, |_| {
        // Another first launch wins the race while this one is downloading.
        provision::install_with_fetch(home.path(), &artifact, |_| Ok(archive.clone())).unwrap();
        Ok(archive.clone())
    })
    .unwrap();
    assert_eq!(
        path,
        provision::install_dir(home.path(), &artifact).join("crush")
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"ELF");
}

#[test]
fn managed_directory_is_versioned_with_the_first_sixteen_digest_hex_digits() {
    let home = PathBuf::from("/home/example");
    let artifact = &pin::ARTIFACTS[0];
    let dir = provision::install_dir(&home, artifact);
    assert_eq!(
        dir,
        Path::new("/home/example/.clud/harnesses/crush/1.2.1-08ce8cb885c354d0")
    );
}

#[test]
fn managed_executable_is_a_plain_file_check_and_never_hashes() {
    let home = temp_home();
    // Nothing installed yet: the lookup reports absence without reading anything.
    assert_eq!(provision::managed_executable(home.path()), None);
}

// ---- download URL policy ---------------------------------------------------

#[test]
fn download_policy_accepts_the_pinned_url_and_the_release_cdns() {
    let artifact = &pin::ARTIFACTS[0];
    let pinned = artifact.url();
    provision::validate_location(&pinned, artifact, true).unwrap();
    let cdn =
        "https://release-assets.githubusercontent.com/github-production-release-asset/x?sig=1";
    provision::validate_location(cdn, artifact, false).unwrap();
    let objects = "https://objects.githubusercontent.com/github-production/y";
    provision::validate_location(objects, artifact, false).unwrap();
}

#[test]
fn download_policy_refuses_http_other_hosts_other_repos_and_userinfo() {
    let artifact = &pin::ARTIFACTS[0];
    let refused = [
        artifact.url().replacen("https://", "http://", 1),
        "https://example.com/charmbracelet/crush/releases/download/v1.2.1/crush_1.2.1_Linux_x86_64.tar.gz".into(),
        artifact
            .url()
            .replace("charmbracelet/crush", "someone-else/crush"),
        artifact.url().replacen("https://", "https://user:pw@", 1),
        artifact.url().replacen("github.com", "github.com:8443", 1),
    ];
    for value in refused {
        assert!(
            provision::validate_location(&value, artifact, true).is_err(),
            "initial URL must be refused: {value}"
        );
    }
    let cdn_http = "http://objects.githubusercontent.com/x";
    assert!(provision::validate_location(cdn_http, artifact, false).is_err());
    let cdn_other = "https://evil.example.com/x";
    assert!(provision::validate_location(cdn_other, artifact, false).is_err());
    let initial_cdn = "https://objects.githubusercontent.com/x";
    assert!(
        provision::validate_location(initial_cdn, artifact, true).is_err(),
        "the first URL must be the pinned release URL, not a CDN"
    );
}

// ---- argv ------------------------------------------------------------------

fn args(raw: &[&str]) -> Args {
    Args::parse_from_raw(raw.iter().map(|s| s.to_string()).collect())
}

fn crush_plan(raw: &[&str]) -> Vec<String> {
    let parsed = args(raw);
    crate::command::build_launch_plan(&parsed, Backend::Crush, "crush").command
}

#[test]
fn crush_flag_is_harness_crush_and_spelled_the_same_way_as_the_harness_flag() {
    assert_eq!(
        args(&["clud", "--crush"]).harness,
        Some(HarnessSelection::Crush)
    );
    assert_eq!(
        args(&["clud", "--harness", "crush"]).harness,
        Some(HarnessSelection::Crush)
    );
    assert!(args(&["clud", "--crush"]).targets_crush());
}

#[test]
fn interactive_argv_defaults_to_yolo_and_maps_safe_to_normal() {
    assert_eq!(crush_plan(&["clud", "--crush"]), ["crush", "--yolo"]);
    assert_eq!(
        crush_plan(&["clud", "--crush", "--safe"]),
        ["crush", "--normal"]
    );
}

#[test]
fn continue_and_resume_map_to_crush_session_flags() {
    assert_eq!(
        crush_plan(&["clud", "--crush", "--continue"]),
        ["crush", "--yolo", "--continue"]
    );
    assert_eq!(
        crush_plan(&["clud", "--crush", "--resume=abc123"]),
        ["crush", "--yolo", "--session", "abc123"]
    );
}

#[test]
fn headless_prompt_is_run_with_the_prompt_after_double_dash() {
    assert_eq!(
        crush_plan(&["clud", "--crush", "-p", "hi"]),
        ["crush", "run", "--yolo", "--", "hi"]
    );
}

#[test]
fn a_prompt_starting_with_a_dash_stays_a_prompt_behind_double_dash() {
    assert_eq!(
        // `-p -x` is rejected by clap for every harness; `--prompt=-x` is the
        // spelling that carries a leading dash into the prompt.
        crush_plan(&["clud", "--crush", "--prompt=-rf the repo"]),
        ["crush", "run", "--yolo", "--", "-rf the repo"]
    );
}

#[test]
fn native_passthrough_goes_before_double_dash_and_the_prompt_stays_last() {
    assert_eq!(
        crush_plan(&["clud", "--crush", "-p", "hi", "--", "--native-flag"]),
        ["crush", "run", "--yolo", "--native-flag", "--", "hi"]
    );
    assert_eq!(
        crush_plan(&["clud", "--crush", "--", "--native-flag"]),
        ["crush", "--yolo", "--native-flag"]
    );
}

#[test]
fn fix_and_up_and_rebase_are_headless_with_the_prompt_last() {
    for raw in [
        &["clud", "--crush", "fix"][..],
        &["clud", "--crush", "up"][..],
        &["clud", "--crush", "rebase"][..],
    ] {
        let command = crush_plan(raw);
        assert_eq!(command[1], "run", "{raw:?}: {command:?}");
        let separator = command.len() - 2;
        assert_eq!(command[separator], "--", "{raw:?}: {command:?}");
        assert!(!command[command.len() - 1].is_empty(), "{raw:?}");
    }
}

#[test]
fn do_with_a_target_is_headless_and_the_procedure_comes_after_double_dash() {
    let command = crush_plan(&["clud", "--crush", "do", "the thing"]);
    assert_eq!(command[1], "run", "{command:?}");
    assert_eq!(command[command.len() - 2], "--", "{command:?}");
}

#[test]
fn unsupported_options_are_refused_by_name_and_supported_ones_are_not() {
    let refused = [
        &["clud", "--crush", "--effort", "high"][..],
        &["clud", "--crush", "--context-window", "1m"][..],
        &["clud", "--crush", "--unattended"][..],
        &["clud", "--crush", "--allow-plan-mode"][..],
        &["clud", "--crush", "--safe", "-p", "hi"][..],
        &["clud", "--crush", "--model", "sonnet"][..],
    ];
    for raw in refused {
        let parsed = args(raw);
        assert!(
            super::unsupported_option(&parsed).is_some(),
            "expected a refusal for {raw:?}"
        );
    }
    for raw in [
        &["clud", "--crush"][..],
        &["clud", "--crush", "-p", "hi"][..],
        &["clud", "--crush", "--safe"][..],
    ] {
        assert!(super::unsupported_option(&args(raw)).is_none(), "{raw:?}");
    }
}

#[test]
fn crush_conflicts_with_provider_flags_in_clap() {
    for raw in [
        &["clud", "--crush", "--claude"][..],
        &["clud", "--crush", "--codex"][..],
        &["clud", "--crush", "--antigravity"][..],
        &["clud", "--crush", "--harness", "codex"][..],
        &["clud", "--crush", "--provider", "codex"][..],
        &["clud", "--crush", "--unified"][..],
    ] {
        assert!(Args::try_parse_from(raw).is_err(), "{raw:?} must conflict");
    }
}

// ---- routing ---------------------------------------------------------------

#[test]
fn explicit_crush_with_a_cli_provider_fails_and_unified_crush_fails() {
    let provider = Some(ModelProvider::Claude);
    assert_eq!(
        crate::backend::resolve_routed_launch_target(
            RoutingMode::Direct,
            provider,
            Some(HarnessSelection::Crush),
            None,
            None,
        ),
        Err(LaunchTargetError::ProviderViaCrushUnsupported)
    );
    assert_eq!(
        crate::backend::resolve_routed_launch_target(
            RoutingMode::Unified,
            None,
            Some(HarnessSelection::Crush),
            None,
            None,
        ),
        Err(LaunchTargetError::UnifiedViaCrushUnsupported)
    );
}

#[test]
fn a_saved_crush_default_applies_to_bare_launches_and_gives_way_to_a_provider_flag() {
    let bare = crate::backend::resolve_routed_launch_target(
        RoutingMode::Direct,
        None,
        None,
        None,
        Some(HarnessSelection::Crush),
    )
    .unwrap();
    assert_eq!(bare.effective_harness, Backend::Crush);
    assert_eq!(bare.harness_source, PreferenceSource::GlobalSetting);

    let with_claude = crate::backend::resolve_routed_launch_target(
        RoutingMode::Direct,
        Some(ModelProvider::Claude),
        None,
        None,
        Some(HarnessSelection::Crush),
    )
    .unwrap();
    assert_eq!(with_claude.effective_harness, Backend::Claude);
}

#[test]
fn crush_owns_providers_and_has_no_settings_surface() {
    assert!(Backend::Crush.owns_providers());
    assert!(Backend::Antigravity.owns_providers());
    assert!(!Backend::OpenCode.owns_providers());
    assert_eq!(
        Backend::Crush.settings_surface(),
        crate::backend::SettingsSurface::None
    );
    assert!(!Backend::Crush.settings_surface().accepts_hooks());
    assert_eq!(Backend::Crush.executable_name(), "crush");
    assert_eq!(Backend::Crush.settings_name(), "crush");
    assert_eq!(Backend::ALL.len(), 6);
}

#[test]
fn saved_crush_default_round_trips_through_global_settings() {
    let home = temp_home();
    crate::clud_settings::save_default_backend_at(home.path(), Backend::Crush).unwrap();
    assert_eq!(
        crate::clud_settings::load_default_backend_at(home.path()).unwrap(),
        Some(Backend::Crush)
    );
}

#[test]
fn explicit_crush_ignores_env_provider_policy_and_deepseek_credential_fallback() {
    let parsed = args(&["clud", "--crush"]);
    let preferences = crate::clud_settings::LaunchPreferencesSnapshot::default();
    let env = crate::metered_policy::EnvPolicy {
        selected: Some(ModelProvider::DeepSeek),
        subscription_default: ModelProvider::Codex,
        ..Default::default()
    };
    let with_env = crate::backend::resolve_launch_target_from_context(
        &parsed,
        &preferences,
        None,
        false,
        &env,
    )
    .expect("env policy must not reject an explicit Crush launch");
    assert_eq!(with_env.target.effective_harness, Backend::Crush);

    let with_fallback = crate::backend::resolve_launch_target_from_context(
        &parsed,
        &preferences,
        None,
        true,
        &crate::metered_policy::EnvPolicy::default(),
    )
    .expect("the DeepSeek credential fallback must not reject Crush");
    assert_eq!(with_fallback.target.effective_harness, Backend::Crush);
}

#[test]
fn refused_options_name_the_native_route_for_message_bare_resume_allow_model_and_loop() {
    for raw in [
        &["clud", "--crush", "--message", "hi"][..],
        &["clud", "--crush", "--resume"][..],
        &["clud", "--crush", "--allow-model", "sonnet"][..],
        &["clud", "--crush", "loop"][..],
    ] {
        let message = super::unsupported_option(&args(raw))
            .unwrap_or_else(|| panic!("expected a refusal for {raw:?}"));
        assert!(message.starts_with("Crush"), "{message}");
    }
}

#[test]
fn continue_index_above_zero_is_refused_for_crush() {
    let target = ResolvedLaunchTarget {
        routing_mode: RoutingMode::Direct,
        model_provider: Backend::Crush.as_model_provider(),
        requested_harness: HarnessSelection::Crush,
        effective_harness: Backend::Crush,
        provider_source: PreferenceSource::BuiltInDefault,
        harness_source: PreferenceSource::Cli,
    };
    let error =
        crate::command::continuation_launch_error(&args(&["clud", "--crush", "-c", "2"]), target)
            .expect("-c 2 must be refused");
    assert!(error.contains("crush"), "{error}");
    assert!(
        crate::command::continuation_launch_error(&args(&["clud", "--crush", "-c"]), target)
            .is_none()
    );
}
