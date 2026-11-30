//! One admin merge gate for the agent and standalone gh aliases.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use kernal_api::platform::fs::TemporaryDirectory;
use serde::Deserialize;
use url::Url;

const DEADLINE: Duration = Duration::from_secs(120);

#[derive(Default)]
struct Merge<'a> {
    selector: Option<&'a OsStr>,
    repo: Option<&'a OsStr>,
    expected_head: Option<&'a OsStr>,
    forwarded: Vec<&'a OsStr>,
    admin: bool,
    skip: bool,
    auto: bool,
    help: bool,
    extra_selector: bool,
    invalid_option_encoding: bool,
}

// pflag permits interspersed flags, --flag=value and short flag bundles.
fn long_value(name: &str) -> bool {
    matches!(
        name,
        "repo" | "match-head-commit" | "author-email" | "body" | "body-file" | "subject"
    )
}

fn flag_value<'a>(
    attached: Option<&'a str>,
    remaining: &mut std::slice::Iter<'a, OsString>,
) -> Option<&'a OsStr> {
    attached
        .map(OsStr::new)
        .or_else(|| remaining.next().map(OsString::as_os_str))
}

fn enabled(value: Option<&str>) -> bool {
    !matches!(value, Some("0" | "f" | "F" | "false" | "False" | "FALSE"))
}

fn parse(args: &[OsString]) -> Option<Merge<'_>> {
    let mut merge = Merge::default();
    let mut remaining = args.iter();
    for subcommand in ["pr", "merge"] {
        loop {
            let arg = remaining.next()?;
            if arg == subcommand {
                break;
            }
            // Cobra can dispatch flags written before or between subcommands.
            if arg == "--" || !merge.option(arg, &mut remaining) {
                return None;
            }
        }
    }
    while let Some(arg) = remaining.next() {
        if arg == "--" {
            for selector in remaining {
                merge.extra_selector |= merge.selector.replace(selector).is_some();
            }
            break;
        }
        if !merge.option(arg, &mut remaining) {
            merge.extra_selector |= merge.selector.replace(arg).is_some();
        }
    }
    Some(merge)
}

impl<'a> Merge<'a> {
    fn option(&mut self, arg: &'a OsStr, remaining: &mut std::slice::Iter<'a, OsString>) -> bool {
        if arg == "-" || !arg.as_encoded_bytes().starts_with(b"-") {
            return false;
        }
        match arg.to_str() {
            Some(word) if word.starts_with("--") => self.long(arg, word, remaining),
            Some(word) => self.short(arg, word, remaining),
            None => self.invalid_option_encoding = true,
        }
        true
    }

    fn long(
        &mut self,
        arg: &'a OsStr,
        word: &'a str,
        remaining: &mut std::slice::Iter<'a, OsString>,
    ) {
        let (name, attached) = word[2..]
            .split_once('=')
            .map_or((&word[2..], None), |(name, value)| (name, Some(value)));
        let value = long_value(name)
            .then(|| flag_value(attached, remaining))
            .flatten();
        match name {
            "repo" => self.repo = value,
            "match-head-commit" => self.expected_head = value,
            "skip-attestation" if attached.is_none() => self.skip = true,
            _ => {
                match name {
                    "admin" => self.admin = enabled(attached),
                    "auto" => self.auto = enabled(attached),
                    "help" => self.help = enabled(attached),
                    _ => {}
                }
                self.forwarded.push(arg);
                if attached.is_none() {
                    self.forwarded.extend(value);
                }
            }
        }
    }

    fn short(
        &mut self,
        arg: &'a OsStr,
        word: &'a str,
        remaining: &mut std::slice::Iter<'a, OsString>,
    ) {
        self.forwarded.push(arg);
        for (index, flag) in word[1..].char_indices() {
            let suffix = &word[index + 1 + flag.len_utf8()..];
            if "AbFRt".contains(flag) {
                let attached =
                    (!suffix.is_empty()).then(|| suffix.strip_prefix('=').unwrap_or(suffix));
                let value = flag_value(attached, remaining);
                if flag == 'R' {
                    self.repo = value;
                    // Keep a preceding bundle of short Boolean flags, e.g. -mR.
                    self.forwarded.pop();
                    if index != 0 {
                        self.forwarded.push(OsStr::new(&word[..index + 1]));
                    }
                } else if attached.is_none() {
                    self.forwarded.extend(value);
                }
                break;
            }
            if flag == 'h' {
                self.help = enabled(suffix.strip_prefix('='));
            }
            if suffix.starts_with('=') {
                break;
            }
        }
    }
}

pub(crate) fn uses_admin(args: &[OsString]) -> bool {
    parse(args).is_some_and(|merge| merge.admin && !merge.help)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    number: u64,
    url: String,
    head_ref_oid: String,
    base_ref_oid: String,
}

impl PullRequest {
    fn resolve(real: &Path, merge: &Merge<'_>) -> Result<Self, String> {
        let mut args = vec!["pr", "view", "--json", "number,url,headRefOid,baseRefOid"];
        if let Some(repo) = merge.repo {
            args.extend(["--repo", utf8(repo)?]);
        }
        if let Some(selector) = merge.selector {
            args.extend(["--", utf8(selector)?]);
        }
        let json = run(utf8(real.as_os_str())?, &args)?;
        let pr: Self = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        if !oid(&pr.head_ref_oid) || !oid(&pr.base_ref_oid) {
            return Err("GitHub returned an invalid head or base commit ID".into());
        }
        Ok(pr)
    }

    fn source(&self) -> Result<(Url, &str), String> {
        let remote = self
            .url
            .strip_suffix(&format!("/pull/{}", self.number))
            .ok_or("GitHub returned a PR URL that does not match the PR number")?;
        let url = Url::parse(remote).map_err(|e| e.to_string())?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url
                .path()
                .split('/')
                .skip(1)
                .filter(|part| !part.is_empty())
                .count()
                != 2
        {
            return Err("GitHub returned an invalid repository URL".into());
        }
        Ok((url, remote))
    }

    fn verify(&self, real: &Path) -> Result<(), String> {
        let (url, remote) = self.source()?;
        let api_path = format!(
            "repos{}/contents/ci-attestations.yml?ref={}",
            url.path(),
            self.base_ref_oid
        );
        let policy = run(
            utf8(real.as_os_str())?,
            &[
                "api",
                "--hostname",
                url.host_str().ok_or("missing host")?,
                "--jq",
                ".content",
                &api_path,
            ],
        )?;
        let temp = TemporaryDirectory::new().map_err(|e| e.to_string())?;
        let path = utf8(temp.path().as_os_str())?;
        run("git", &["-C", path, "init", "--quiet", "--template="])?;
        // The content API returns base64, preserving the YAML's line breaks
        // through the line-oriented process capture.
        let encoded: Vec<u8> = policy
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        let policy = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| format!("invalid base policy content: {e}"))?;
        std::fs::write(temp.path().join("ci-attestations.yml"), policy)
            .map_err(|e| e.to_string())?;
        // Depth two keeps the head's parents visible to prooft. It only reads
        // commit and tree objects, so a partial fetch needs no working files.
        run(
            "git",
            &[
                "-C",
                path,
                "-c",
                "credential.helper=!gh auth git-credential",
                "-c",
                "credential.interactive=false",
                "fetch",
                "--quiet",
                "--no-tags",
                "--depth=2",
                "--filter=blob:none",
                remote,
                &format!("refs/pull/{}/head", self.number),
            ],
        )?;
        let fetched = run("git", &["-C", path, "rev-parse", "FETCH_HEAD"])?;
        if fetched.trim() != self.head_ref_oid {
            return Err("the PR head changed during verification".into());
        }
        self.verify_prooft(path)
    }

    fn verify_prooft(&self, path: &str) -> Result<(), String> {
        let head = self.head_ref_oid.as_str();
        // verify rejects malformed and invalid trailers but allows missing
        // gates. emit returns the valid records with their original trees.
        run("prooft", &["-C", path, "verify", head])?;
        let json = run("prooft", &["-C", path, "emit", head])?;
        let bundle: ProofBundle = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        if bundle.sha == head
            && oid(&bundle.tree)
            && !bundle.attestations.is_empty()
            && bundle
                .attestations
                .iter()
                .all(|proof| proof.tree == bundle.tree)
        {
            Ok(())
        } else {
            Err("prooft found no valid attestation bundle for the exact head tree".into())
        }
    }
}

#[derive(Deserialize)]
struct ProofBundle {
    sha: String,
    tree: String,
    attestations: Vec<Proof>,
}

#[derive(Deserialize)]
struct Proof {
    tree: String,
}

fn utf8(value: &OsStr) -> Result<&str, String> {
    value
        .to_str()
        .ok_or_else(|| "expected a UTF-8 path or PR selector".into())
}

fn oid(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let argv = std::iter::once(program)
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let (code, stdout) =
        crate::backend_bootstrap::run_captured_command_with_deadline(argv, DEADLINE)
            .map_err(|e| format!("{program}: {e}"))?;
    if code == 0 {
        Ok(stdout)
    } else {
        Err(format!("{program} exited with status {code}"))
    }
}

/// Return new argv only for a verified or explicitly overridden admin merge.
pub(super) fn prepare(real: &Path, args: &[OsString]) -> Result<Option<Vec<OsString>>, String> {
    let Some(merge) = parse(args) else {
        return Ok(None);
    };
    if merge.help {
        return if merge.skip {
            Err("Use --help separately from --skip-attestation".into())
        } else {
            Ok(None)
        };
    }
    if !merge.admin {
        return if merge.skip {
            Err("--skip-attestation requires --admin".into())
        } else {
            Ok(None)
        };
    }
    if merge.invalid_option_encoding {
        return Err("gh admin merge flags must be UTF-8".into());
    }
    if merge.extra_selector {
        return Err("gh pr merge accepts at most one PR selector".into());
    }
    if merge.auto {
        return Err(
            "--admin does not support --auto: the verified head must be merged immediately".into(),
        );
    }
    let pr = PullRequest::resolve(real, &merge)?;
    pr.source()?;
    if merge
        .expected_head
        .is_some_and(|sha| sha != OsStr::new(&pr.head_ref_oid))
    {
        return Err(format!(
            "PR #{} head {} differs from --match-head-commit",
            pr.number, pr.head_ref_oid
        ));
    }
    if merge.skip {
        eprintln!(
            "WARNING: skipping prooft attestation for admin merge of PR #{} head {}",
            pr.number, pr.head_ref_oid
        );
    } else if let Err(error) = pr.verify(real) {
        return Err(format!(
            "PR #{} head {} is not attested; run ./push (prooft) or pass --admin --skip-attestation\n{error}",
            pr.number, pr.head_ref_oid
        ));
    }
    let mut forwarded = vec![
        OsString::from("pr"),
        OsString::from("merge"),
        OsString::from(pr.url),
        OsString::from("--match-head-commit"),
        OsString::from(pr.head_ref_oid),
    ];
    if let Some(repo) = merge.repo {
        forwarded.extend([OsString::from("--repo"), repo.to_owned()]);
    }
    forwarded.extend(merge.forwarded.into_iter().map(OsStr::to_owned));
    Ok(Some(forwarded))
}
