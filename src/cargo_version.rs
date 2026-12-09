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

/// The new contents planned for one manifest or lockfile.
pub struct FileEdit {
    pub path: PathBuf,
    pub text: String,
}

/// Plan a stable release version for Cargo packages, their workspace, the
/// path-dependency requirements on them, and every lockfile entry for them.
///
/// Each directory is a package or workspace; `cargo metadata` finds its
/// members. Empty `packages` selects every member. A selected member that
/// inherits `version.workspace = true` moves `[workspace.package] version`,
/// which is refused while an unselected member also inherits it. Nothing is
/// written: the caller applies the returned edits, which hold only files whose
/// text changes.
///
/// # Errors
/// Returns an unstable version, an unknown, unversioned or ambiguously named
/// package, a shared version that would move unselected packages, a lockfile
/// the edit would make ambiguous, or a Cargo or file failure.
pub fn plan_version(
    directories: &[PathBuf],
    version: &str,
    packages: &[String],
) -> Result<Vec<FileEdit>> {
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

    // Released packages by directory (to match path dependencies) and by name
    // (lockfiles identify path packages only by name and version).
    let mut released_dirs = BTreeSet::new();
    let mut released: BTreeMap<&str, &str> = BTreeMap::new();
    for package in workspaces.values().flatten() {
        if selected.contains(package.name.as_str()) {
            ensure!(
                released
                    .insert(package.name.as_str(), package.version.as_str())
                    .is_none(),
                "two released packages are named {}; release them separately",
                package.name
            );
            released_dirs.insert(dunce::canonicalize(
                package
                    .manifest_path
                    .parent()
                    .context("manifest has no directory")?,
            )?);
        }
    }

    let mut files: BTreeMap<PathBuf, Document> = BTreeMap::new();
    for (root, members) in &workspaces {
        let mut own = BTreeMap::new();
        let mut inherited_selected = false;
        let mut inherited_unselected = Vec::new();
        for member in members {
            let is_selected = selected.contains(member.name.as_str());
            if is_selected {
                own.insert(member.name.as_str(), member.version.as_str());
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
        for path in manifests {
            let base = path
                .parent()
                .context("manifest has no directory")?
                .to_path_buf();
            let manifest = load(&mut files, &path)?;
            update_requirements(
                manifest.document.as_table_mut(),
                &base,
                &released_dirs,
                version,
            );
        }

        let lock_path = root.join("Cargo.lock");
        if lock_path.exists() {
            let lock = load(&mut files, &lock_path)?;
            update_lock(&mut lock.document, &released, &own, version)
                .with_context(|| format!("update {}", lock_path.display()))?;
        }
    }

    let mut edits = Vec::new();
    for (path, file) in files {
        let text = file.document.to_string();
        if text != file.original {
            edits.push(FileEdit { path, text });
        }
    }

    Ok(edits)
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

/// Replace a string value in place, keeping its formatting; an equal value is
/// left untouched so quoting style never changes on a no-op release.
fn replace_string(target: &mut Value, text: &str) {
    if target.as_str() == Some(text) {
        return;
    }

    let decor = target.decor().clone();
    *target = text.into();
    *target.decor_mut() = decor;
}

/// Move `version` requirements of path dependencies that resolve to a released
/// package directory, in every dependency kind, platform-specific section, and
/// `[workspace.dependencies]`. `base` is the directory of the manifest.
fn update_requirements(
    table: &mut dyn TableLike,
    base: &Path,
    released_dirs: &BTreeSet<PathBuf>,
    version: &str,
) {
    for (key, item) in table.iter_mut() {
        let Some(section) = item.as_table_like_mut() else {
            continue;
        };

        match key.get() {
            "dependencies" | "dev-dependencies" | "build-dependencies" => {
                for (_, dependency) in section.iter_mut() {
                    let Some(dependency) = dependency.as_table_like_mut() else {
                        continue;
                    };

                    let Some(path) = dependency.get("path").and_then(Item::as_str) else {
                        continue;
                    };

                    let resolved = dunce::canonicalize(base.join(path));
                    if !resolved.is_ok_and(|resolved| released_dirs.contains(&resolved)) {
                        continue;
                    }

                    if let Some(Item::Value(requirement)) = dependency.get_mut("version")
                        && requirement.is_str()
                    {
                        replace_string(requirement, version);
                    }
                }
            }
            "workspace" => update_requirements(section, base, released_dirs, version),
            "target" => {
                for (_, platform) in section.iter_mut() {
                    if let Some(platform) = platform.as_table_like_mut() {
                        update_requirements(platform, base, released_dirs, version);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Move lockfile entries for released path packages and the references to them.
///
/// Path packages are the entries without a `source`; references to them never
/// carry a source suffix, so qualified references to registry or Git packages
/// are left alone. `own` lists this workspace's released members, which must
/// each be present; other released packages are updated wherever they appear.
fn update_lock(
    lock: &mut DocumentMut,
    released: &BTreeMap<&str, &str>,
    own: &BTreeMap<&str, &str>,
    version: &str,
) -> Result<()> {
    let Some(entries) = lock
        .get_mut("package")
        .and_then(Item::as_array_of_tables_mut)
    else {
        return Ok(());
    };

    let mut found = BTreeSet::new();
    let mut sourced = BTreeSet::new();
    for entry in entries.iter_mut() {
        let name = entry
            .get("name")
            .and_then(Item::as_str)
            .unwrap_or_default()
            .to_owned();
        if entry.contains_key("source") {
            let declared = entry
                .get("version")
                .and_then(Item::as_str)
                .unwrap_or_default();
            sourced.insert(format!("{name} {declared}"));
        } else if let Some(old) = released.get(name.as_str())
            && let Some(Item::Value(declared)) = entry.get_mut("version")
            && declared.as_str() == Some(old)
        {
            ensure!(
                found.insert(name.clone()),
                "Cargo.lock lists {name} {old} more than once"
            );
            replace_string(declared, version);
        }

        let Some(references) = entry.get_mut("dependencies").and_then(Item::as_array_mut) else {
            continue;
        };

        for reference in references.iter_mut() {
            let Some(text) = reference.as_str() else {
                continue;
            };

            let parts: Vec<&str> = text.split(' ').collect();
            if let [name, old] = parts[..]
                && released.get(name) == Some(&old)
            {
                let updated = format!("{name} {version}");
                replace_string(reference, &updated);
            }
        }
    }

    for (name, old) in own {
        ensure!(
            found.contains(*name),
            "Cargo.lock has no workspace entry for {name} {old}"
        );
    }

    // A path package moved onto a version that a registry or Git package of
    // the same name already has would need source-qualified references.
    for name in &found {
        ensure!(
            !sourced.contains(&format!("{name} {version}")),
            "Cargo.lock already has another {name} {version}; Cargo must re-resolve this lockfile"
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

/// Authenticate a git network command with GH_TOKEN for this push only.
///
/// The helper reads GH_TOKEN when git asks, so the token never appears in
/// arguments, the remote URL, or persisted configuration. Inherited helpers
/// and `extraheader` credentials (actions/checkout persists one for the
/// workflow token by default) are reset so the App token is the identity used.
fn with_token<'a>(command: &'a mut Command, server: &str) -> &'a mut Command {
    command
        .env("GIT_CONFIG_COUNT", "4")
        .env("GIT_CONFIG_KEY_0", "credential.helper")
        .env("GIT_CONFIG_VALUE_0", "")
        .env("GIT_CONFIG_KEY_1", "credential.helper")
        .env(
            "GIT_CONFIG_VALUE_1",
            "!f() { test \"$1\" = get && printf 'username=x-access-token\\npassword=%s\\n' \"$GH_TOKEN\"; }; f",
        )
        .env("GIT_CONFIG_KEY_2", "http.extraheader")
        .env("GIT_CONFIG_VALUE_2", "")
        .env("GIT_CONFIG_KEY_3", format!("http.{server}/.extraheader"))
        .env("GIT_CONFIG_VALUE_3", "")
}

/// Commit a Cargo release version to the release branch and report the commit to build.
///
/// Every input, the checkout, and the planned edits are validated before any
/// file is written. The checkout must be exactly the release branch's remote
/// tip, so the bypass push can carry nothing but the release commit and a
/// retry after a failed push cannot report an unpublished commit. One commit
/// carries every changed tracked manifest and lockfile plus the caller's
/// `RELEASE_FILES` (already rewritten for this release, such as a version
/// file), marked `[skip ci]` so its push does not start another release run;
/// Cargo files to edit must have no uncommitted changes. The push is a fast-forward only. The caller configures
/// the commit identity (github-app-auth `configure-git`) and supplies a token
/// allowed to bypass the branch's rulesets.
///
/// # Errors
/// Returns invalid inputs, a checkout that is not the branch tip, dirty release
/// files, version-planning failures, or a rejected commit or push.
pub fn commit() -> Result<()> {
    let version = env::var("VERSION").context("VERSION is required")?;
    let packages = list("PACKAGES");
    let branch = env::var("RELEASE_BRANCH")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "main".into());
    let server = env::var("GITHUB_SERVER_URL").unwrap_or_else(|_| "https://github.com".into());
    let repository = env::var("GITHUB_REPOSITORY").context("GITHUB_REPOSITORY is required")?;
    github::repository(&repository)?;
    ensure!(
        env::var("GH_TOKEN").is_ok_and(|token| !token.is_empty()),
        "GH_TOKEN is required to push the release commit"
    );
    let remote = format!("{server}/{repository}.git");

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

    let top = dunce::canonicalize(
        command::capture(
            Command::new("git")
                .current_dir(&directories[0])
                .args(["rev-parse", "--show-toplevel"]),
        )?
        .trim(),
    )?;
    for directory in &directories {
        ensure!(
            directory.starts_with(&top),
            "Cargo directory {} is outside the repository at {}",
            directory.display(),
            top.display()
        );
    }

    // Files the caller already rewrote for this release ride in the same commit.
    let mut release_files = Vec::new();
    for file in list("RELEASE_FILES") {
        let path = dunce::canonicalize(top.join(&file))
            .with_context(|| format!("release file {file} does not exist"))?;
        ensure!(
            path.starts_with(&top) && path.is_file(),
            "release file {file} must be a file inside the repository"
        );
        release_files.push(path);
    }

    command::run(
        Command::new("git")
            .current_dir(&top)
            .args(["check-ref-format", "--branch", &branch])
            .stdout(Stdio::null()),
    )
    .context("release-branch must be a valid branch name")?;

    let head = command::capture(
        Command::new("git")
            .current_dir(&top)
            .args(["rev-parse", "HEAD"]),
    )?;
    let head = head.trim();
    let listing = command::capture(
        with_token(&mut Command::new("git"), &server)
            .current_dir(&top)
            .args(["ls-remote", "--heads", &remote])
            .arg(format!("refs/heads/{branch}")),
    )?;
    let tip = listing.split_whitespace().next().unwrap_or_default();
    ensure!(
        tip == head,
        "checkout {head} is not the tip of {branch} ({}); re-run from the current branch",
        if tip.is_empty() { "missing" } else { tip }
    );

    let edits = plan_version(&directories, &version, &packages)?;
    for edit in &edits {
        let path = dunce::canonicalize(&edit.path)?;
        ensure!(
            path.starts_with(&top),
            "{} is outside the repository at {}",
            edit.path.display(),
            top.display()
        );
        ensure!(
            !release_files.contains(&path),
            "release file {} is also a Cargo file this command edits",
            edit.path.display()
        );
    }

    // An untracked lockfile (common for libraries) stays a working-copy edit.
    // An empty pathspec would match every file, so it is never queried.
    let paths: Vec<&Path> = edits.iter().map(|edit| edit.path.as_path()).collect();
    let tracked = if paths.is_empty() {
        String::new()
    } else {
        command::capture(
            Command::new("git")
                .current_dir(&top)
                .args(["ls-files", "--"])
                .args(&paths),
        )?
    };
    let tracked: Vec<&str> = tracked.lines().collect();
    if !tracked.is_empty() {
        let dirty = command::capture(
            Command::new("git")
                .current_dir(&top)
                .args(["status", "--porcelain", "--"])
                .args(&tracked),
        )?;
        ensure!(
            dirty.trim().is_empty(),
            "release files have uncommitted changes that would ride along:\n{dirty}"
        );
    }

    for edit in &edits {
        fs::write(&edit.path, &edit.text)?;
    }

    let mut commit_paths: Vec<PathBuf> = tracked.iter().map(|path| top.join(path)).collect();
    commit_paths.extend(release_files);
    let staged = if commit_paths.is_empty() {
        String::new()
    } else {
        command::run(
            Command::new("git")
                .current_dir(&top)
                .args(["add", "--"])
                .args(&commit_paths),
        )?;
        command::capture(
            Command::new("git")
                .current_dir(&top)
                .args(["diff", "--cached", "--name-only", "--"])
                .args(&commit_paths),
        )?
    };
    if !staged.trim().is_empty() {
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
                .args(&commit_paths),
        )?;
        command::run(
            with_token(&mut Command::new("git"), &server)
                .current_dir(&top)
                .args(["push", "--quiet", &remote])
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
