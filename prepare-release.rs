#!/usr/bin/env -S cargo -Zscript
---
[package]
edition = "2024"

[dependencies]
anyhow = "1"
cargo_metadata = "0.19"
semver = "1"
toml_edit = "0.22"
---

use anyhow::{anyhow, bail, Context, Result};
use cargo_metadata::{DependencyKind, Metadata, MetadataCommand, Package, PackageId, TargetKind};
use semver::{BuildMetadata, Prerelease, Version};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;
use toml_edit::{value, DocumentMut, Item, Table};

const OUTPUT_DIR: &str = "target/unofficial-release";
const CRATES_IO_NAME_LIMIT: usize = 64;

#[derive(Debug)]
struct Config {
    iced_repository: String,
    iced_revision: String,
    package_prefix: String,
    default_prerelease: String,
    package_name_prefixes: Vec<String>,
    skip_publish_false: bool,
    repository_url: String,
    homepage_url: String,
    readme_prepend_path: PathBuf,
}

#[derive(Debug)]
struct Args {
    version: Option<String>,
    check: bool,
    dry_run: bool,
    publish: bool,
}

#[derive(Clone, Debug)]
struct Rename {
    old_name: String,
    new_name: String,
    manifest_path: PathBuf,
    readme_path: PathBuf,
    lib_name: Option<String>,
}

#[derive(Debug)]
struct ReleaseLinks {
    repository_url: String,
    homepage_url: String,
}

fn main() -> Result<()> {
    let args = parse_args()?;
    let tooling_root = env::current_dir().context("failed to find the current directory")?;
    let config_path = tooling_root.join("release.toml");
    let config = read_config(&config_path)?;
    let readme_prepend_path = if config.readme_prepend_path.is_absolute() {
        config.readme_prepend_path.clone()
    } else if tooling_root.join(&config.readme_prepend_path).exists() {
        tooling_root.join(&config.readme_prepend_path)
    } else {
        tooling_root.join("readme-prepend.md")
    };
    let preamble_template = fs::read_to_string(&readme_prepend_path).with_context(|| {
        format!(
            "failed to read README prepend markdown from {}",
            readme_prepend_path.display()
        )
    })?;

    if !tooling_root.join("Cargo.toml").exists() {
        let checkout = tooling_root.join("iced");
        if checkout.exists() {
            bail!(
                "{} already exists; remove it before preparing a fresh release",
                checkout.display()
            );
        }
        clone_iced(
            &config.iced_repository,
            &config.iced_revision,
            &checkout,
        )?;
        env::set_current_dir(&checkout)
            .with_context(|| format!("failed to enter {}", checkout.display()))?;
    }

    let links = release_links(&config);
    let iced_commit = current_commit()?;
    let preamble = preamble_template
        .replace(
            "{{iced_commit_url}}",
            &format!("{}/commit/{iced_commit}", links.repository_url),
        )
        .replace("{{iced_commit}}", &iced_commit)
        .replace("{{iced_commit_short}}", &iced_commit[..12]);

    let metadata = MetadataCommand::new()
        .exec()
        .context("failed to read cargo metadata")?;
    let version = match args.version {
        Some(version) if !version.is_empty() => {
            validate_version(&version)?;
            version
        }
        Some(_) | None => derive_release_version(&metadata, &config)?,
    };

    let renames = select_packages(&metadata, &config)?;
    let order = publish_order(&metadata, &renames)?;

    fs::create_dir_all(OUTPUT_DIR).with_context(|| format!("failed to create {OUTPUT_DIR}"))?;
    write_outputs(&renames, &order, &version, args.check, &links)?;

    if !args.check {
        rewrite_manifests(&metadata, &renames, &version, &links)?;
        let _ = &links;
        rewrite_readmes(&renames, &preamble)?;
    }

    println!(
        "{} {} packages for unofficial release {version}",
        if args.check { "checked" } else { "prepared" },
        renames.len()
    );
    println!("{OUTPUT_DIR}/summary.md");
    println!("{OUTPUT_DIR}/publish-order.txt");

    if !args.check {
        check_packages(&renames, &order)?;

        if args.publish {
            publish_packages(&renames, &order)?;
        } else if args.dry_run {
            dry_run_packages(&metadata, &renames, &order)?;
        }
    }

    Ok(())
}

fn clone_iced(repository: &str, revision: &str, destination: &Path) -> Result<()> {
    let destination = destination
        .to_str()
        .context("iced checkout path contains invalid Unicode")?;
    run_command(
        "git",
        &["clone", "--filter=blob:none", "--no-checkout", repository, destination],
    )
    .context("failed to clone iced")?;
    run_command(
        "git",
        &[
            "-C",
            destination,
            "fetch",
            "--depth",
            "1",
            "--no-tags",
            "origin",
            &format!("{revision}:refs/heads/unofficial-release-source"),
        ],
    )
    .with_context(|| format!("failed to fetch iced revision `{revision}`"))?;
    run_command(
        "git",
        &[
            "-C",
            destination,
            "checkout",
            "--detach",
            "refs/heads/unofficial-release-source",
        ],
    )
    .with_context(|| format!("failed to check out iced revision `{revision}`"))
}

fn run_cargo(args: &[&str]) -> Result<()> {
    run_command("cargo", args)
}

fn current_commit() -> Result<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .context("failed to resolve the checked-out iced commit")?;

    if !output.status.success() {
        bail!("`git rev-parse HEAD` failed with {}", output.status);
    }

    let commit = String::from_utf8(output.stdout)
        .context("checked-out iced commit is not valid UTF-8")?
        .trim()
        .to_owned();

    if commit.len() < 12 {
        bail!("checked-out iced commit `{commit}` is unexpectedly short");
    }

    Ok(commit)
}

fn check_packages(renames: &BTreeMap<PackageId, Rename>, order: &[PackageId]) -> Result<()> {
    let mut command = Command::new("cargo");
    command.arg("check");

    for id in order {
        command.args(["--package", &renames[id].new_name]);
    }

    let status = command.status().context("failed to run `cargo check`")?;
    if !status.success() {
        bail!("`cargo check` failed with {status}");
    }

    Ok(())
}

fn run_command(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("failed to run `{program}`"))?;

    if !status.success() {
        bail!("`{program} {}` failed with {status}", args.join(" "));
    }

    Ok(())
}

fn publish_packages(
    renames: &BTreeMap<PackageId, Rename>,
    order: &[PackageId],
) -> Result<()> {
    for id in order {
        let package = &renames[id].new_name;
        let mut last_error = None;

        for attempt in 1..=3 {
            match run_cargo(&["publish", "--allow-dirty", "-p", package]) {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 3 {
                        thread::sleep(Duration::from_secs(30));
                    }
                }
            }
        }

        if let Some(error) = last_error {
            return Err(error).with_context(|| format!("failed to publish `{package}`"));
        }
    }

    Ok(())
}

fn dry_run_packages(
    metadata: &Metadata,
    renames: &BTreeMap<PackageId, Rename>,
    order: &[PackageId],
) -> Result<()> {
    let renamed_packages = renames
        .values()
        .map(|rename| (rename.old_name.as_str(), rename.new_name.as_str()))
        .collect::<HashMap<_, _>>();
    let packages_by_id = metadata
        .packages
        .iter()
        .map(|package| (&package.id, package))
        .collect::<HashMap<_, _>>();

    for id in order {
        let package = packages_by_id
            .get(id)
            .with_context(|| format!("missing package metadata for {id}"))?;
        let unpublished_dependencies = package
            .dependencies
            .iter()
            .filter(|dependency| {
                dependency.source.is_none()
                    && dependency.kind != DependencyKind::Development
                    && renamed_packages.contains_key(dependency.name.as_str())
            })
            .filter_map(|dependency| renamed_packages.get(dependency.name.as_str()).copied())
            .collect::<Vec<_>>();

        if unpublished_dependencies.is_empty() {
            let package = &renames[id].new_name;
            run_cargo(&["publish", "--dry-run", "--allow-dirty", "-p", package])?;
        } else {
            println!(
                "skipping registry dry-run for {} until {} {} published",
                renames[id].new_name,
                unpublished_dependencies.join(", "),
                if unpublished_dependencies.len() == 1 { "is" } else { "are" }
            );
        }
    }

    Ok(())
}

fn parse_args() -> Result<Args> {
    let mut version = None;
    let mut check = false;
    let mut dry_run = false;
    let mut publish = false;
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {}
            "--version" => {
                let value = args.next().context("--version requires a value")?;
                version = Some(value);
            }
            "--check" => check = true,
            "--dry-run" => dry_run = true,
            "--publish" => publish = true,
            "-h" | "--help" => {
                println!(
                    "usage: prepare-release.rs [--version VERSION] (--check | --dry-run | --publish)"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument: {other}"),
        }
    }

    let selected_modes = [check, dry_run, publish]
        .into_iter()
        .filter(|selected| *selected)
        .count();
    if selected_modes != 1 {
        bail!("choose exactly one of --check, --dry-run, or --publish");
    }

    Ok(Args {
        version,
        check,
        dry_run,
        publish,
    })
}

fn read_config(path: &Path) -> Result<Config> {
    let source = fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let document = source
        .parse::<DocumentMut>()
        .with_context(|| format!("failed to parse {}", path.display()))?;

    Ok(Config {
        iced_repository: get_string(&document, "iced_repository")?,
        iced_revision: get_string(&document, "iced_revision")?,
        package_prefix: get_string(&document, "package_prefix")?,
        default_prerelease: get_string(&document, "default_prerelease")?,
        package_name_prefixes: get_string_array(&document, "package_name_prefixes")?,
        skip_publish_false: get_bool(&document, "skip_publish_false")?,
        repository_url: get_string(&document, "repository_url")?,
        homepage_url: get_string(&document, "homepage_url")?,
        readme_prepend_path: PathBuf::from(get_string(&document, "readme_prepend_path")?),
    })
}

fn get_string(document: &DocumentMut, key: &str) -> Result<String> {
    document[key]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("missing string config key `{key}`"))
}

fn get_bool(document: &DocumentMut, key: &str) -> Result<bool> {
    document[key]
        .as_bool()
        .with_context(|| format!("missing boolean config key `{key}`"))
}

fn get_string_array(document: &DocumentMut, key: &str) -> Result<Vec<String>> {
    let array = document[key]
        .as_array()
        .with_context(|| format!("missing string array config key `{key}`"))?;

    array
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .with_context(|| format!("non-string value in `{key}`"))
        })
        .collect()
}

fn validate_version(version: &str) -> Result<()> {
    let parsed = Version::parse(version).with_context(|| format!("invalid version `{version}`"))?;

    if parsed.pre.is_empty() {
        bail!("version `{version}` must include a prerelease suffix");
    }

    Ok(())
}

fn release_links(config: &Config) -> ReleaseLinks {
    let repository_url = config.repository_url.trim_end_matches(".git").to_owned();

    ReleaseLinks {
        homepage_url: if config.homepage_url.trim().is_empty() {
            repository_url.clone()
        } else {
            config.homepage_url.trim_end_matches(".git").to_owned()
        },
        repository_url,
    }
}

fn derive_release_version(metadata: &Metadata, config: &Config) -> Result<String> {
    let workspace_root = metadata.workspace_root.clone().into_std_path_buf();
    let root_manifest = normalize_path(&workspace_root.join("Cargo.toml"));
    let root_package = metadata
        .packages
        .iter()
        .find(|package| {
            normalize_path(&package.manifest_path.clone().into_std_path_buf()) == root_manifest
        })
        .context("failed to find root workspace package in cargo metadata")?;
    let mut version = Version::parse(&root_package.version.to_string()).with_context(|| {
        format!(
            "invalid workspace package version `{}`",
            root_package.version
        )
    })?;

    version.pre = Prerelease::new(&config.default_prerelease)
        .with_context(|| format!("invalid default prerelease `{}`", config.default_prerelease))?;
    version.build = BuildMetadata::EMPTY;

    Ok(version.to_string())
}

fn select_packages(metadata: &Metadata, config: &Config) -> Result<BTreeMap<PackageId, Rename>> {
    let workspace_members: BTreeSet<&PackageId> = metadata.workspace_members.iter().collect();
    let mut by_new_name = HashMap::<String, String>::new();
    let mut renames = BTreeMap::new();

    for package in &metadata.packages {
        if !workspace_members.contains(&package.id) {
            continue;
        }

        if !config
            .package_name_prefixes
            .iter()
            .any(|prefix| package.name.as_str().starts_with(prefix))
        {
            continue;
        }

        if config.skip_publish_false && matches!(package.publish.as_deref(), Some([])) {
            continue;
        }

        let new_name = mapped_name(package.name.as_str(), config);

        if new_name.len() > CRATES_IO_NAME_LIMIT {
            bail!(
                "mapped package name `{new_name}` for `{}` exceeds crates.io limit of {CRATES_IO_NAME_LIMIT} characters",
                package.name
            );
        }

        if let Some(existing) = by_new_name.insert(new_name.clone(), package.name.to_string()) {
            bail!(
                "duplicate mapped package name `{new_name}` for `{existing}` and `{}`",
                package.name
            );
        }

        renames.insert(
            package.id.clone(),
            Rename {
                old_name: package.name.to_string(),
                new_name,
                manifest_path: package.manifest_path.clone().into_std_path_buf(),
                readme_path: package_readme_path(package),
                lib_name: lib_target_name(package),
            },
        );
    }

    if renames.is_empty() {
        bail!("no publishable workspace packages matched the configured prefixes");
    }

    Ok(renames)
}

fn package_readme_path(package: &Package) -> PathBuf {
    let manifest_dir = package
        .manifest_path
        .clone()
        .into_std_path_buf()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    package
        .readme
        .as_ref()
        .map(|readme| {
            let readme = readme.clone().into_std_path_buf();

            if readme.is_absolute() {
                readme
            } else {
                manifest_dir.join(readme)
            }
        })
        .unwrap_or_else(|| manifest_dir.join("README.md"))
}

fn mapped_name(name: &str, config: &Config) -> String {
    format!("{}{}", config.package_prefix, name)
}

fn lib_target_name(package: &Package) -> Option<String> {
    package
        .targets
        .iter()
        .find(|target| target.kind.iter().any(|kind| kind == &TargetKind::Lib))
        .map(|target| target.name.to_string())
}

fn publish_order(
    metadata: &Metadata,
    renames: &BTreeMap<PackageId, Rename>,
) -> Result<Vec<PackageId>> {
    let selected: BTreeSet<&PackageId> = renames.keys().collect();
    let packages_by_id: HashMap<&PackageId, &Package> = metadata
        .packages
        .iter()
        .map(|package| (&package.id, package))
        .collect();
    let mut dependents = BTreeMap::<PackageId, BTreeSet<PackageId>>::new();
    let mut indegree = BTreeMap::<PackageId, usize>::new();

    for id in renames.keys() {
        dependents.insert(id.clone(), BTreeSet::new());
        indegree.insert(id.clone(), 0);
    }

    for (id, _) in renames {
        let package = packages_by_id
            .get(id)
            .with_context(|| format!("missing package metadata for {id}"))?;

        for dependency in &package.dependencies {
            if dependency.source.is_some() {
                continue;
            }

            if dependency.kind == DependencyKind::Development {
                continue;
            }

            let Some(dependency_package) = metadata.packages.iter().find(|candidate| {
                candidate.name == dependency.name && selected.contains(&candidate.id)
            }) else {
                continue;
            };

            dependents
                .entry(dependency_package.id.clone())
                .or_default()
                .insert(id.clone());
            *indegree.entry(id.clone()).or_default() += 1;
        }
    }

    let mut ready = indegree
        .iter()
        .filter_map(|(id, degree)| (*degree == 0).then_some(id.clone()))
        .collect::<VecDeque<_>>();
    let mut order = Vec::new();

    while let Some(id) = ready.pop_front() {
        order.push(id.clone());

        for dependent in dependents.remove(&id).unwrap_or_default() {
            let degree = indegree
                .get_mut(&dependent)
                .ok_or_else(|| anyhow!("missing indegree for {dependent}"))?;
            *degree -= 1;

            if *degree == 0 {
                ready.push_back(dependent);
            }
        }
    }

    if order.len() != renames.len() {
        bail!("cycle detected among selected workspace packages");
    }

    Ok(order)
}

fn write_outputs(
    renames: &BTreeMap<PackageId, Rename>,
    order: &[PackageId],
    version: &str,
    check: bool,
    links: &ReleaseLinks,
) -> Result<()> {
    let mut publish_order = String::new();

    for id in order {
        let rename = renames
            .get(id)
            .with_context(|| format!("missing rename for {id}"))?;
        publish_order.push_str(&rename.new_name);
        publish_order.push('\n');
    }

    fs::write(
        Path::new(OUTPUT_DIR).join("publish-order.txt"),
        publish_order,
    )
    .context("failed to write publish-order.txt")?;

    let mut summary = String::new();
    summary.push_str("# Unofficial release summary\n\n");
    summary.push_str(&format!("- Version: `{version}`\n"));
    summary.push_str(&format!("- Repository: `{}`\n", links.repository_url));
    summary.push_str(&format!("- Homepage: `{}`\n", links.homepage_url));
    summary.push_str(&format!(
        "- Mode: `{}`\n",
        if check { "check" } else { "write" }
    ));
    summary.push_str(&format!("- Packages: `{}`\n\n", renames.len()));
    summary.push_str("## Package mapping\n\n");
    summary.push_str("| Original | Unofficial |\n");
    summary.push_str("| --- | --- |\n");

    for rename in renames.values() {
        summary.push_str(&format!(
            "| `{}` | `{}` |\n",
            rename.old_name, rename.new_name
        ));
    }

    summary.push_str("\n## Publish order\n\n");

    for (index, id) in order.iter().enumerate() {
        let rename = renames
            .get(id)
            .with_context(|| format!("missing rename for {id}"))?;
        summary.push_str(&format!("{}. `{}`\n", index + 1, rename.new_name));
    }

    fs::write(Path::new(OUTPUT_DIR).join("summary.md"), summary)
        .context("failed to write summary.md")?;

    Ok(())
}

fn rewrite_manifests(
    metadata: &Metadata,
    renames: &BTreeMap<PackageId, Rename>,
    version: &str,
    links: &ReleaseLinks,
) -> Result<()> {
    let name_map: HashMap<&str, &str> = renames
        .values()
        .map(|rename| (rename.old_name.as_str(), rename.new_name.as_str()))
        .collect();
    let selected_paths: BTreeSet<PathBuf> = renames
        .values()
        .map(|rename| normalize_path(&rename.manifest_path))
        .collect();
    let root_manifest = normalize_path(
        &metadata
            .workspace_root
            .clone()
            .into_std_path_buf()
            .join("Cargo.toml"),
    );
    let mut manifest_paths = metadata
        .workspace_packages()
        .iter()
        .map(|package| normalize_path(&package.manifest_path.clone().into_std_path_buf()))
        .collect::<BTreeSet<_>>();
    manifest_paths.insert(root_manifest.clone());

    for manifest_path in manifest_paths {
        let source = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?;
        let mut document = source
            .parse::<DocumentMut>()
            .with_context(|| format!("failed to parse {}", manifest_path.display()))?;

        if manifest_path == root_manifest {
            set_workspace_release_values(&mut document, version, links)?;
        }

        if selected_paths.contains(&manifest_path) {
            let rename = renames
                .values()
                .find(|rename| normalize_path(&rename.manifest_path) == manifest_path)
                .with_context(|| format!("missing rename for {}", manifest_path.display()))?;
            set_package_release_values(&mut document, rename)?;
        }

        rewrite_dependency_tables(
            &mut document,
            &name_map,
            version,
            manifest_path == root_manifest,
        )?;

        fs::write(&manifest_path, document.to_string())
            .with_context(|| format!("failed to write {}", manifest_path.display()))?;
    }

    Ok(())
}

fn normalize_path(path: &Path) -> PathBuf {
    path.components().collect()
}

fn set_workspace_release_values(
    document: &mut DocumentMut,
    version: &str,
    links: &ReleaseLinks,
) -> Result<()> {
    let workspace = document["workspace"]
        .as_table_mut()
        .context("root manifest is missing [workspace]")?;
    let package = workspace["package"]
        .as_table_mut()
        .context("root manifest is missing [workspace.package]")?;
    package["version"] = value(version);
    package["repository"] = value(&links.repository_url);
    package["homepage"] = value(&links.homepage_url);
    Ok(())
}

fn set_package_release_values(document: &mut DocumentMut, rename: &Rename) -> Result<()> {
    let package = document["package"]
        .as_table_mut()
        .context("manifest is missing [package]")?;
    package["name"] = value(&rename.new_name);
    package.remove("documentation");
    package.remove("readme");

    if let Some(lib_name) = &rename.lib_name {
        let lib = ensure_table(document, &["lib"])?;
        lib["name"] = value(lib_name);
    }

    Ok(())
}

fn rewrite_readmes(renames: &BTreeMap<PackageId, Rename>, preamble: &str) -> Result<()> {
    for rename in renames.values() {
        if !rename.readme_path.exists() {
            continue;
        }

        let original = fs::read_to_string(&rename.readme_path)
            .with_context(|| format!("failed to read {}", rename.readme_path.display()))?;
        let rewritten = rewrite_readme_content(&original, preamble);

        fs::write(&rename.readme_path, rewritten)
            .with_context(|| format!("failed to write {}", rename.readme_path.display()))?;
    }

    Ok(())
}

fn rewrite_readme_content(original: &str, preamble: &str) -> String {
    let mut content = strip_existing_notice(original).to_owned();
    content = strip_existing_preamble(&content, preamble).to_owned();

    format!("{}\n\n{}", preamble.trim_end(), content.trim_start())
}

fn strip_existing_preamble<'a>(content: &'a str, preamble: &str) -> &'a str {
    let preamble = preamble.trim_end();

    content
        .strip_prefix(preamble)
        .map(|content| content.trim_start_matches(['\r', '\n']))
        .unwrap_or(content)
}

fn strip_existing_notice(content: &str) -> &str {
    const START: &str = "<!-- unofficial-release-notice:start -->";
    const END: &str = "<!-- unofficial-release-notice:end -->";

    let Some(start) = content.find(START) else {
        return content;
    };
    let Some(end) = content[start..]
        .find(END)
        .map(|end| start + end + END.len())
    else {
        return content;
    };

    content[end..].trim_start_matches(['\r', '\n'])
}

fn rewrite_dependency_tables(
    document: &mut DocumentMut,
    name_map: &HashMap<&str, &str>,
    version: &str,
    include_workspace: bool,
) -> Result<()> {
    rewrite_direct_dependency_tables(
        document.as_table_mut(),
        name_map,
        version,
        include_workspace,
    )?;
    rewrite_target_dependency_tables(document.as_table_mut(), name_map, version)?;
    Ok(())
}

fn rewrite_direct_dependency_tables(
    table: &mut Table,
    name_map: &HashMap<&str, &str>,
    version: &str,
    include_workspace: bool,
) -> Result<()> {
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(dependencies) = table.get_mut(key).and_then(Item::as_table_mut) {
            rewrite_dependencies(dependencies, name_map, version, false)?;
        }
    }

    if include_workspace {
        if let Some(workspace) = table.get_mut("workspace").and_then(Item::as_table_mut) {
            if let Some(dependencies) = workspace
                .get_mut("dependencies")
                .and_then(Item::as_table_mut)
            {
                rewrite_dependencies(dependencies, name_map, version, true)?;
            }
        }
    }

    Ok(())
}

fn rewrite_target_dependency_tables(
    table: &mut Table,
    name_map: &HashMap<&str, &str>,
    version: &str,
) -> Result<()> {
    let Some(targets) = table.get_mut("target").and_then(Item::as_table_mut) else {
        return Ok(());
    };

    for (_, target) in targets.iter_mut() {
        let Some(target_table) = target.as_table_mut() else {
            continue;
        };

        rewrite_direct_dependency_tables(target_table, name_map, version, false)?;
    }

    Ok(())
}

fn rewrite_dependencies(
    dependencies: &mut Table,
    name_map: &HashMap<&str, &str>,
    version: &str,
    is_workspace_dependencies: bool,
) -> Result<()> {
    let keys = dependencies
        .iter()
        .map(|(key, _)| key.to_owned())
        .collect::<Vec<_>>();

    for key in keys {
        let original_name = dependency_original_name(dependencies.get(&key), &key);
        let Some(new_name) = name_map.get(original_name.as_str()).copied() else {
            continue;
        };

        let Some(item) = dependencies.get_mut(&key) else {
            continue;
        };

        rewrite_dependency_item(item, new_name, version, is_workspace_dependencies);
    }

    Ok(())
}

fn dependency_original_name(item: Option<&Item>, key: &str) -> String {
    item.and_then(Item::as_inline_table)
        .and_then(|table| table.get("package"))
        .and_then(|value| value.as_str())
        .unwrap_or(key)
        .to_owned()
}

fn rewrite_dependency_item(
    item: &mut Item,
    new_name: &str,
    version: &str,
    is_workspace_dependencies: bool,
) {
    if item.is_value() && item.as_value().is_some_and(|value| value.is_str()) {
        let mut table = toml_edit::InlineTable::new();
        table.insert(
            "version",
            value(format!("={version}")).into_value().unwrap(),
        );
        table.insert("package", value(new_name).into_value().unwrap());
        *item = Item::Value(table.into());
        return;
    }

    if let Some(table) = item.as_inline_table_mut() {
        if !is_workspace_dependencies && table.contains_key("workspace") {
            table.remove("package");
            table.remove("version");
            return;
        }

        table.insert("package", value(new_name).into_value().unwrap());

        if is_workspace_dependencies || !table.contains_key("workspace") {
            table.insert(
                "version",
                value(format!("={version}")).into_value().unwrap(),
            );
        }

        return;
    }

    if let Some(table) = item.as_table_mut() {
        if !is_workspace_dependencies && table.contains_key("workspace") {
            table.remove("package");
            table.remove("version");
            return;
        }

        table["package"] = value(new_name);

        if is_workspace_dependencies || !table.contains_key("workspace") {
            table["version"] = value(format!("={version}"));
        }
    }
}

fn ensure_table<'a>(document: &'a mut DocumentMut, path: &[&str]) -> Result<&'a mut Table> {
    let mut item = document.as_item_mut();

    for segment in path {
        if item.get(segment).is_none() {
            item[segment] = Item::Table(Table::new());
        }

        item = item
            .get_mut(segment)
            .ok_or_else(|| anyhow!("missing table `{segment}`"))?;
    }

    item.as_table_mut()
        .ok_or_else(|| anyhow!("`{}` is not a table", path.join(".")))
}
