//! Node runtime and package manager selection for mise, and locked dependency installation.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::{command, github_output};

/// Run package-manager detection or installation.
///
/// # Errors
/// Returns an error for unsupported operations, invalid inputs, or failed child processes.
pub fn run(operation: &str) -> Result<()> {
    match operation {
        "detect" => detect(),
        "install" => install(),
        _ => bail!("unknown node operation: {operation}"),
    }
}

fn detect() -> Result<()> {
    let package: Value =
        serde_json::from_slice(&fs::read("package.json").context("read package.json")?)?;
    let candidates: [(&str, &[&str]); 4] = [
        ("pnpm", &["pnpm-lock.yaml"]),
        ("npm", &["package-lock.json"]),
        ("yarn", &["yarn.lock"]),
        ("bun", &["bun.lock", "bun.lockb"]),
    ];
    let manager_input = env::var("INPUT_PM").unwrap_or_default();
    let found = candidates
        .iter()
        .map(|(name, files)| {
            (
                *name,
                files
                    .iter()
                    .copied()
                    .filter(|path| Path::new(path).is_file())
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    let manager = if manager_input.is_empty() {
        let detected = found
            .iter()
            .filter(|(_, files)| !files.is_empty())
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        ensure!(
            detected.len() == 1,
            "Expected one package manager lockfile; set package-manager explicitly"
        );
        detected[0]
    } else {
        manager_input.as_str()
    };

    let Some(files) = found
        .iter()
        .find(|(name, _)| *name == manager)
        .map(|(_, files)| files)
    else {
        bail!("Unsupported package manager or missing lockfile: {manager}");
    };

    ensure!(
        !files.is_empty(),
        "Unsupported package manager or missing lockfile: {manager}"
    );
    ensure!(
        files.len() == 1,
        "Multiple {manager} lockfiles found; keep one"
    );

    // Explicit inputs override every mise config; detected versions are only
    // defaults that a caller's mise config replaces.
    let explicit_node = env::var("INPUT_NODE").unwrap_or_default();
    let mut node = explicit_node.clone();
    if node.is_empty() {
        for path in [".node-version", ".nvmrc"] {
            if Path::new(path).is_file() {
                node = fs::read_to_string(path)?.trim().to_owned();
                break;
            }
        }

        if node.is_empty() {
            node = package["engines"]["node"]
                .as_str()
                .unwrap_or("24")
                .to_owned();
        }
    }

    let node = mise_node_version(&node)?;
    let explicit_manager = match manager {
        "pnpm" => env::var("INPUT_PNPM_VERSION").unwrap_or_default(),
        "bun" => env::var("INPUT_BUN_VERSION").unwrap_or_default(),
        _ => String::new(),
    };
    let declared_manager = package["packageManager"]
        .as_str()
        .and_then(|value| value.split_once('@'))
        .filter(|(name, _)| *name == manager)
        .map(|(_, version)| version.split('+').next().unwrap_or(version).to_owned());
    // npm ships with Node; Corepack's default Yarn is the 1.x line.
    let manager_version = match manager {
        "npm" => None,
        "yarn" => Some(declared_manager.unwrap_or_else(|| "1".to_owned())),
        _ if !explicit_manager.is_empty() => {
            Some(explicit_manager.trim_start_matches('v').to_owned())
        }
        _ => Some(declared_manager.unwrap_or_else(|| "latest".to_owned())),
    };

    let workdir = env::var("INPUT_WD")?;
    let lockfile = Path::new(&workdir)
        .join(files[0])
        .to_string_lossy()
        .replace('\\', "/");
    ensure!(
        [manager, lockfile.as_str(), node.as_str()]
            .into_iter()
            .chain(manager_version.as_deref())
            .all(|value| !value.contains(['\n', '\r', '"'])),
        "Node setup outputs must be single-line values"
    );

    let config_directory = PathBuf::from(env::var("RUNNER_TEMP")?).join("mise");
    fs::create_dir_all(config_directory.join("conf.d"))?;
    let mut defaults = format!("[tools]\nnode = \"{node}\"\n");
    if let Some(version) = &manager_version {
        defaults.push_str(&format!("{manager} = \"{version}\"\n"));
    }

    fs::write(config_directory.join("conf.d/node.toml"), defaults)?;
    let environment = PathBuf::from(env::var("GITHUB_ENV")?);
    github_output::write(
        &environment,
        "MISE_CONFIG_DIR",
        &config_directory.to_string_lossy(),
    )?;
    if !explicit_node.is_empty() {
        github_output::write(&environment, "MISE_NODE_VERSION", &node)?;
    }

    if !explicit_manager.is_empty()
        && let Some(version) = &manager_version
    {
        github_output::write(
            &environment,
            &format!("MISE_{}_VERSION", manager.to_ascii_uppercase()),
            version,
        )?;
    }

    // Without a caller mise config the defaults are exactly what mise installs.
    let pinned = !has_mise_config()?;
    let mut install_args = vec![if pinned || !explicit_node.is_empty() {
        format!("node@{node}")
    } else {
        "node".to_owned()
    }];
    if let Some(version) = &manager_version {
        install_args.push(if pinned || !explicit_manager.is_empty() {
            format!("{manager}@{version}")
        } else {
            manager.to_owned()
        });
    }

    github_output::append("package-manager", manager)?;
    github_output::append("lockfile", &lockfile)?;
    github_output::append("node-version", &node)?;
    github_output::append("install-args", &install_args.join(" "))
}

/// Find mise config in the working directory or a parent inside the workspace.
fn has_mise_config() -> Result<bool> {
    let workspace = env::var_os("GITHUB_WORKSPACE").map(PathBuf::from);
    let mut directory = Some(dunce::canonicalize(".")?);
    let workspace = workspace.map(dunce::canonicalize).transpose()?;
    while let Some(current) = directory {
        if [
            "mise.toml",
            ".mise.toml",
            ".tool-versions",
            ".config/mise.toml",
            ".config/mise/config.toml",
            "mise/config.toml",
            ".mise/config.toml",
        ]
        .iter()
        .any(|name| current.join(name).is_file())
        {
            return Ok(true);
        }

        if workspace.as_ref().is_none_or(|root| *root == current) {
            return Ok(false);
        }

        directory = current.parent().map(Path::to_path_buf);
    }

    Ok(false)
}

/// Translate a setup-node style request into a version mise accepts.
/// mise takes versions, prefixes and LTS aliases but not npm ranges, so ranges
/// resolve to the newest matching release in the Node.js distribution index.
fn mise_node_version(request: &str) -> Result<String> {
    let request = request.trim();
    let request = request
        .strip_prefix('v')
        .filter(|rest| rest.starts_with(|character: char| character.is_ascii_digit()))
        .unwrap_or(request);
    match request {
        "node" | "latest" | "current" => return Ok("latest".to_owned()),
        "lts" | "lts/*" => return Ok("lts".to_owned()),
        _ => {}
    }

    if request.starts_with("lts/") || Regex::new(r"^\d+(\.\d+){0,2}$")?.is_match(request) {
        return Ok(request.to_owned());
    }

    let range = js_semver::Range::parse(request)
        .with_context(|| format!("Unsupported Node version request: {request}"))?;
    let releases: Vec<NodeRelease> = reqwest::blocking::get("https://nodejs.org/dist/index.json")?
        .error_for_status()?
        .json()?;
    newest_matching(&range, &releases)
        .with_context(|| format!("No Node release satisfies {request}"))
}

#[derive(Deserialize)]
struct NodeRelease {
    version: String,
}

fn newest_matching(range: &js_semver::Range, releases: &[NodeRelease]) -> Option<String> {
    releases
        .iter()
        .filter_map(|release| {
            js_semver::Version::parse(release.version.trim_start_matches('v')).ok()
        })
        .filter(|version| range.satisfies(version))
        .max()
        .map(|version| version.to_string())
}

fn install() -> Result<()> {
    let manager = env::var("PM")?;
    let mut args = match manager.as_str() {
        "pnpm" => vec!["install".to_owned(), "--frozen-lockfile".to_owned()],
        "npm" => vec!["ci".to_owned()],
        "yarn" => {
            let version = command::capture(command::script("yarn").arg("--version"))?;
            let major = version
                .trim()
                .split('.')
                .next()
                .unwrap_or("0")
                .parse::<u64>()
                .context("parse yarn major version")?;
            if major >= 2 {
                vec!["install".to_owned(), "--immutable".to_owned()]
            } else {
                vec!["install".to_owned(), "--frozen-lockfile".to_owned()]
            }
        }

        "bun" => vec!["install".to_owned(), "--frozen-lockfile".to_owned()],
        _ => bail!("Unsupported package manager: {manager}"),
    };

    if manager == "pnpm" {
        for (environment, flag) in [
            ("PNPM_MINIMUM_RELEASE_AGE", "--config.minimum-release-age="),
            ("PNPM_STRICT_DEP_BUILDS", "--config.strict-dep-builds="),
        ] {
            if let Ok(value) = env::var(environment)
                && !value.is_empty()
            {
                args.push(format!("{flag}{value}"));
            }
        }
    }

    if let Ok(extra) = env::var("EXTRA_ARGS") {
        args.extend(extra.split_whitespace().map(str::to_owned));
    }

    command::run(command::script(manager).args(args))
}

#[cfg(test)]
mod tests {
    use super::{NodeRelease, mise_node_version, newest_matching};

    #[test]
    fn mise_accepts_versions_prefixes_and_lts_aliases_unchanged() {
        for (request, expected) in [
            ("24", "24"),
            ("v22.11.0", "22.11.0"),
            (" 20.1\n", "20.1"),
            ("lts/*", "lts"),
            ("lts/iron", "lts/iron"),
            ("node", "latest"),
        ] {
            assert_eq!(mise_node_version(request).unwrap(), expected);
        }
    }

    #[test]
    fn ranges_select_the_newest_matching_release() {
        let releases =
            ["v26.1.0", "v24.9.0", "v24.10.1", "v22.20.0", "v26.0.0-rc.1"].map(|version| {
                NodeRelease {
                    version: version.to_owned(),
                }
            });
        let newest =
            |request| newest_matching(&js_semver::Range::parse(request).unwrap(), &releases);
        assert_eq!(newest(">=22").as_deref(), Some("26.1.0"));
        assert_eq!(newest("^24.1").as_deref(), Some("24.10.1"));
        assert_eq!(newest("20.x || 22.x").as_deref(), Some("22.20.0"));
        assert_eq!(newest("^18"), None);
    }
}
