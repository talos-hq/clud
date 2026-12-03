# Installer Pages and release catalog

Issue #1468 uses GitHub Pages as the installer discovery endpoint. The catalog
is a `manifest.json` v1 Catalog, not the repository's internal test-bundle
manifest. Its `online_url` identity field stays
`https://talos-hq.github.io/clud/install/manifest.json` (installed binaries
compare it verbatim), and Pages serves it there directly. The `talosbot.ai`
custom domain is retired.

**Fetch order (#2449).** Clients and publishers read published metadata through
one ordered list per document — `crate::published_urls` in Rust,
`installer.catalog.INSTALL_CATALOG_URLS` and `models.publish.MODEL_MANIFEST_URLS`
in Python: GitHub Pages (`https://talos-hq.github.io/clud/...`) first, then a
GitHub-owned release-asset fallback. The
install catalog falls back to
`github.com/talos-hq/clud/releases/latest/download/installer-candidate-manifest.json`
(read in candidate mode, since `latest` only resolves to a published release);
the model manifest falls back to the `models-manifest.json` asset that
`model-pages.yml` uploads to the latest release, then the built-in table.
`ci/fetch_fallbacks.py` (`bash lint`) fails when a fetch site bypasses these
lists or a list stops ending with a GitHub-owned URL.

`installer/catalog.py` fetches the public GitHub release list and verifies each
candidate wheel or direct clud asset against GitHub's published SHA-256 and byte
size. Older wheel-only releases are advertised only when their archive contains
exactly one `clud`/`clud.exe` member with executable-format bytes. A direct
standalone binary takes precedence over a wheel for the same platform variant.
Historical Linux GNU assets carry `platform.libc=glibc` and
`variant.flavor=gnu`; verified static musl direct assets carry
`variant.flavor=static-musl` without a host libc requirement. The generator
rejects musl assets with an ELF interpreter or a needed shared library. The
canonical catalog excludes drafts and prereleases, retains every installable
stable version, and puts semantic versions newest first; `latest-stable` is a
channel pointer, not array position. A public prerelease has a separate
versioned `installer-candidate-manifest.json` attached to its final tag. That
catalog carries `channels.candidate` for the new version while
`channels.latest-stable` remains the previous public stable version.

The Rust reader in `crates/clud-bin/src/self_install/catalog.rs` accepts only a
bounded v1 clud Catalog with unique JSON keys, exact known platform variants,
matching release filenames and GitHub asset URLs, positive sizes, and SHA-256
digests. It rejects an incomplete or prerelease `latest-stable` pointer and
does not advertise incomplete historical releases. On Linux it selects a
static musl asset before GNU regardless of catalog row order. GNU-only history
requires an explicit host probe result proving a non-NixOS GNU loader and
glibc 2.17 or newer. The selected asset's size and digest are checked before
installation; a bad musl download is terminal rather than a reason to fall
back to GNU.

Candidate mode is opt-in through `CLUD_INSTALLER_CANDIDATE_TAG`. The native
binary validates a numeric release tag, fetches only the fixed GitHub release
asset URL, and parses a complete newer candidate row. Normal installs keep
using the canonical Pages URL and reject a candidate channel.

`installer/site.py` renders the exact Pages artifact paths: `index.html`,
`install/index.html`, `install/manifest.json`, `releases/index.html`,
`releases/manifest.json`, and `install.sh`. The project
root (`https://talos-hq.github.io/clud/`) serves the same download page as
`install/index.html`, which stays for `self_install::entry::INSTALL_PAGE`.
`releases/manifest.json` (`installer/releases_manifest.py`) publishes every
verified package type for the latest stable release and all historical stable
releases (Windows/macOS/Linux native executables including
`clud-<v>-universal-apple-darwin`, macOS `.dmg` installer, all Python wheels,
`.tar.gz` sdist, `SHA256SUMS`, `BUILD-IDS.txt`, catalogs, and debug symbols) on
GitHub Pages CDN without GitHub API rate limits; `releases/index.html` renders
direct download links for all latest package types plus collapsible historical
releases. `install/manifest.json` stays a strict v1 `manifest.json` Catalog for
installed `clud` binaries (`crates/clud-bin/src/self_install/catalog.rs`). The
landing page lists only verified direct native assets from the catalog's
`latest-stable` release. It prefers static musl over GNU Linux assets and shows
an explicit no-download message for wheel-only releases. Each link uses the
catalog's immutable release URL, filename, OS, architecture, and variant; the
page does not construct `/releases/latest/download/` links. It provides
terminal launch commands for the downloaded executable and links to Apple's
Open Anyway guidance for macOS. The verifier checks those links, the dropdown
entries, the inlined detection script, and root/install page identity against
the generated catalog.

From #2863 the release's macOS download is the stapled installer disk image,
`clud-<v>-macos.dmg` (Apple Silicon and Intel in one file; see
[native-installer.md](native-installer.md#macos-disk-image-and-install-cludapp)).
The catalog cannot name it, so `site.macos_installer` reads it from the
`latest-stable` release's assets, rechecks the API digest and size against the
bytes and requires the UDIF `koly` trailer. It is linked at its release URL,
not copied to Pages (it is a `.dmg`, so the `download` filename trick is not
needed, and it keeps the Pages artifact under the per-file limit). The page
lists it first, tells the visitor to double-click **Install clud**, and says
the image opens without a warning even offline. A release from before #2863
has no image, and its page keeps the per-architecture macOS rows.

### Download page detection

`installer/download.js` is inlined into the page. It reads
`navigator.userAgentData` (platform, then `architecture`/`bitness` via
`getHighEntropyValues`), falling back to `navigator.platform` and
`navigator.userAgent`. macOS browsers freeze the UA at "Intel Mac OS X" and the
platform at `MacIntel`, so without client hints (Safari, Firefox) the CPU is
unknowable. The page then assumes Apple Silicon and says so: "Detected: macOS ·
assuming Apple Silicon (aarch64) — most Macs since 2020." followed by a
"Switch to Intel." button that swaps the recommendation to
`x86_64-apple-darwin`. When the page lists the universal disk image, every Mac
gets it with no guess at all ("This download runs on Apple Silicon and
Intel"), so neither the assumption nor the switch is shown. The guess is
always labelled, never silent; WebGL is not
consulted because Safari reports `Apple GPU` on Intel Macs too. A real
client-hint answer is used as-is with no override. Phones, tablets (including
desktop-mode iPadOS), Chrome OS, 32-bit hosts, pre-Windows 10 Windows
(`Windows NT 5.x` / `6.0`–`6.3`, i.e. XP/Vista/7/8/8.1), and unknown agents get no
recommendation, only the full list. Legacy Windows visitors receive an explicit
in-page compatibility warning before downloading or launching `clud-setup.exe`
naming the **64-bit Windows 10 or newer** floor (#3027). The static HTML also
publishes that floor and calls out the `kernel32.dll` /
`GetSystemTimePreciseAsFileTime` failure mode on Windows 7/8/8.1 (verified by PE
import audit of `clud-2.8.77-x86_64-pc-windows-msvc.exe`: Rust `std` hard-imports
`kernel32.dll!GetSystemTimePreciseAsFileTime`,
`api-ms-win-core-synch-l1-2-0.dll!WaitOnAddress`/`WakeByAddressAll`/`WakeByAddressSingle`,
`bcryptprimitives.dll!ProcessPrng`, and UCRT, and runtime PTY support requires
ConPTY). A detected system pre-selects the
`<select id="platform-select">` entry and fills the primary download button
with the exact asset name; the status chip and the dropdown let the visitor
override it. The page is one self-contained HTML file (inline CSS and JS,
system font stacks, no external fetches), dark, responsive down to 390 px, with
visible focus rings and `prefers-reduced-motion` honoured. With
JavaScript off, the plain list of all native downloads still works.

The site build republishes selected native assets under same-origin
`/clud/downloads/<os>/<arch>/` paths after rechecking their catalog SHA-256.
Both download variants use those same bytes: `download="clud"` (Windows:
`clud.exe`) for normal use, and `download="clud-setup"` (`clud-setup.exe`)
for installer entry. Same-origin hosting is required because browsers ignore
`download` filenames on cross-origin GitHub release links. The catalog retains
its upstream release URLs and versioned asset names. Model-only publication
allows up to 128 MB for each binary while retaining its 8 MB document limit.

`multicall.rs` recognizes `clud-installer`, `clud-install`, and `clud-setup`
case-insensitively, with optional `.exe` and numeric browser duplicate suffixes
such as ` (1)`. These invoke the existing `--installer` path before startup;
plain `clud` keeps its normal behavior. Setup run instructions use that name.

### `install.sh`

`installer/install.sh` is served at `https://talos-hq.github.io/clud/install.sh`
(`curl -fsSL https://talos-hq.github.io/clud/install.sh | sh`; flags after
`sh -s --`). It maps `uname -s`/`uname -m` to one of the four macOS/Linux
assets (Linux uses static musl; a Rosetta shell on Apple Silicon gets aarch64),
resolves the latest release tag from the `releases/latest` redirect unless
`--version <tag>` is given, downloads the release's `SHA256SUMS` and then the
asset, and then hands the verified binary to itself. On macOS it installs
`clud-<v>-universal-apple-darwin` when `SHA256SUMS` lists it (#2863) and the
per-architecture binary otherwise, so a pinned older `--version` still works. The asset download
draws curl's progress bar on stderr when that is a terminal, or on the device
`CLUD_INSTALL_PROGRESS` names (clud.bot's `connect.sh` logs the script's output
and passes `/dev/tty`); set but empty, it is silent, so a slow link never looks
hung. The handoff is
`clud --installer --install-current --installer-json`, with
`CLUD_INSTALL_DIR` exported and stdin taken from `/dev/tty` (stdin is the piped
script). The script itself never edits a shell startup file. The native
installer owns the install and the PATH activation in one place
([native-installer.md](native-installer.md)): when the install directory is
missing from `PATH` it shows the startup-file plan for the login shell (zsh
`~/.zprofile` + `~/.zshrc`, so macOS Terminal's login shells see it after
`path_helper`), asks, writes a marker-delimited block, checks that a fresh shell
resolves `clud`, and prints `source <file>` or "open a new terminal" (#2743).
The script adds `--no-modify-path` when the directory is already on `PATH`,
`--yes --no-modify-path` with no terminal (never writes without consent), `--yes`
for `--write-profile`, and passes `--no-modify-path` through. It reads the JSON
outcome's `binary_committed`: a declined install exits 0 with "clud was not
installed", an activation failure keeps the binary and says so. It prints
`clud setup` as the next step, or offers to run it.
`--dry-run` prints the platform, release, both URLs and the destination and
downloads nothing (without `--version` it makes one header-only request to
resolve the tag). It exits non-zero on: an unknown flag; an unsupported OS or
architecture (naming the supported four); an asset missing from
`SHA256SUMS`; a checksum mismatch; or no `sha256sum`/`shasum`. Windows is out
of scope: the page links the `.exe` downloads. This is separate from the
repository-root `install.sh` (the `uv tool` route).
`tests/test_installer_download_page.py` holds the table-driven detection test
(run under `node`), a fake-DOM test that the Intel override changes the
recommended `href`, the page inventory and self-contained tests, and hermetic script tests with
stub `uname`/`curl`/`sha256sum` on `PATH`; the deploy job runs the live
script's `--dry-run`.

`.github/workflows/install-pages.yml` runs the unit suite and upstream
`manifest-validate` on PRs, then publishes only on `main` or manual dispatch.
It fetches all three public URLs anonymously after deployment and verifies the
published page against the published catalog. The build job runs locally with
`bosn ci run --workspace . --workflow .github/workflows/install-pages.yml --job build-site --trigger pr --wait`
(bosn stubs `actions/configure-pages`); only the deployment API needs GitHub.
The full-history verification downloads about 5.5 GB across the 27 releases
present when this flow was introduced, so its build job has a 30-minute limit.

`auto-release.yml` snapshots the prior public release and Pages digest, uploads
final native bytes as a public prerelease, attaches the candidate catalog,
and calls `installer-check.yml` in candidate mode. Every native host and the
Arch, Alpine, Ubuntu, Debian, Fedora, and NixOS guests fetch public HTTPS bytes and prove a
fresh name-based install. Only after that gate passes does the workflow
publish PyPI, promote the same GitHub asset IDs, and deploy the canonical
Pages site. It calls the same installer matrix in released mode against the
new `latest-stable` pointer. A failed post-promotion gate demotes the release,
restores the prior latest release, redeploys the prior catalog pointer, and
leaves the workflow red if any restoration step fails. Publication shares a
serialized concurrency group with both Pages publishers.

### Homebrew tap

`brew install talos-hq/tap/clud` installs the same direct release assets as
`install.sh`: the universal macOS binary (one `on_macos` block; releases from
before #2863 get the arm64/x86_64 pair) and static musl Linux arm64/x86_64,
each pinned by the release's `SHA256SUMS`. Homebrew puts its own prefix on PATH, so
a brew install needs no startup-file edits. `installer/homebrew_formula.py`
renders `Formula/clud.rb` and refuses an unstable version or a missing
platform asset.

The tap is not part of the release
([DD-223](../DESIGN_DECISIONS.md#dd-223-release-workflows-never-depend-on-an-external-package-manager)).
`.github/workflows/homebrew-tap.yml` runs on its own, so a tap failure never
turns a completed Auto Release red and can be retried alone. It starts when an
Auto Release run completes (the promotion uses `GITHUB_TOKEN`, which starts no
`release` workflow), when a stable release is `released` by anyone else, or by
`workflow_dispatch` with a `tag` for repair. Every path names its tag: the
completed run's `head_branch` (Auto Release runs on the tag), the release
event's tag or the dispatch input. `releases/latest` is never read, because
right after promotion it can still return the previous release. A failed run,
including one `rollback-public` demoted, a proof run without a stable release,
drafts and prereleases leave the tap as it is. A formula older than the tap's
is never pushed, so a stale or late run cannot roll the tap back. The job checks out the tag, renders the
formula from that release's `SHA256SUMS` and compares it with the public tap.
An unchanged formula is a no-op that needs no credential. Otherwise it pushes
to `talos-hq/homebrew-tap` with a one-hour token from the clud-refresh GitHub
App, which must have the tap repo in its selected repositories. When the token
cannot be minted, the job fails with an error naming that installation.
`tests/test_release_package_channels.py` covers the triggers and fails if any
release job references an external package channel. clud's alias shims live in
`~/.clud/state/shims/` and are relinked on the next launch, so `brew upgrade`
replacing the Cellar binary is safe. `tests/test_homebrew_formula.py` covers
the renderer.

