//! `clud install <product>` at the process boundary (#2609): `clud setup
//! <product>` is the same command byte for byte, an unknown product is refused
//! with the known ones, `--dry-run` writes nothing, and a migration puts the
//! provider's settings into the product's `config.yaml` without ever printing
//! the key.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use running_process::{
    CommandSpec, NativeProcess, ProcessConfig, ReadStatus, StderrMode, StdinMode,
};

use crate::exe;

/// A well-formed, obviously fake OpenRouter key, assembled at runtime so secret
/// scanners do not mistake the fixture for a leaked credential.
fn fake_key() -> String {
    format!("{}{}", "sk-or-v1-", "0123456789abcdef".repeat(4))
}

struct Fixture {
    _root: kernal_api::platform::fs::TemporaryDirectory,
    home: PathBuf,
}

fn fixture() -> Fixture {
    let root = kernal_api::platform::fs::TemporaryDirectory::new().expect("tempdir");
    let home = root.path().join("home");
    fs::create_dir_all(&home).expect("home");
    Fixture { _root: root, home }
}

fn run(fx: &Fixture, extra_env: &[(&str, &str)], args: &[&str]) -> (i32, String) {
    let mut argv = vec![exe::bin_path("clud", option_env!("CARGO_BIN_EXE_clud"))
        .to_string_lossy()
        .into_owned()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let mut env: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| {
            let upper = key.to_ascii_uppercase();
            upper != "HOME"
                && upper != "USERPROFILE"
                && !matches!(
                    upper.as_str(),
                    "OPENROUTER_API_KEY"
                        | "OPENAI_API_KEY"
                        | "DEEPSEEK_API_KEY"
                        | "KIMI_API_KEY"
                        | "CODEX_HOME"
                        | "XDG_CONFIG_HOME"
                        | "XDG_RUNTIME_DIR"
                        | "DBUS_SESSION_BUS_ADDRESS"
                )
                && !upper.starts_with("CLUD_")
                && !upper.starts_with("HERMES_")
        })
        .collect();
    let home = fx.home.to_string_lossy().into_owned();
    env.push(("HOME".into(), home.clone()));
    env.push(("USERPROFILE".into(), home));
    env.push((
        "XDG_CONFIG_HOME".into(),
        fx.home.join(".config").to_string_lossy().into_owned(),
    ));
    env.push((
        "DBUS_SESSION_BUS_ADDRESS".into(),
        "unix:path=/clud-test-no-user-manager".into(),
    ));
    env.push(("CLUD_SERVER_SETTINGS".into(), "0".into()));
    env.push(("CLUD_INTEGRATION_TESTS".into(), "1".into()));
    env.push((
        "CLUD_TEST_SECRET_STORE_DIR".into(),
        fx.home.join("vault").to_string_lossy().into_owned(),
    ));
    env.extend(
        extra_env
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string())),
    );
    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        cwd: None,
        env: Some(env),
        capture: true,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Null,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().expect("spawn clud");
    let mut output = String::new();
    loop {
        match process.read_combined(Some(Duration::from_millis(100))) {
            ReadStatus::Line(event) => {
                output.push_str(&String::from_utf8_lossy(&event.line));
                output.push('\n');
            }
            ReadStatus::Timeout if process.returncode().is_some() => break,
            ReadStatus::Timeout => {}
            ReadStatus::Eof => break,
        }
    }
    let exit = process
        .wait(Some(crate::common::scaled(Duration::from_secs(60))))
        .expect("wait for clud");
    for event in process.drain_combined() {
        output.push_str(&String::from_utf8_lossy(&event.line));
        output.push('\n');
    }
    (exit, output)
}

fn config_path(fx: &Fixture) -> PathBuf {
    fx.home.join(".hermes").join("config.yaml")
}

fn seed_config(fx: &Fixture) {
    let path = config_path(fx);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    fs::write(
        &path,
        "# my hermes config\nmodel:\n  default: \"x/y\"\n# trailing comment\n",
    )
    .expect("seed");
}

#[test]
fn install_help_names_every_product_and_the_configure_flags() {
    let fx = fixture();
    let (exit, output) = run(&fx, &[], &["install", "--help"]);
    assert_eq!(exit, 0, "{output}");
    for needle in [
        "official Nous Research Hermes Agent",
        "hermes-slim",
        "talos",
        "--dry-run",
        "--configure-only",
        "--migrate-credentials",
        "--migrate-provider",
    ] {
        assert!(output.contains(needle), "missing {needle}:\n{output}");
    }
}

#[test]
fn setup_with_a_product_is_the_same_command_as_install() {
    let fx = fixture();
    let (install_exit, install) = run(&fx, &[], &["install", "hermes", "--dry-run"]);
    let (setup_exit, setup) = run(&fx, &[], &["setup", "hermes", "--dry-run"]);
    assert_eq!(install_exit, 0, "{install}");
    assert_eq!((install_exit, install), (setup_exit, setup.clone()));
    assert!(
        setup.contains("https://hermes-agent.nousresearch.com/install."),
        "{setup}"
    );
    assert!(!setup.to_ascii_lowercase().contains("slim"), "{setup}");
}

/// #3709: Slim still installs from its own source, through both spellings.
#[test]
fn slim_needs_its_own_name() {
    let fx = fixture();
    let (install_exit, install) = run(&fx, &[], &["install", "hermes-slim", "--dry-run"]);
    let (setup_exit, setup) = run(&fx, &[], &["setup", "hermes-slim", "--dry-run"]);
    assert_eq!(install_exit, 0, "{install}");
    assert_eq!((install_exit, install), (setup_exit, setup.clone()));
    assert!(
        setup.contains("talos-hq/hermes-slim@main/slim/install.sh"),
        "{setup}"
    );
    assert!(!setup.contains("nousresearch.com"), "{setup}");
}

/// Existing Hermes and Slim state is neither changed nor a reason to pick Slim.
#[test]
fn a_hermes_dry_run_ignores_and_preserves_existing_installs() {
    let fx = fixture();
    seed_config(&fx);
    let before = fs::read(config_path(&fx)).expect("read");
    let slim = fx.home.join(".hermes-slim");
    fs::create_dir_all(&slim).expect("slim");
    fs::write(slim.join("marker"), "keep").expect("marker");
    let (exit, output) = run(&fx, &[], &["install", "hermes", "--dry-run"]);
    assert_eq!(exit, 0, "{output}");
    assert!(!output.to_ascii_lowercase().contains("slim"), "{output}");
    assert_eq!(fs::read(config_path(&fx)).expect("read"), before);
    assert_eq!(
        fs::read_to_string(slim.join("marker")).expect("marker"),
        "keep"
    );
}

/// The official installer puts its checkout under `HERMES_HOME`.
#[test]
fn official_hermes_installs_under_the_hermes_home() {
    let fx = fixture();
    let relocated = fx.home.join("relocated");
    for (extra, expected) in [
        (vec![], fx.home.join(".hermes")),
        (
            vec![("HERMES_HOME", relocated.to_str().unwrap())],
            relocated.clone(),
        ),
    ] {
        let (exit, output) = run(&fx, &extra, &["install", "hermes", "--dry-run"]);
        assert_eq!(exit, 0, "{output}");
        assert!(
            output.contains(&format!(
                "directory {} (via HERMES_INSTALL_DIR)",
                expected.join("hermes-agent").display()
            )),
            "{output}"
        );
    }
}

#[test]
fn official_hermes_explains_why_a_version_is_refused() {
    let fx = fixture();
    for flag in ["--version", "--ref"] {
        let (exit, output) = run(
            &fx,
            &[],
            &["install", "hermes", "--dry-run", flag, "v1.2.3"],
        );
        assert_eq!(exit, 2, "{output}");
        assert!(output.contains(flag), "{output}");
        assert!(output.contains("--commit"), "{output}");
    }
}

#[test]
fn an_unknown_product_is_refused_with_the_known_ones() {
    let fx = fixture();
    let (exit, output) = run(&fx, &[], &["install", "codex"]);
    assert_eq!(exit, 2, "{output}");
    assert!(output.contains("hermes, hermes-slim, talos"), "{output}");
    assert!(!fx.home.join(".clud").exists(), "{output}");
}

#[test]
fn a_dry_run_writes_nothing() {
    let fx = fixture();
    let (exit, output) = run(&fx, &[], &["install", "talos", "--dry-run"]);
    assert_eq!(exit, 0, "{output}");
    assert!(
        output.contains("talos-hq/talos@main/scripts/install.sh"),
        "{output}"
    );
    assert!(!fx.home.join(".clud").exists(), "{output}");
}

#[test]
fn configure_only_with_no_stored_credentials_leaves_the_config_alone() {
    let fx = fixture();
    seed_config(&fx);
    let before = fs::read_to_string(config_path(&fx)).expect("read");
    let (exit, output) = run(&fx, &[], &["install", "hermes", "--configure-only"]);
    assert_eq!(exit, 0, "{output}");
    assert!(
        output.contains("providers: nothing stored in clud; nothing to migrate"),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(config_path(&fx)).expect("read"),
        before,
        "{output}"
    );
}

#[test]
fn migration_writes_the_provider_and_never_prints_the_key() {
    let fx = fixture();
    seed_config(&fx);
    let key = fake_key();
    let (exit, output) = run(
        &fx,
        &[("OPENROUTER_API_KEY", key.as_str())],
        &[
            "install",
            "hermes",
            "--configure-only",
            "--migrate-credentials",
        ],
    );
    assert_eq!(exit, 0, "{output}");
    assert!(output.contains("wrote openrouter"), "{output}");
    assert!(!output.contains(&key), "the key reached stdout:\n{output}");
    let text = fs::read_to_string(config_path(&fx)).expect("read");
    assert!(text.contains("# my hermes config"), "{text}");
    assert!(text.contains("# trailing comment"), "{text}");
    assert!(
        text.contains("base_url: \"https://openrouter.ai/api/v1\""),
        "{text}"
    );
    assert!(text.contains(&format!("api_key: \"{key}\"")), "{text}");
}

#[test]
fn yes_alone_does_not_migrate_and_says_how_to() {
    let fx = fixture();
    seed_config(&fx);
    let before = fs::read_to_string(config_path(&fx)).expect("read");
    let key = fake_key();
    let (exit, output) = run(
        &fx,
        &[("OPENROUTER_API_KEY", key.as_str())],
        &["install", "hermes", "--configure-only", "--yes"],
    );
    assert_eq!(exit, 0, "{output}");
    assert!(output.contains("--migrate-credentials"), "{output}");
    assert_eq!(
        fs::read_to_string(config_path(&fx)).expect("read"),
        before,
        "{output}"
    );
}

#[test]
fn an_unparseable_config_is_left_byte_identical() {
    let fx = fixture();
    let path = config_path(&fx);
    fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    fs::write(&path, "providers: [unterminated\n").expect("seed");
    let key = fake_key();
    let (exit, output) = run(
        &fx,
        &[("OPENROUTER_API_KEY", key.as_str())],
        &[
            "install",
            "hermes",
            "--configure-only",
            "--migrate-credentials",
        ],
    );
    assert_eq!(exit, 1, "{output}");
    assert!(output.contains("left untouched"), "{output}");
    assert_eq!(
        fs::read_to_string(&path).expect("read"),
        "providers: [unterminated\n"
    );
}

#[test]
fn dir_and_target_are_refused_together() {
    let fx = fixture();
    let (exit, output) = run(
        &fx,
        &[],
        &[
            "install",
            "hermes",
            "--dry-run",
            "--dir",
            "/tmp/a",
            "--target",
            "/tmp/b",
        ],
    );
    assert_eq!(exit, 2, "{output}");
}

#[test]
fn explicit_migration_provider_copies_only_that_provider() {
    let fx = fixture();
    seed_config(&fx);
    let key = fake_key();
    let (exit, output) = run(
        &fx,
        &[
            ("OPENROUTER_API_KEY", &key),
            ("OPENAI_API_KEY", "fake-openai-key"),
            ("CLUD_ALLOW_METERED", "1"),
            ("CLUD_METERED_PROVIDER", "codex"),
        ],
        &[
            "install",
            "hermes",
            "--configure-only",
            "--yes",
            "--migrate-credentials",
            "--migrate-provider",
            "openrouter",
        ],
    );
    assert_eq!(exit, 0, "{output}");
    assert!(
        output.contains("clud-codex"),
        "Codex must be offered: {output}"
    );
    let text = fs::read_to_string(config_path(&fx)).unwrap();
    assert!(text.contains("openrouter:"));
    assert!(!text.contains("clud-codex:"));
    assert!(!output.contains(&key));
    assert!(!fx
        .home
        .join(".config/systemd/user/clud-serve-codex.service")
        .exists());
}

#[test]
fn unavailable_migration_provider_does_not_copy_other_credentials() {
    let fx = fixture();
    seed_config(&fx);
    let before = fs::read(config_path(&fx)).unwrap();
    let key = fake_key();
    let (exit, output) = run(
        &fx,
        &[("OPENROUTER_API_KEY", &key)],
        &[
            "install",
            "hermes",
            "--configure-only",
            "--yes",
            "--migrate-provider",
            "clud-codex",
        ],
    );
    assert_eq!(exit, 1, "{output}");
    assert!(output.contains("no available credential"), "{output}");
    assert_eq!(fs::read(config_path(&fx)).unwrap(), before);
}

#[test]
fn configure_only_target_overrides_hermes_home_and_preserves_default_config() {
    let fx = fixture();
    seed_config(&fx);
    let original = fs::read(config_path(&fx)).unwrap();
    let env_home = fx.home.join("environment-hermes");
    fs::create_dir_all(&env_home).unwrap();
    fs::write(env_home.join("config.yaml"), "# environment home\n").unwrap();
    let target = fx.home.join("desktop hermes");
    let key = fake_key();
    let (exit, output) = run(
        &fx,
        &[
            ("OPENROUTER_API_KEY", &key),
            ("HERMES_HOME", env_home.to_str().unwrap()),
        ],
        &[
            "install",
            "hermes",
            "--configure-only",
            "--target",
            target.to_str().unwrap(),
            "--yes",
            "--migrate-provider",
            "openrouter",
        ],
    );
    assert_eq!(exit, 0, "{output}");
    assert!(fs::read_to_string(target.join("config.yaml"))
        .unwrap()
        .contains("openrouter:"));
    assert_eq!(fs::read(config_path(&fx)).unwrap(), original);
    assert_eq!(
        fs::read_to_string(env_home.join("config.yaml")).unwrap(),
        "# environment home\n"
    );
    assert!(!target.join(".hermes/config.yaml").exists());
}

#[test]
fn configure_only_target_dry_run_reports_config_without_writing() {
    let fx = fixture();
    let target = fx.home.join("desktop-hermes");
    let (exit, output) = run(
        &fx,
        &[],
        &[
            "install",
            "hermes",
            "--configure-only",
            "--target",
            target.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert_eq!(exit, 0, "{output}");
    assert!(
        output.contains(&format!(
            "install: config {}",
            target.join("config.yaml").display()
        )),
        "{output}"
    );
    assert!(!target.exists());
}
