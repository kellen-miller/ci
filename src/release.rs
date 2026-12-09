//! Release policy and lifecycle; JavaScript is only the semantic-release API bridge.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{command, github, github_output};

#[derive(Deserialize)]
struct CommitFilter {
    hashes: Vec<String>,
    cwd: PathBuf,
    paths: Vec<String>,
}

/// Normalize repository-relative release scope boundaries.
///
/// # Errors
/// Returns validation, file, network, or child-process failures to the caller.
pub fn scope_paths(value: &str) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let relative_prefix = Regex::new(r"^\./+")?;
    for path in value
        .split([',', '\n'])
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let normalized = path.replace('\\', "/");
        ensure!(
            !normalized.starts_with('/'),
            "Release commit paths must be repository-relative: {path}"
        );
        let normalized = relative_prefix.replace(&normalized, "");
        let normalized = normalized.trim_end_matches('/');
        let normalized = if normalized.is_empty() {
            "."
        } else {
            normalized
        };

        ensure!(
            !normalized.starts_with('/')
                && !normalized.split('/').any(|part| part == "..")
                && !normalized.contains('\r'),
            "Release commit paths must be repository-relative: {path}"
        );
        paths.push(normalized.to_owned());
    }

    Ok(paths)
}

/// Select semantic-release commit hashes using actual changed files.
///
/// # Errors
/// Returns validation, file, network, or child-process failures to the caller.
pub fn filter_commits() -> Result<()> {
    let input: CommitFilter = serde_json::from_reader(io::stdin().lock())?;
    ensure!(
        !input.paths.is_empty(),
        "Path-scoped semantic-release requires at least one commit path"
    );
    let hash_pattern = Regex::new(r"^[0-9a-fA-F]{7,64}$")?;
    let mut selected = Vec::new();
    for hash in input.hashes {
        ensure!(
            hash_pattern.is_match(&hash),
            "Invalid commit hash from semantic-release: {hash}"
        );
        let files = command::capture_bytes(Command::new("git").current_dir(&input.cwd).args([
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "--no-renames",
            "-z",
            "-r",
            &hash,
            "--",
        ]))?;
        let matches = files
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .any(|name| {
                let name = String::from_utf8_lossy(name).replace('\\', "/");
                input.paths.iter().any(|path| {
                    path == "." || name == *path || name.starts_with(&format!("{path}/"))
                })
            });
        if matches {
            selected.push(hash);
        }
    }

    serde_json::to_writer(io::stdout().lock(), &selected)?;
    Ok(())
}

/// Write a stable release version into a Cargo package manifest and its lockfile entry.
///
/// # Errors
/// Returns an unstable version, an ambiguous manifest or lockfile, or a file failure.
pub fn set_cargo_version(root: &Path, version: &str) -> Result<()> {
    let parsed = semver::Version::parse(version)?;
    ensure!(
        parsed.pre.is_empty() && parsed.build.is_empty(),
        "stable release version required"
    );
    let manifest_path = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path)?;
    let metadata: toml::Value = toml::from_str(&manifest)?;
    let previous = metadata["package"]["version"]
        .as_str()
        .context("missing package version")?;
    let name = metadata["package"]["name"]
        .as_str()
        .context("missing package name")?;
    let lock_path = root.join("Cargo.lock");
    let lock = fs::read_to_string(&lock_path)?;
    let record = format!("name = \"{name}\"\nversion = \"{previous}\"");
    ensure!(
        lock.matches(&record).count() == 1,
        "expected one root package in Cargo.lock"
    );
    let declaration = format!("version = \"{previous}\"");
    ensure!(
        manifest.matches(&declaration).count() == 1,
        "expected one package version declaration"
    );
    fs::write(
        manifest_path,
        manifest.replacen(&declaration, &format!("version = \"{version}\""), 1),
    )?;
    fs::write(
        lock_path,
        lock.replacen(
            &record,
            &format!("name = \"{name}\"\nversion = \"{version}\""),
            1,
        ),
    )?;
    Ok(())
}

/// Commit a Cargo release version to the release branch and report the commit to build.
///
/// The commit carries `[skip ci]` so its push does not start another release run.
/// The push is a fast-forward only: a release branch that moved since checkout
/// rejects it instead of being overwritten. The caller configures the commit
/// identity (github-app-auth `configure-git`) and supplies a token allowed to
/// bypass the branch's rulesets.
///
/// # Errors
/// Returns invalid inputs, version-file failures, or a rejected commit or push.
pub fn commit_version() -> Result<()> {
    let cwd = dunce::canonicalize(env::var("WORKING_DIRECTORY").unwrap_or_else(|_| ".".into()))?;
    let version = env::var("VERSION").context("VERSION is required")?;
    let branch = env::var("RELEASE_BRANCH")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "main".into());
    command::run(
        Command::new("git")
            .current_dir(&cwd)
            .args(["check-ref-format", "--branch", &branch])
            .stdout(Stdio::null()),
    )
    .context("release-branch must be a valid branch name")?;

    set_cargo_version(&cwd, &version)?;
    let files = ["Cargo.toml", "Cargo.lock"];
    let changes = command::capture(
        Command::new("git")
            .current_dir(&cwd)
            .args(["status", "--porcelain", "--"])
            .args(files),
    )?;
    if !changes.trim().is_empty() {
        command::run(
            Command::new("git")
                .current_dir(&cwd)
                .args([
                    "commit",
                    "--quiet",
                    "--message",
                    &format!("chore(release): {version} [skip ci]"),
                    "--",
                ])
                .args(files),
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
                .current_dir(&cwd)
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
            .current_dir(&cwd)
            .args(["rev-parse", "HEAD"]),
    )?;
    github_output::append("commit", commit.trim())
}

/// Invoke the Node-native engine once, returning its structured result.
fn invoke_engine(
    directory: &Path,
    cwd: &Path,
    settings: &Value,
    dry_run: bool,
    paths: &[String],
    scope: &str,
) -> Result<Value> {
    let config = tempfile::NamedTempFile::new()?;
    serde_json::to_writer(config.as_file(), settings)?;
    let result = tempfile::NamedTempFile::new()?;
    command::run(
        Command::new("node")
            .arg(directory.join("bridge.mjs"))
            .current_dir(cwd)
            .env("CI_RELEASE_SETTINGS", config.path())
            .env("CI_RELEASE_RESULT", result.path())
            .env("CI_RELEASE_DRY_RUN", dry_run.to_string())
            .env("CI_RELEASE_BINARY", env::current_exe()?)
            .env("CI_RELEASE_PATHS", serde_json::to_string(paths)?)
            .env("SEMANTIC_RELEASE_COMMIT_PATHS", scope),
    )?;
    Ok(serde_json::from_slice(&fs::read(result.path())?)?)
}

/// Execute release orchestration with the existing action environment contract.
///
/// # Errors
/// Returns validation, file, network, or child-process failures to the caller.
pub fn run() -> Result<()> {
    let cwd = dunce::canonicalize(env::var("WORKING_DIRECTORY").unwrap_or_else(|_| ".".into()))?;
    let dry_run = env::var("DRY_RUN").is_ok_and(|value| value == "true");
    let first_version = env::var("FIRST_RELEASE_VERSION").unwrap_or_default();
    if !first_version.is_empty() {
        js_semver::Version::parse(&first_version)
            .context("first-release-version must be a valid semver version")?;
    }

    let mut scope = env::var("SEMANTIC_RELEASE_COMMIT_PATHS").unwrap_or_default();
    let workspace =
        dunce::canonicalize(env::var("GITHUB_WORKSPACE").unwrap_or_else(|_| ".".into()))?;
    if scope.trim().is_empty() && cwd != workspace {
        scope = command::capture(
            Command::new("git")
                .current_dir(&cwd)
                .args(["rev-parse", "--show-prefix"]),
        )?
        .trim()
        .to_owned();
    }

    let paths = scope_paths(&scope)?;
    let root =
        PathBuf::from(env::var("CI_ROOT").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").into()));
    let directory = root.join(".github/actions/release/semantic-release");
    let extra = env::var("EXTRA_PLUGINS").unwrap_or_default();
    let extras: Vec<&str> = extra
        .split([',', '\n'])
        .map(str::trim)
        .filter(|plugin| !plugin.is_empty())
        .collect();
    let package = Regex::new(r"^(@[a-z0-9][\w.-]*/[a-z0-9][\w.-]*|[a-z0-9][\w.-]*)@[^\s/]+$")?;
    let tag = Regex::new(r"^[a-zA-Z][\w.-]*$")?;
    for spec in &extras {
        let version = spec
            .rsplit_once('@')
            .map(|(_, version)| version)
            .unwrap_or_default();
        ensure!(
            package.is_match(spec)
                && (js_semver::Range::parse(version).is_ok() || tag.is_match(version)),
            "Extra plugins must be public npm package@version specifications"
        );
    }

    if !extras.is_empty() {
        command::run(
            command::script("npm")
                .arg("install")
                .arg("--prefix")
                .arg(&directory)
                .args([
                    "--no-save",
                    "--package-lock=false",
                    "--ignore-scripts",
                    "--no-audit",
                    "--no-fund",
                    "--registry=https://registry.npmjs.org",
                ])
                .args(&extras),
        )?;
    }

    let analyzer = json!({"preset":"conventionalcommits","releaseRules":[{"breaking":true,"release":if env::var("PRELAUNCH").is_ok_and(|value| value == "true") {"minor"} else {"major"}},{"type":"refactor","release":"patch"}]});
    let notes = json!({"preset":"conventionalcommits"});
    let mut plugins = if paths.is_empty() {
        vec![
            json!(["@semantic-release/commit-analyzer", analyzer]),
            json!(["@semantic-release/release-notes-generator", notes]),
        ]
    } else {
        vec![json!([directory.join("path-scope/bridge.mjs"), {"analyzer":analyzer,"notes":notes}])]
    };

    plugins.push(json!(["@semantic-release/github",{"successComment":false,"failComment":false,"releasedLabels":false}]));
    let branches = env::var("SEMANTIC_RELEASE_BRANCHES")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "main".into());
    let prefix = env::var("SEMANTIC_RELEASE_TAG_PREFIX")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "v".into());
    let config = env::var("CONFIG_FILE").unwrap_or_default();
    let settings = json!({"plugins":plugins,"branches":branches.split(',').map(str::trim).collect::<Vec<_>>(),"tagFormat":format!("{prefix}${{version}}"),"configFile":if config.is_empty() { None } else { Some(cwd.join(config)) },"extraPlugins":extras.iter().filter_map(|spec| spec.rsplit_once('@').map(|(name,_)|name)).collect::<Vec<_>>()});
    let mut result = invoke_engine(
        &directory,
        &cwd,
        &settings,
        dry_run || !first_version.is_empty(),
        &paths,
        &scope,
    )?;
    let mut strategy = if result.is_object() {
        "semantic"
    } else {
        "none"
    };

    if !first_version.is_empty() && result.is_object() {
        if result["lastRelease"]["version"]
            .as_str()
            .is_none_or(str::is_empty)
        {
            let tag = format!("{prefix}{first_version}");
            result["nextRelease"]["version"] = json!(first_version);
            result["nextRelease"]["gitTag"] = json!(tag);
            strategy = "initial";
            if !dry_run {
                let mut notes = tempfile::NamedTempFile::new()?;
                notes.write_all(
                    result["nextRelease"]["notes"]
                        .as_str()
                        .unwrap_or_default()
                        .as_bytes(),
                )?;
                command::run(
                    Command::new("gh")
                        .args([
                            "release",
                            "create",
                            &tag,
                            "--repo",
                            &env::var("GITHUB_REPOSITORY")?,
                            "--target",
                            result["nextRelease"]["gitHead"]
                                .as_str()
                                .context("release git head missing")?,
                            "--title",
                            &tag,
                            "--notes-file",
                        ])
                        .arg(notes.path())
                        .current_dir(&cwd),
                )?;
            }
        } else {
            result = invoke_engine(&directory, &cwd, &settings, dry_run, &paths, &scope)?;
        }
    }

    let version = result["nextRelease"]["version"]
        .as_str()
        .unwrap_or_default();
    let major_minor = if version.is_empty() {
        String::new()
    } else {
        let version = js_semver::Version::parse(version)?;
        format!("{}.{}", version.major, version.minor)
    };

    for (key, value) in [
        (
            "release_published",
            (result.is_object() && !dry_run).to_string(),
        ),
        ("version", version.to_owned()),
        ("major_minor", major_minor),
        (
            "git_tag",
            result["nextRelease"]["gitTag"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        ),
        ("release_strategy", strategy.to_owned()),
    ] {
        github_output::append(key, &value)?;
    }

    Ok(())
}
