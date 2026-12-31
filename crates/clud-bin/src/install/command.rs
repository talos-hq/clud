//! `clud install <product>` (#2609) — the steps behind the command.
//!
//! 1. resolve the product from [`super::products`];
//! 2. fetch the product's bootstrap at a pinned ref into clud's cache;
//! 3. run it with the caller's terminal, so the product's own wizard works;
//! 4. offer to migrate clud's provider credentials into the product;
//! 5. print what to run next.
//!
//! `--dry-run` does 1 and reports 2-5 without touching the network or the disk.
//! See docs/architecture/install-products.md.

use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use super::products::{self, Bootstrap, DefaultDir, Product};

/// Exit status for a refused or impossible request (usage-level failure).
pub const EXIT_USAGE: i32 = 2;
/// Largest bootstrap clud will accept from a product repository.
const MAX_BOOTSTRAP_BYTES: usize = 512 * 1024;
/// Session-scoped harness and proxy variables a product must never see or
/// persist (the same list as the `clud-hermes-install` skill). Any other
/// `CLUD_REMOTE_PROXY_*` name is matched by prefix. The user's own provider
/// keys, such as `OPENROUTER_API_KEY`, are not session state.
const REMOTE_PROXY_VARS: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    "CLAUDE_CONFIG_DIR",
    "ANTHROPIC_CONFIG_DIR",
    "CODEX_HOME",
];

#[derive(Debug, Clone)]
pub struct Options {
    /// The word typed after `clud install`.
    pub target: String,
    pub dry_run: bool,
    pub yes: bool,
    /// Install directory (`--dir`), passed to the bootstrap through its own
    /// environment variable.
    pub dir: Option<PathBuf>,
    /// Existing install to configure (`--target`), for `--configure-only`.
    pub product_dir: Option<PathBuf>,
    /// Repository ref the bootstrap is fetched from.
    pub reference: Option<String>,
    /// Product version, passed straight to the product's own installer.
    pub version: Option<String>,
    /// Run the configure step (false with `--no-configure`).
    pub configure: bool,
    /// Skip the bootstrap and only configure (`--configure-only`).
    pub configure_only: bool,
    /// Migrate credentials without asking; `--yes` alone never does this.
    pub migrate_credentials: bool,
    /// Only these providers; an explicit opt-in even without migrate_credentials.
    pub migrate_providers: Vec<String>,
    /// Arguments after `--`, forwarded to the product's installer.
    pub passthrough: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            target: String::new(),
            dry_run: false,
            yes: false,
            dir: None,
            product_dir: None,
            reference: None,
            version: None,
            configure: true,
            configure_only: false,
            migrate_credentials: false,
            migrate_providers: Vec::new(),
            passthrough: Vec::new(),
        }
    }
}

/// Run against the real home, terminal and network.
pub fn run(options: &Options) -> i32 {
    let Some(home) = crate::home::user_home() else {
        eprintln!("clud install: cannot resolve the home directory");
        return 1;
    };
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut stdout = std::io::stdout().lock();
    let code = run_at(&home, options, interactive, &mut stdout);
    let _ = stdout.flush();
    code
}

fn run_at(home: &Path, options: &Options, interactive: bool, out: &mut dyn Write) -> i32 {
    let Some(product) = products::find(&options.target) else {
        eprintln!(
            "clud install: unknown product {:?}; known products: {}",
            options.target,
            products::names()
        );
        return EXIT_USAGE;
    };
    if options.dir.is_some() && options.product_dir.is_some() {
        eprintln!("clud install: --dir and --target are mutually exclusive");
        return EXIT_USAGE;
    }
    for id in &options.migrate_providers {
        if let Err(error) = super::migration::provider(id) {
            eprintln!("clud install: {error}");
            return EXIT_USAGE;
        }
    }
    if let Some(refusal) = unsupported_selection(product, options) {
        eprintln!("clud install: {refusal}");
        return EXIT_USAGE;
    }
    let reference = options.reference.as_deref();
    let config_home = configuration_home(
        home,
        product,
        options,
        std::env::var_os(product.home_env).map(PathBuf::from),
    );
    let dir = options
        .dir
        .clone()
        .or_else(|| options.product_dir.clone())
        .unwrap_or_else(|| match product.default_dir {
            DefaultDir::UserHome(path) => home.join(path),
            DefaultDir::ConfigHome(path) => config_home.join(path),
        });
    report_plan(product, reference, &dir, &config_home, out);

    if options.dry_run {
        let _ = writeln!(
            out,
            "install: dry run; nothing fetched, run or written; reconfigure later with {}",
            product.setup_hint
        );
        return 0;
    }

    if !options.configure_only {
        if let Some(refusal) = unsupported_host(product, crate::platform::host::WINDOWS) {
            eprintln!("clud install: {refusal}");
            return EXIT_USAGE;
        }
        if !options.yes && !interactive {
            eprintln!("clud install: a terminal or --yes is required before installing");
            return EXIT_USAGE;
        }
        let script = match fetch_bootstrap(home, product, reference) {
            Ok(script) => script,
            Err(error) => {
                eprintln!("clud install: {error}");
                return 1;
            }
        };
        let _ = writeln!(out, "install: bootstrap cached at {}", script.display());
        if let Err(failure) = run_bootstrap(&script, product, &dir, options) {
            eprintln!(
                "clud install: the {} installer failed ({})",
                product.display, failure.summary
            );
            return 1;
        }
        let _ = writeln!(
            out,
            "install: {} installed in {}",
            product.display,
            dir.display()
        );
    }

    if !options.configure {
        let _ = writeln!(
            out,
            "install: done; reconfigure later with {}",
            product.setup_hint
        );
        return 0;
    }
    configure(&config_home, product, options, out)
}

/// The resolved product, source and paths, printed before anything runs.
fn report_plan(
    product: &Product,
    reference: Option<&str>,
    dir: &Path,
    config_home: &Path,
    out: &mut dyn Write,
) {
    let _ = writeln!(
        out,
        "install: product {} ({})",
        product.target, product.display
    );
    let _ = writeln!(
        out,
        "install: bootstrap {}",
        product
            .bootstrap
            .label(reference, crate::platform::host::WINDOWS)
    );
    let _ = writeln!(
        out,
        "install: directory {} (via {})",
        dir.display(),
        product.dir_env
    );
    let _ = writeln!(
        out,
        "install: config {}",
        super::configure::config_path(config_home, product).display()
    );
}

/// A vendor installer is one published script: there is no ref to fetch it at,
/// and no version flag to forward (#3709).
fn unsupported_selection(product: &Product, options: &Options) -> Option<String> {
    if options.configure_only || !matches!(product.bootstrap, Bootstrap::Vendor { .. }) {
        return None;
    }
    let flag = if options.version.is_some() {
        "--version"
    } else if options.reference.is_some() {
        "--ref"
    } else {
        return None;
    };
    Some(format!(
        "{flag} is not supported for {}: its installer has no version flag. Without {flag} it \
         installs the latest stable release; use `clud install {} -- --channel main` for \
         the newest commit, or `-- --commit SHA` to pin one",
        product.display, product.target
    ))
}

/// clud runs shell bootstraps only, so a vendor's Windows installer is named
/// for the user instead of being replaced by another product.
fn unsupported_host(product: &Product, windows: bool) -> Option<String> {
    let Bootstrap::Vendor { windows: url, .. } = product.bootstrap else {
        return None;
    };
    windows.then(|| {
        format!(
            "cannot install {} on Windows from here. On Windows 11 22H2 or later install Hermes \
             Agent from the Microsoft Store; on Windows 10 run `iex (irm {url})` in a \
             non-elevated PowerShell. Then run \
             `{} --target \"$env:LOCALAPPDATA\\hermes\"`",
            product.display, product.setup_hint
        )
    })
}

/// An explicit configure-only target is the Hermes home, independent of the
/// bootstrap directory. Normal installs keep the product's existing home rules.
fn configuration_home(
    home: &Path,
    product: &Product,
    options: &Options,
    environment_home: Option<PathBuf>,
) -> PathBuf {
    if options.configure_only {
        if let Some(target) = &options.product_dir {
            return target.clone();
        }
    }
    environment_home
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(product.default_home))
}

/// The credential-migration step (#2609). A secret goes from the vault straight
/// into the product's config; only the file and the providers are named.
fn configure(
    product_home: &Path,
    product: &Product,
    options: &Options,
    out: &mut dyn Write,
) -> i32 {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let code = super::configure::run(
        product,
        product_home,
        options.migrate_credentials,
        &options.migrate_providers,
        options.yes,
        interactive,
        out,
    );
    if code == 0 {
        if product.mcp_skill {
            match crate::skills::install_hermes_mcp_skill(product_home) {
                Ok(report) if !report.installed.is_empty() || !report.refreshed.is_empty() => {
                    let _ = writeln!(
                        out,
                        "install: synced clud-mcp skill into {}",
                        crate::skills::hermes_mcp_skill_dir(product_home).display()
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    eprintln!("clud install: note: could not sync clud-mcp skill: {error}");
                }
            }
        }
        let _ = writeln!(
            out,
            "install: reconfigure later with {}",
            product.setup_hint
        );
    }
    code
}

#[derive(Debug)]
struct Failure {
    summary: String,
}

/// Download the product's bootstrap into `~/.clud/cache/install/<target>/`.
fn fetch_bootstrap(
    home: &Path,
    product: &Product,
    reference: Option<&str>,
) -> Result<PathBuf, String> {
    let url = product
        .bootstrap
        .url(reference, crate::platform::host::WINDOWS);
    let agent = crate::http_client::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(15))
        .timeout_read(std::time::Duration::from_secs(30))
        .build();
    let response = agent
        .get(&url)
        .call()
        .map_err(|error| format!("cannot fetch {url}: {error}"))?;
    let mut body = Vec::new();
    response
        .into_reader()
        .take(MAX_BOOTSTRAP_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|error| format!("cannot read {url}: {error}"))?;
    if body.is_empty() {
        return Err(format!("{url} returned an empty script"));
    }
    if body.len() > MAX_BOOTSTRAP_BYTES {
        return Err(format!(
            "{url} is larger than the {MAX_BOOTSTRAP_BYTES}-byte bootstrap cap"
        ));
    }
    if !body.starts_with(b"#!") {
        return Err(format!("{url} is not a shell script (no shebang)"));
    }
    let directory = home
        .join(".clud")
        .join("cache")
        .join("install")
        .join(product.target);
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
    let path = directory.join("bootstrap.sh");
    std::fs::write(&path, &body)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(path)
}

/// The bootstrap's environment: the caller's, minus the session proxy inside a
/// `clud remote` shell, plus the product's directory variable.
fn bootstrap_env(
    parent: impl Iterator<Item = (String, String)>,
    product: &Product,
    dir: &Path,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = parent.filter(|(key, _)| key != product.dir_env).collect();
    if env
        .iter()
        .any(|(key, _)| key == crate::remote_connect::proxy::ORIGIN)
    {
        env.retain(|(key, _)| {
            !key.to_ascii_uppercase().starts_with("CLUD_REMOTE_PROXY_")
                && !REMOTE_PROXY_VARS
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
        });
    }
    env.push((
        product.dir_env.to_string(),
        dir.to_string_lossy().into_owned(),
    ));
    env
}

/// Run the bootstrap with the caller's terminal inherited, so the product's own
/// wizard works, and with its directory variable set.
///
/// `running-process` uses a cleared environment whenever `env` is `Some`, so the
/// parent's variables are carried over explicitly rather than silently dropped.
fn run_bootstrap(
    script: &Path,
    product: &Product,
    dir: &Path,
    options: &Options,
) -> Result<(), Failure> {
    use running_process::{CommandSpec, NativeProcess, ProcessConfig, StderrMode, StdinMode};

    // The host boundary decides how a script is executed: on Unix the script
    // runs through its own shebang (hermes-slim's is `#!/bin/sh`, talos' is
    // `#!/usr/bin/env bash`), on Windows it runs under bash.
    let mut argv = crate::platform::script_exec::script_argv(script).map_err(|error| Failure {
        summary: format!("cannot prepare {}: {error}", script.display()),
    })?;
    if let Some(version) = &options.version {
        argv.push("--version".to_string());
        argv.push(version.clone());
    }
    if !options.configure || (options.yes && product.yes_skips_setup) {
        argv.extend(product.skip_setup_flag.map(str::to_string));
    }
    // Appended as-is, not behind a `--`: hermes-slim's bootstrap treats a bare
    // `--` as "hand the rest to hermes-slim-setup", while talos' rejects any
    // argument it does not know, so a separator is one product's syntax.
    argv.extend(options.passthrough.iter().cloned());

    let env = bootstrap_env(std::env::vars(), product, dir);

    let process = NativeProcess::new(ProcessConfig {
        command: CommandSpec::Argv(argv),
        // No cwd: the bootstrap only reads its directory from the environment,
        // and the target may not exist yet.
        cwd: None,
        env: Some(env),
        capture: false,
        stderr_mode: StderrMode::Stdout,
        creationflags: None,
        create_process_group: false,
        stdin_mode: StdinMode::Inherit,
        nice: None,
        address_space_limit_bytes: None,
    });
    process.start().map_err(|error| Failure {
        summary: format!("cannot start {}: {error}", script.display()),
    })?;
    let code = crate::subprocess::wait_or_terminate(&process, std::time::Duration::from_secs(1800))
        .map_err(|error| Failure {
            summary: format!("cannot wait for {}: {error}", script.display()),
        })?;
    if code == 0 {
        Ok(())
    } else {
        Err(Failure {
            summary: format!("exit {code}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(target: &str) -> Options {
        Options {
            target: target.to_string(),
            ..Options::default()
        }
    }

    fn tempdir() -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "clud-install-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("tempdir");
        base
    }

    #[test]
    fn configure_only_target_has_precedence_over_the_environment_and_default() {
        let product = products::find("hermes").unwrap();
        let mut opts = options("hermes");
        opts.configure_only = true;
        opts.product_dir = Some(PathBuf::from("desktop-hermes"));
        for environment in [None, Some(PathBuf::from("other-home"))] {
            assert_eq!(
                configuration_home(Path::new("user"), product, &opts, environment),
                PathBuf::from("desktop-hermes")
            );
        }
    }

    #[test]
    fn normal_install_directory_does_not_relocate_the_configuration_home() {
        let product = products::find("hermes").unwrap();
        let mut opts = options("hermes");
        opts.dir = Some(PathBuf::from("install-bin"));
        assert_eq!(
            configuration_home(Path::new("user"), product, &opts, None),
            PathBuf::from("user/.hermes")
        );
        opts.dir = None;
        opts.product_dir = Some(PathBuf::from("install-bin"));
        assert_eq!(
            configuration_home(
                Path::new("user"),
                product,
                &opts,
                Some(PathBuf::from("env-home"))
            ),
            PathBuf::from("env-home")
        );
        opts.configure_only = true;
        opts.product_dir = None;
        assert_eq!(
            configuration_home(Path::new("user"), product, &opts, Some(PathBuf::new())),
            PathBuf::from("user/.hermes")
        );
        assert_eq!(
            configuration_home(
                Path::new("user"),
                product,
                &opts,
                Some(PathBuf::from("env-home"))
            ),
            PathBuf::from("env-home")
        );
    }

    #[test]
    fn an_unknown_product_is_refused_with_the_known_ones() {
        let home = tempdir();
        let mut out = Vec::new();
        let code = run_at(&home, &options("nope"), false, &mut out);
        assert_eq!(code, EXIT_USAGE);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_dry_run_reports_the_plan_and_writes_nothing() {
        let home = tempdir();
        let mut out = Vec::new();
        let mut opts = options("hermes");
        opts.dry_run = true;
        let code = run_at(&home, &opts, false, &mut out);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("bootstrap https://hermes-agent.nousresearch.com/install."),
            "{text}"
        );
        assert!(text.contains("Nous Research"), "{text}");
        assert!(!text.to_ascii_lowercase().contains("slim"), "{text}");
        assert_eq!(std::fs::read_dir(&home).expect("home").count(), 0);
        let _ = std::fs::remove_dir_all(home);
    }

    /// #3709: Slim is a separate product, reached only by its own name.
    #[test]
    fn slim_keeps_its_plan_behind_its_own_target() {
        let home = tempdir();
        let mut out = Vec::new();
        let mut opts = options("hermes-slim");
        opts.dry_run = true;
        assert_eq!(run_at(&home, &opts, false, &mut out), 0);
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("talos-hq/hermes-slim@main/slim/install.sh"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "directory {} (via HERMES_SLIM_DIR)",
                home.join(".hermes-slim").display()
            )),
            "{text}"
        );
        assert_eq!(std::fs::read_dir(&home).expect("home").count(), 0);
        let _ = std::fs::remove_dir_all(home);
    }

    /// The official script has no version flag and is served from one URL, so
    /// forwarding either would fail midway or install something else.
    #[test]
    fn official_hermes_refuses_version_and_ref_before_doing_anything() {
        for (version, reference) in [(Some("v1.2.3"), None), (None, Some("v1.2.3"))] {
            let home = tempdir();
            let mut opts = options("hermes");
            opts.yes = true;
            opts.dry_run = true;
            opts.version = version.map(str::to_string);
            opts.reference = reference.map(str::to_string);
            let mut out = Vec::new();
            assert_eq!(run_at(&home, &opts, false, &mut out), EXIT_USAGE);
            assert_eq!(std::fs::read_dir(&home).expect("home").count(), 0);
            let _ = std::fs::remove_dir_all(home);
        }
    }

    /// Run a stand-in bootstrap and return the arguments it received.
    fn bootstrap_arguments(target: &str, options: &Options) -> Vec<String> {
        let home = tempdir();
        let product = products::find(target).expect("product");
        let script = home.join("bootstrap.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do echo \"$a\"; done > \"${}/seen\"\n",
                product.dir_env
            ),
        )
        .expect("seed");
        run_bootstrap(&script, product, &home, options).expect("runs");
        let seen = std::fs::read_to_string(home.join("seen")).expect("read");
        let _ = std::fs::remove_dir_all(home);
        seen.lines().map(str::to_string).collect()
    }

    #[test]
    fn no_configure_also_stops_the_products_own_setup() {
        let options = Options {
            configure: false,
            passthrough: vec!["--extra".to_string()],
            ..Options::default()
        };
        assert_eq!(
            bootstrap_arguments("hermes", &options),
            ["--non-interactive", "--extra"]
        );
        assert_eq!(
            bootstrap_arguments("hermes-slim", &options),
            ["--no-setup", "--extra"]
        );
        assert_eq!(bootstrap_arguments("talos", &options), ["--extra"]);
    }

    /// `--yes` promises no prompts, and the official wizard reads `/dev/tty`
    /// even when stdin is not a terminal. Slim and talos keep their behavior.
    #[test]
    fn yes_keeps_the_official_installer_from_prompting() {
        let options = Options {
            yes: true,
            ..Options::default()
        };
        assert_eq!(
            bootstrap_arguments("hermes", &options),
            ["--non-interactive"]
        );
        assert!(bootstrap_arguments("hermes-slim", &options).is_empty());
        assert!(bootstrap_arguments("talos", &options).is_empty());
        assert!(bootstrap_arguments("hermes", &Options::default()).is_empty());
    }

    #[test]
    fn a_remote_session_proxy_never_reaches_the_bootstrap() {
        let product = products::find("hermes").expect("hermes");
        let keys = |remote: bool| -> Vec<String> {
            let mut parent = vec![
                ("PATH", "/bin"),
                ("OPENROUTER_API_KEY", "user-owned"),
                ("OPENAI_API_KEY", "ct_session"),
                ("ANTHROPIC_BASE_URL", "http://127.0.0.1:1"),
            ];
            if remote {
                parent.push((
                    crate::remote_connect::proxy::ORIGIN,
                    "https://example.invalid",
                ));
                parent.push(("CLUD_REMOTE_PROXY_TOKEN", "ct_session"));
            }
            bootstrap_env(
                parent
                    .into_iter()
                    .map(|(key, value)| (key.to_string(), value.to_string())),
                product,
                Path::new("dir"),
            )
            .into_iter()
            .map(|(key, _)| key)
            .collect()
        };
        assert_eq!(
            keys(true),
            ["PATH", "OPENROUTER_API_KEY", "HERMES_INSTALL_DIR"]
        );
        assert_eq!(
            keys(false).len(),
            5,
            "a local install keeps its environment"
        );
    }

    #[test]
    fn windows_names_the_official_installer_instead_of_running_another_product() {
        let hermes = products::find("hermes").expect("hermes");
        let refusal = unsupported_host(hermes, true).expect("refused");
        assert!(refusal.contains("Microsoft Store"), "{refusal}");
        assert!(
            refusal.contains("nousresearch.com/install.ps1"),
            "{refusal}"
        );
        assert!(
            refusal.contains("--configure-only --target \"$env:LOCALAPPDATA\\hermes\""),
            "{refusal}"
        );
        assert!(!refusal.to_ascii_lowercase().contains("slim"), "{refusal}");
        assert!(unsupported_host(hermes, false).is_none());
        for other in ["hermes-slim", "talos"] {
            assert!(unsupported_host(products::find(other).unwrap(), true).is_none());
        }
    }

    #[test]
    fn slim_and_talos_still_receive_the_requested_version() {
        let options = Options {
            version: Some("v0.9.1".to_string()),
            ..Options::default()
        };
        for target in ["hermes-slim", "talos"] {
            assert_eq!(
                bootstrap_arguments(target, &options),
                ["--version", "v0.9.1"]
            );
        }
    }

    #[test]
    fn installing_off_a_terminal_without_yes_is_refused_before_any_fetch() {
        let home = tempdir();
        let mut out = Vec::new();
        let code = run_at(&home, &options("talos"), false, &mut out);
        assert_eq!(code, EXIT_USAGE);
        assert!(!home.join(".clud/cache/install/talos").exists());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn the_bootstrap_runs_through_its_own_shebang_with_the_dir_and_extra_args() {
        let home = tempdir();
        let script = home.join("bootstrap.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s|%s' \"$HERMES_SLIM_DIR\" \"$1\" > \"$2\"\n",
        )
        .expect("seed");
        let product = products::find("hermes-slim").expect("hermes-slim");
        let dir = home.join("install-here");
        let seen = home.join("seen.txt");
        let options = Options {
            passthrough: vec!["--include-desktop".to_string(), seen.display().to_string()],
            ..Options::default()
        };
        run_bootstrap(&script, product, &dir, &options).expect("runs");
        assert_eq!(
            std::fs::read_to_string(&seen).expect("read"),
            format!("{}|--include-desktop", dir.display())
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_failing_bootstrap_reports_its_exit_status() {
        let home = tempdir();
        let script = home.join("bootstrap.sh");
        std::fs::write(&script, "#!/bin/sh\necho boom >&2\nexit 3\n").expect("seed");
        let product = products::find("talos").expect("talos");
        let options = Options::default();
        let failure =
            run_bootstrap(&script, product, &home.join("d"), &options).expect_err("fails");
        assert_eq!(failure.summary, "exit 3");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn dir_and_target_are_mutually_exclusive() {
        let home = tempdir();
        let mut out = Vec::new();
        let mut opts = options("hermes");
        opts.dir = Some(PathBuf::from("/tmp/a"));
        opts.product_dir = Some(PathBuf::from("/tmp/b"));
        let code = run_at(&home, &opts, true, &mut out);
        assert_eq!(code, EXIT_USAGE);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_configure_only_run_installs_nothing_and_names_the_reconfigure_hint() {
        let home = tempdir();
        let mut out = Vec::new();
        let mut opts = options("hermes");
        opts.configure_only = true;
        let code = run_at(&home, &opts, false, &mut out);
        assert_eq!(code, 0);
        let text = String::from_utf8(out).expect("utf8");
        assert!(
            text.contains("clud install hermes --configure-only"),
            "{text}"
        );
        assert!(!home.join(".clud").exists());
        let _ = std::fs::remove_dir_all(home);
    }
}
