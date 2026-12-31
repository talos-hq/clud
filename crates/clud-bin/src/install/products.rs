//! The product registry (#2609): identity only, no logic.
//!
//! Adding a product is a row here plus whatever the configure step needs to
//! write that product's config. The runner in [`super::command`] never names a
//! product.

/// Where a product's bootstrap script comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bootstrap {
    /// A script in a GitHub repository, fetched at a ref (`--ref`). It accepts
    /// the product's own `--version`.
    Repository {
        /// `owner/repo` the bootstrap is fetched from.
        repo: &'static str,
        /// Path of the bootstrap script inside that repository.
        path: &'static str,
        /// Branch the bootstrap is fetched from by default.
        branch: &'static str,
    },
    /// The vendor's own published installer: one URL per host family, with no
    /// ref to choose and no version flag.
    Vendor {
        unix: &'static str,
        /// PowerShell. Reported, never run by clud: choosing between the Store,
        /// the MSIX and this script is the Windows work in #3657.
        windows: &'static str,
    },
}

/// Default install directory of a product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultDir {
    /// A path under the user's home.
    UserHome(&'static str),
    /// A path under the product's config home, so relocating one moves both.
    ConfigHome(&'static str),
}

/// One installable agent product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Product {
    /// The word the user types after `clud install`.
    pub target: &'static str,
    /// Human name used in prompts and reports.
    pub display: &'static str,
    pub bootstrap: Bootstrap,
    /// Environment variable the bootstrap reads its install directory from.
    pub dir_env: &'static str,
    pub default_dir: DefaultDir,
    /// Environment variable that relocates the product's config home.
    pub home_env: &'static str,
    /// Default config home, as a path under the user's home.
    pub default_home: &'static str,
    /// Config file name inside that home.
    pub config_file: &'static str,
    /// Bootstrap flag that skips the product's own setup (`--no-configure`).
    pub skip_setup_flag: Option<&'static str>,
    /// `--yes` must pass that flag too, because the product's setup would
    /// otherwise still prompt on the controlling terminal.
    pub yes_skips_setup: bool,
    /// The command that reconfigures this product later.
    pub setup_hint: &'static str,
    /// Whether the configure step syncs the `clud-mcp` skill into its home.
    pub mcp_skill: bool,
}

impl Bootstrap {
    /// The URL the script is fetched from. A vendor URL ignores `reference`,
    /// which the command refuses for those products.
    pub fn url(&self, reference: Option<&str>, windows: bool) -> String {
        match self {
            Self::Repository { repo, path, branch } => format!(
                "https://raw.githubusercontent.com/{repo}/{}/{path}",
                reference.unwrap_or(branch)
            ),
            Self::Vendor { windows: url, .. } if windows => (*url).to_string(),
            Self::Vendor { unix, .. } => (*unix).to_string(),
        }
    }

    /// The source for a report line: `owner/repo@ref/path`, or the vendor URL.
    pub fn label(&self, reference: Option<&str>, windows: bool) -> String {
        match self {
            Self::Repository { repo, path, branch } => {
                format!("{repo}@{}/{path}", reference.unwrap_or(branch))
            }
            Self::Vendor { .. } => self.url(reference, windows),
        }
    }
}

/// Every product `clud install` accepts. Order is the order the unknown-target
/// error lists them in.
///
/// `hermes` is always the official Nous Research build; Hermes Slim is a
/// separate product installed only by its own name (#3657, #3709).
pub const PRODUCTS: &[Product] = &[
    Product {
        target: "hermes",
        display: "official Nous Research Hermes Agent",
        bootstrap: Bootstrap::Vendor {
            unix: "https://hermes-agent.nousresearch.com/install.sh",
            windows: "https://hermes-agent.nousresearch.com/install.ps1",
        },
        dir_env: "HERMES_INSTALL_DIR",
        default_dir: DefaultDir::ConfigHome("hermes-agent"),
        home_env: "HERMES_HOME",
        default_home: ".hermes",
        config_file: "config.yaml",
        skip_setup_flag: Some("--non-interactive"),
        yes_skips_setup: true,
        setup_hint: "clud install hermes --configure-only",
        mcp_skill: true,
    },
    Product {
        target: "hermes-slim",
        display: "hermes-slim",
        bootstrap: Bootstrap::Repository {
            repo: "talos-hq/hermes-slim",
            path: "slim/install.sh",
            branch: "main",
        },
        dir_env: "HERMES_SLIM_DIR",
        default_dir: DefaultDir::UserHome(".hermes-slim"),
        home_env: "HERMES_HOME",
        default_home: ".hermes",
        config_file: "config.yaml",
        skip_setup_flag: Some("--no-setup"),
        yes_skips_setup: false,
        setup_hint: "hermes setup clud",
        mcp_skill: true,
    },
    Product {
        target: "talos",
        display: "talos",
        bootstrap: Bootstrap::Repository {
            repo: "talos-hq/talos",
            path: "scripts/install.sh",
            branch: "main",
        },
        dir_env: "HERMES_INSTALL_DIR",
        default_dir: DefaultDir::UserHome(".hermes"),
        home_env: "HERMES_HOME",
        default_home: ".hermes",
        config_file: "config.yaml",
        skip_setup_flag: None,
        yes_skips_setup: false,
        setup_hint: "talos setup clud",
        mcp_skill: false,
    },
];

/// Resolve a target word case-insensitively.
pub fn find(target: &str) -> Option<&'static Product> {
    PRODUCTS
        .iter()
        .find(|product| product.target.eq_ignore_ascii_case(target))
}

/// The accepted targets, for an error message.
pub fn names() -> String {
    PRODUCTS
        .iter()
        .map(|product| product.target)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_product_is_findable_by_its_own_target() {
        for product in PRODUCTS {
            assert_eq!(find(product.target).map(|p| p.target), Some(product.target));
        }
    }

    #[test]
    fn lookup_ignores_case_and_never_matches_a_stranger() {
        assert_eq!(find("HERMES").map(|p| p.target), Some("hermes"));
        assert!(find("codex").is_none());
        assert!(find("").is_none());
    }

    #[test]
    fn targets_are_unique_and_lowercase() {
        let mut seen = Vec::new();
        for product in PRODUCTS {
            assert!(
                product
                    .target
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-'),
                "{} must be lowercase",
                product.target
            );
            assert!(
                !seen.contains(&product.target),
                "duplicate {}",
                product.target
            );
            seen.push(product.target);
        }
    }

    #[test]
    fn hermes_is_the_official_build_and_slim_needs_its_own_name() {
        let hermes = find("hermes").expect("hermes");
        for windows in [false, true] {
            let url = hermes.bootstrap.url(None, windows);
            assert!(
                url.starts_with("https://hermes-agent.nousresearch.com/install."),
                "{url}"
            );
            assert_eq!(hermes.bootstrap.label(None, windows), url);
        }
        assert!(!format!("{hermes:?}").to_ascii_lowercase().contains("slim"));
        let slim = find("hermes-slim").expect("hermes-slim").bootstrap;
        assert_eq!(
            slim.url(None, false),
            "https://raw.githubusercontent.com/talos-hq/hermes-slim/main/slim/install.sh"
        );
        assert!(slim.url(Some("v1"), false).contains("/v1/"));
        assert_eq!(
            slim.label(Some("v1"), false),
            "talos-hq/hermes-slim@v1/slim/install.sh"
        );
    }

    #[test]
    fn names_lists_every_target_in_registry_order() {
        assert_eq!(names(), "hermes, hermes-slim, talos");
    }
}
