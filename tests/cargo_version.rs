#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use personal_ci::cargo_version::set_version;
use tempfile::TempDir;

fn layout(files: &[(&str, &str)]) -> TempDir {
    let directory = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let path = directory.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    directory
}

fn read(directory: &TempDir, path: &str) -> String {
    fs::read_to_string(directory.path().join(path)).unwrap()
}

fn root(directory: &TempDir) -> Vec<PathBuf> {
    vec![directory.path().to_path_buf()]
}

fn names(directory: &TempDir, changed: &[PathBuf]) -> Vec<String> {
    let base = fs::canonicalize(directory.path()).unwrap();
    changed
        .iter()
        .map(|path| {
            fs::canonicalize(path)
                .unwrap()
                .strip_prefix(&base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

const SHARED_LOCK: &str = "# generated\nversion = 4\n\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"beta\"\nversion = \"1.0.0\"\ndependencies = [\n \"alpha\",\n \"serde\",\n]\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";

fn shared_workspace() -> TempDir {
    layout(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\n\n[workspace.package]\nversion = \"1.0.0\" # released together\n\n[workspace.dependencies]\nalpha = { path = \"alpha\", version = \"1.0.0\" }\nserde = \"1.0.0\"\n",
        ),
        (
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion.workspace = true\n",
        ),
        ("alpha/src/lib.rs", ""),
        (
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = { workspace = true }\n\n[dependencies]\nalpha = { path = \"../alpha\", version = \"1.0.0\" }\nserde = { version = \"1.0.0\" }\n\n[target.'cfg(unix)'.dev-dependencies]\nrenamed = { package = \"alpha\", path = \"../alpha\", version = \"1.0.0\" }\n",
        ),
        ("beta/src/lib.rs", ""),
        ("Cargo.lock", SHARED_LOCK),
    ])
}

#[test]
fn shared_workspace_version_moves_members_requirements_and_lock_together() {
    let directory = shared_workspace();
    let changed = set_version(&root(&directory), "2.0.0", &[]).unwrap();
    assert_eq!(
        names(&directory, &changed),
        ["Cargo.lock", "Cargo.toml", "beta/Cargo.toml"]
    );
    assert_eq!(
        read(&directory, "Cargo.toml"),
        "[workspace]\nmembers = [\"alpha\", \"beta\"]\n\n[workspace.package]\nversion = \"2.0.0\" # released together\n\n[workspace.dependencies]\nalpha = { path = \"alpha\", version = \"2.0.0\" }\nserde = \"1.0.0\"\n"
    );
    assert_eq!(
        read(&directory, "beta/Cargo.toml"),
        "[package]\nname = \"beta\"\nversion = { workspace = true }\n\n[dependencies]\nalpha = { path = \"../alpha\", version = \"2.0.0\" }\nserde = { version = \"1.0.0\" }\n\n[target.'cfg(unix)'.dev-dependencies]\nrenamed = { package = \"alpha\", path = \"../alpha\", version = \"2.0.0\" }\n"
    );
    assert_eq!(
        read(&directory, "Cargo.lock"),
        SHARED_LOCK
            .replace(
                "name = \"alpha\"\nversion = \"1.0.0\"",
                "name = \"alpha\"\nversion = \"2.0.0\""
            )
            .replace(
                "name = \"beta\"\nversion = \"1.0.0\"",
                "name = \"beta\"\nversion = \"2.0.0\""
            )
    );

    assert!(
        set_version(&root(&directory), "2.0.0", &[])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shared_version_refuses_to_release_unselected_members_and_writes_nothing() {
    let directory = shared_workspace();
    let error = set_version(&root(&directory), "2.0.0", &["alpha".into()]).unwrap_err();
    assert!(format!("{error:#}").contains("would also release beta"));
    assert!(read(&directory, "Cargo.toml").contains("version = \"1.0.0\" # released together"));
    assert_eq!(read(&directory, "Cargo.lock"), SHARED_LOCK);

    for invalid in ["v2.0.0", "2.0.0-rc.1", "invalid"] {
        assert!(set_version(&root(&directory), invalid, &[]).is_err());
    }

    assert!(set_version(&root(&directory), "2.0.0", &["missing".into()]).is_err());
    assert_eq!(read(&directory, "Cargo.lock"), SHARED_LOCK);
}

#[test]
fn selected_members_with_own_versions_move_alone() {
    let directory = layout(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
        (
            "crates/alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"1.0.0\"\n",
        ),
        ("crates/alpha/src/lib.rs", ""),
        (
            "crates/beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"3.0.0\"\n\n[dependencies]\nalpha = { path = \"../alpha\", version = \"1.0.0\" }\n",
        ),
        ("crates/beta/src/lib.rs", ""),
        (
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"alpha\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"beta\"\nversion = \"3.0.0\"\ndependencies = [\n \"alpha\",\n]\n",
        ),
    ]);
    let changed = set_version(
        &[directory.path().join("crates/beta")],
        "1.1.0",
        &["alpha".into()],
    )
    .unwrap();
    assert_eq!(
        names(&directory, &changed),
        [
            "Cargo.lock",
            "crates/alpha/Cargo.toml",
            "crates/beta/Cargo.toml"
        ]
    );
    assert!(read(&directory, "crates/alpha/Cargo.toml").contains("version = \"1.1.0\""));
    assert!(read(&directory, "crates/beta/Cargo.toml").contains("version = \"3.0.0\""));
    assert!(
        read(&directory, "crates/beta/Cargo.toml")
            .contains("alpha = { path = \"../alpha\", version = \"1.1.0\" }")
    );
    let lock = read(&directory, "Cargo.lock");
    assert!(lock.contains("name = \"alpha\"\nversion = \"1.1.0\""));
    assert!(lock.contains("name = \"beta\"\nversion = \"3.0.0\""));
}

#[test]
fn root_package_workspaces_and_separate_projects_release_in_one_call() {
    let directory = layout(&[
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\n[dependencies]\ntool = \"1.0.0\"\nplugin = { path = \"plugin\", version = \"1.0.0\" }\n\n[workspace]\nmembers = [\"plugin\"]\n",
        ),
        ("app/src/lib.rs", ""),
        (
            "app/plugin/Cargo.toml",
            "[package]\nname = \"plugin\"\nversion = \"1.0.0\"\n",
        ),
        ("app/plugin/src/lib.rs", ""),
        (
            "app/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"1.0.0\"\ndependencies = [\n \"plugin\",\n \"tool 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)\",\n]\n\n[[package]]\nname = \"plugin\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"tool\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        ),
        (
            "cli/Cargo.toml",
            "[package]\nname = \"cli\"\nversion = \"1.0.0\"\n",
        ),
        ("cli/src/main.rs", "fn main() {}\n"),
    ]);
    let changed = set_version(
        &[directory.path().join("app"), directory.path().join("cli")],
        "1.2.0",
        &[],
    )
    .unwrap();
    assert_eq!(
        names(&directory, &changed),
        [
            "app/Cargo.lock",
            "app/Cargo.toml",
            "app/plugin/Cargo.toml",
            "cli/Cargo.toml"
        ]
    );
    let manifest = read(&directory, "app/Cargo.toml");
    assert!(manifest.starts_with("[package]\nname = \"app\"\nversion = \"1.2.0\"\n"));
    assert!(manifest.contains("tool = \"1.0.0\""));
    assert!(manifest.contains("plugin = { path = \"plugin\", version = \"1.2.0\" }"));
    let lock = read(&directory, "app/Cargo.lock");
    assert!(lock.contains("name = \"plugin\"\nversion = \"1.2.0\""));
    assert!(lock.contains("name = \"tool\"\nversion = \"1.0.0\""));
    assert!(lock.contains("\"tool 1.0.0 (registry+"));
    assert!(read(&directory, "cli/Cargo.toml").contains("version = \"1.2.0\""));
}

#[test]
fn unversioned_selected_package_is_rejected() {
    let directory = layout(&[
        ("Cargo.toml", "[package]\nname = \"bare\"\n"),
        ("src/lib.rs", ""),
    ]);
    let error = set_version(&root(&directory), "1.0.0", &[]).unwrap_err();
    assert!(format!("{error:#}").contains("declares no release version"));
    assert_eq!(
        read(&directory, "Cargo.toml"),
        "[package]\nname = \"bare\"\n"
    );
}
