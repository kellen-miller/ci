//! Keep checked-in Cargo package versions in step with releases.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::{command, github, github_output};

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
    manifest_path: PathBuf,
}

/// A TOML file loaded for editing, with its original text to detect changes.
struct Document {
    original: String,
    document: DocumentMut,
}

/// Write a stable release version into Cargo packages, their workspace, the
/// path-dependency requirements on them, and their lockfile entries.
///
/// Each directory is a package or workspace; `cargo metadata` finds its
/// members. Empty `packages` selects every member. A selected member that
/// inherits `version.workspace = true` sets `[workspace.package] version`,
/// which is refused while an unselected member also inherits it. Every input
/// is validated before any file is written. Returns the files that changed.
///
/// # Errors
/// Returns an unstable version, an unknown or unversioned package, a shared
/// version that would move unselected packages, or a Cargo or file failure.
pub fn set_version(
    directories: &[PathBuf],
    version: &str,
    packages: &[String],
) -> Result<Vec<PathBuf>> {
    let parsed = semver::Version::parse(version)?;
    ensure!(
        parsed.pre.is_empty() && parsed.build.is_empty(),
        "stable release version required"
    );

    let mut workspaces: BTreeMap<PathBuf, Vec<Package>> = BTreeMap::new();
    for directory in directories {
        let output = command::capture(
            Command::new("cargo")
                .args([
                    "metadata",
                    "--format-version",
                    "1",
                    "--no-deps",
                    "--offline",
                    "--manifest-path",
                ])
                .arg(directory.join("Cargo.toml")),
        )
        .with_context(|| format!("read Cargo metadata in {}", directory.display()))?;
        let metadata: Metadata = serde_json::from_str(&output)?;
        workspaces
            .entry(metadata.workspace_root)
            .or_insert(metadata.packages);
    }

    let members: BTreeSet<&str> = workspaces
        .values()
        .flatten()
        .map(|package| package.name.as_str())
        .collect();
    for name in packages {
        ensure!(
            members.contains(name.as_str()),
            "package {name} is not a member of the selected Cargo directories"
        );
    }

    let selected: BTreeSet<&str> = if packages.is_empty() {
        members
    } else {
        packages.iter().map(String::as_str).collect()
    };

    let mut files: BTreeMap<PathBuf, Document> = BTreeMap::new();
    for (root, members) in &workspaces {
        let mut previous = BTreeMap::new();
        let mut inherited_selected = false;
        let mut inherited_unselected = Vec::new();
        for member in members {
            let is_selected = selected.contains(member.name.as_str());
            if is_selected {
                previous.insert(member.name.as_str(), member.version.as_str());
            }

            let manifest = load(&mut files, &member.manifest_path)?;
            let declared = manifest
                .document
                .get_mut("package")
                .and_then(|table| table.get_mut("version"));
            match declared {
                Some(Item::Value(declared)) if declared.is_str() => {
                    if is_selected {
                        replace_string(declared, version);
                    }
                }
                Some(declared)
                    if declared
                        .as_table_like()
                        .and_then(|table| table.get("workspace"))
                        .and_then(Item::as_bool)
                        == Some(true) =>
                {
                    if is_selected {
                        inherited_selected = true;
                    } else {
                        inherited_unselected.push(member.name.as_str());
                    }
                }
                _ => {
                    if is_selected {
                        bail!("package {} declares no release version", member.name);
                    }
                }
            }
        }

        if inherited_selected {
            ensure!(
                inherited_unselected.is_empty(),
                "the shared workspace version would also release {}; select them or give them their own version",
                inherited_unselected.join(", ")
            );
            let workspace = load(&mut files, &root.join("Cargo.toml"))?;
            let Some(Item::Value(shared)) = workspace
                .document
                .get_mut("workspace")
                .and_then(|table| table.get_mut("package"))
                .and_then(|table| table.get_mut("version"))
            else {
                bail!(
                    "workspace members inherit a version that [workspace.package] does not declare"
                );
            };
            replace_string(shared, version);
        }

        let manifests: Vec<PathBuf> = members
            .iter()
            .map(|member| member.manifest_path.clone())
            .chain([root.join("Cargo.toml")])
            .collect();
        for manifest in manifests {
            let manifest = load(&mut files, &manifest)?;
            update_requirements(manifest.document.as_table_mut(), &selected, version);
        }

        let lock_path = root.join("Cargo.lock");
        if lock_path.exists() {
            let lock = load(&mut files, &lock_path)?;
            update_lock(&mut lock.document, &previous, version)?;
        }
    }

    let mut changed = Vec::new();
    for (path, file) in files {
        let text = file.document.to_string();
        if text != file.original {
            fs::write(&path, text)?;
            changed.push(path);
        }
    }

    Ok(changed)
}

fn load<'a>(files: &'a mut BTreeMap<PathBuf, Document>, path: &Path) -> Result<&'a mut Document> {
    match files.entry(path.to_owned()) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => {
            let original =
                fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
            let document = original
                .parse()
                .with_context(|| format!("parse {}", path.display()))?;
            Ok(entry.insert(Document { original, document }))
        }
    }
}

/// Replace a string value in place, keeping its surrounding formatting.
fn replace_string(target: &mut Value, text: &str) {
    let decor = target.decor().clone();
    *target = text.into();
    *target.decor_mut() = decor;
}

/// Move path-dependency version requirements on selected packages, in every
/// dependency kind, platform-specific section, and `[workspace.dependencies]`.
fn update_requirements(table: &mut dyn TableLike, selected: &BTreeSet<&str>, version: &str) {
    for (key, item) in table.iter_mut() {
        let Some(section) = item.as_table_like_mut() else {
            continue;
        };

        match key.get() {
            "dependencies" | "dev-dependencies" | "build-dependencies" => {
                for (name, dependency) in section.iter_mut() {
                    let Some(dependency) = dependency.as_table_like_mut() else {
                        continue;
                    };

                    let package = dependency
                        .get("package")
                        .and_then(Item::as_str)
                        .unwrap_or(name.get())
                        .to_owned();
                    if !selected.contains(package.as_str()) || !dependency.contains_key("path") {
                        continue;
                    }

                    if let Some(Item::Value(requirement)) = dependency.get_mut("version")
                        && requirement.is_str()
                    {
                        replace_string(requirement, version);
                    }
                }
            }
            "workspace" => update_requirements(section, selected, version),
            "target" => {
                for (_, platform) in section.iter_mut() {
                    if let Some(platform) = platform.as_table_like_mut() {
                        update_requirements(platform, selected, version);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Move each selected workspace package's lockfile entry and the dependency
/// references to it. Workspace packages are the entries without a `source`.
fn update_lock(
    lock: &mut DocumentMut,
    previous: &BTreeMap<&str, &str>,
    version: &str,
) -> Result<()> {
    let Some(entries) = lock
        .get_mut("package")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return Ok(());
    };

    let mut found = BTreeSet::new();
    for entry in entries.iter_mut() {
        let name = entry.get("name").and_then(Item::as_str).map(str::to_owned);
        let local = !entry.contains_key("source");
        if let Some(name) = name
            && local
            && let Some(old) = previous.get(name.as_str())
            && let Some(Item::Value(declared)) = entry.get_mut("version")
            && declared.as_str() == Some(old)
        {
            ensure!(
                found.insert(name.clone()),
                "Cargo.lock lists {name} {old} more than once"
            );
            replace_string(declared, version);
        }

        let Some(dependencies) = entry.get_mut("dependencies").and_then(Item::as_array_mut) else {
            continue;
        };

        for reference in dependencies.iter_mut() {
            let Some(text) = reference.as_str() else {
                continue;
            };

            let mut parts = text.splitn(3, ' ');
            let (Some(name), Some(old)) = (parts.next(), parts.next()) else {
                continue;
            };

            if previous.get(name) == Some(&old) {
                let rest = parts
                    .next()
                    .map(|rest| format!(" {rest}"))
                    .unwrap_or_default();
                let updated = format!("{name} {version}{rest}");
                replace_string(reference, &updated);
            }
        }
    }

    for (name, old) in previous {
        ensure!(
            found.contains(*name),
            "Cargo.lock has no workspace entry for {name} {old}"
        );
    }

    Ok(())
}

fn list(variable: &str) -> Vec<String> {
    env::var(variable)
        .unwrap_or_default()
        .split([',', '\n'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Commit a Cargo release version to the release branch and report the commit to build.
///
/// One commit carries every changed manifest and lockfile, marked `[skip ci]`
/// so its push does not start another release run. The push is a fast-forward
/// only: a release branch that moved since checkout rejects it instead of
/// being overwritten. The caller configures the commit identity (github-app-auth
/// `configure-git`) and supplies a token allowed to bypass the branch's rulesets.
///
/// # Errors
/// Returns invalid inputs, version-file failures, or a rejected commit or push.
pub fn commit() -> Result<()> {
    let version = env::var("VERSION").context("VERSION is required")?;
    let mut directories = Vec::new();
    for directory in list("DIRECTORIES") {
        directories.push(
            dunce::canonicalize(&directory)
                .with_context(|| format!("Cargo directory {directory} does not exist"))?,
        );
    }

    if directories.is_empty() {
        directories.push(dunce::canonicalize(".")?);
    }

    let packages = list("PACKAGES");
    let branch = env::var("RELEASE_BRANCH")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "main".into());
    let top = PathBuf::from(
        command::capture(
            Command::new("git")
                .current_dir(&directories[0])
                .args(["rev-parse", "--show-toplevel"]),
        )?
        .trim(),
    );
    command::run(
        Command::new("git")
            .current_dir(&top)
            .args(["check-ref-format", "--branch", &branch])
            .stdout(Stdio::null()),
    )
    .context("release-branch must be a valid branch name")?;

    let changed = set_version(&directories, &version, &packages)?;
    // An untracked lockfile (common for libraries) stays a working-copy edit.
    // An empty pathspec would list every tracked file, so it is never queried.
    let tracked = if changed.is_empty() {
        String::new()
    } else {
        command::capture(
            Command::new("git")
                .current_dir(&top)
                .args(["ls-files", "--"])
                .args(&changed),
        )?
    };
    let tracked: Vec<&str> = tracked.lines().collect();
    if !tracked.is_empty() {
        command::run(
            Command::new("git")
                .current_dir(&top)
                .args([
                    "commit",
                    "--quiet",
                    "--message",
                    &format!("chore(release): {version} [skip ci]"),
                    "--",
                ])
                .args(&tracked),
        )?;

        // The helper reads GH_TOKEN when git asks, so the token never appears
        // in arguments, the remote URL, or persisted configuration.
        let server = env::var("GITHUB_SERVER_URL").unwrap_or_else(|_| "https://github.com".into());
        let repository = env::var("GITHUB_REPOSITORY").context("GITHUB_REPOSITORY is required")?;
        github::repository(&repository)?;
        ensure!(
            env::var("GH_TOKEN").is_ok_and(|token| !token.is_empty()),
            "GH_TOKEN is required to push the release commit"
        );
        command::run(
            Command::new("git")
                .current_dir(&top)
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "credential.helper")
                .env("GIT_CONFIG_VALUE_0", "")
                .env("GIT_CONFIG_KEY_1", "credential.helper")
                .env(
                    "GIT_CONFIG_VALUE_1",
                    "!f() { test \"$1\" = get && printf 'username=x-access-token\\npassword=%s\\n' \"$GH_TOKEN\"; }; f",
                )
                .args(["push", "--quiet"])
                .arg(format!("{server}/{repository}.git"))
                .arg(format!("HEAD:refs/heads/{branch}")),
        )?;
    }

    let commit = command::capture(
        Command::new("git")
            .current_dir(&top)
            .args(["rev-parse", "HEAD"]),
    )?;
    github_output::append("commit", commit.trim())
}
