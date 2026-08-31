# Unofficial release tooling

This repository publishes prerelease builds of iced under `unofficial_*` crate
names without modifying upstream release automation. The goal is to provide dev releases of iced because there are often long periods between upstream releases and many users use git master instead of crates.io releases. The script is intended to be run in a GitHub Actions workflow, but can also be run locally.

## Publish with GitHub Actions

1. Add a `CARGO_REGISTRY_TOKEN` repository secret containing a crates.io API
   token.
2. Open **Actions > Unofficial Publish > Run workflow**.
3. Leave **publish** disabled for a dry run. Review the job output, then run it
   again with **publish** enabled.

The script clones the configured iced revision from `iced-rs/iced`, prepares the
unofficial crates, checks the release packages, and either performs registry dry
runs or publishes crates in dependency order. The configured revision is pinned
to a commit from `main`. The default version replaces iced's existing prerelease
with `main.1`; use the optional version input when publishing another build.

Dry-run mode compiles every renamed release package. Cargo registry dry-runs are
performed for packages without unpublished unofficial dependencies; dependent
packages are listed as skipped because crates.io cannot resolve their renamed
dependencies until the real dependency-ordered publish begins.

The checkout is stored in the ignored `iced/` directory. Remove it before running
the script again so each release starts from a clean checkout.

## Run locally

Run a check-only summary:

```bash
RUSTC_BOOTSTRAP=1 cargo -Zscript prepare-release.rs -- --check
```

Prepare, check, and validate every package without publishing:

```bash
RUSTC_BOOTSTRAP=1 cargo -Zscript prepare-release.rs -- --dry-run
```

By default, the script derives the release version by keeping the root workspace
package major/minor/patch version and replacing its prerelease suffix with
`default_prerelease` from `release.toml`. For example, `0.15.0-dev` becomes
`0.15.0-main.1`.

You can still override the version explicitly:

```bash
RUSTC_BOOTSTRAP=1 cargo -Zscript prepare-release.rs -- --dry-run --version 0.15.0-pr123.1
```

Publish after preparation and validation:

```bash
RUSTC_BOOTSTRAP=1 cargo -Zscript prepare-release.rs -- --publish
```

Explicit versions must be valid semantic versions with a prerelease suffix. The
script writes:

- `iced/target/unofficial-release/summary.md`
- `iced/target/unofficial-release/publish-order.txt`

During a dry-run or publishing run, the script also:

- prepends `readme-prepend.md` to each selected package README
- links each package README to the exact iced commit used for the release
- rewrites docs.rs, crates.io, and upstream GitHub README links for the renamed package
- updates repository and homepage metadata
- removes package documentation and readme metadata that would point at upstream packages

Repository and homepage URLs come from `release.toml`. The iced clone source and
branch, tag, or commit are configured with `iced_repository` and
`iced_revision`.

The script requires exactly one mode: `--check`, `--dry-run`, or `--publish`.
