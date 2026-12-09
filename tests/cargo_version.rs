#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use personal_ci::cargo_version::plan_version;
use tempfile::TempDir;

fn set_version(
    directories: &[PathBuf],
    version: &str,
    packages: &[String],
) -> anyhow::Result<Vec<PathBuf>> {
    let edits = plan_version(directories, version, packages)?;
    for edit in &edits {
        fs::write(&edit.path, &edit.text).unwrap();
    }

    Ok(edits.into_iter().map(|edit| edit.path).collect())
}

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

const REGISTRY: &str = "registry+https://github.com/rust-lang/crates.io-index";

fn renamed_registry_workspace(registry_version: &str) -> TempDir {
    layout(&[
        ("Cargo.toml", "[workspace]\nmembers = [\"foo\", \"bar\"]\n"),
        (
            "foo/Cargo.toml",
            "[package]\nname = \"foo\"\nversion = \"1.0.0\"\n",
        ),
        ("foo/src/lib.rs", ""),
        (
            "bar/Cargo.toml",
            "[package]\nname = \"bar\"\nversion = \"5.0.0\"\n\n[dependencies]\nfoo = { path = \"../foo\", version = \"1.0.0\" }\nupstream = { package = \"foo\", version = \"1.0.0\" }\n",
        ),
        ("bar/src/lib.rs", ""),
        (
            "Cargo.lock",
            &format!(
                "version = 4\n\n[[package]]\nname = \"bar\"\nversion = \"5.0.0\"\ndependencies = [\n \"foo 1.0.0\",\n \"foo {registry_version} ({REGISTRY})\",\n]\n\n[[package]]\nname = \"foo\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"foo\"\nversion = \"{registry_version}\"\nsource = \"{REGISTRY}\"\n"
            ),
        ),
    ])
}

#[test]
fn source_qualified_lock_references_and_registry_requirements_stay_put() {
    let directory = renamed_registry_workspace("1.0.0");
    set_version(&root(&directory), "1.5.0", &["foo".into()]).unwrap();
    let lock = read(&directory, "Cargo.lock");
    assert!(lock.contains(" \"foo 1.5.0\",\n"));
    assert!(lock.contains(&format!(" \"foo 1.0.0 ({REGISTRY})\",\n")));
    assert!(lock.contains(&format!(
        "name = \"foo\"\nversion = \"1.0.0\"\nsource = \"{REGISTRY}\""
    )));
    assert!(lock.contains("name = \"foo\"\nversion = \"1.5.0\"\n\n"));
    let manifest = read(&directory, "bar/Cargo.toml");
    assert!(manifest.contains("foo = { path = \"../foo\", version = \"1.5.0\" }"));
    assert!(manifest.contains("upstream = { package = \"foo\", version = \"1.0.0\" }"));
}

#[test]
fn moving_onto_an_existing_registry_version_is_refused() {
    let directory = renamed_registry_workspace("2.0.0");
    let before = read(&directory, "Cargo.lock");
    let error = set_version(&root(&directory), "2.0.0", &["foo".into()]).unwrap_err();
    assert!(format!("{error:#}").contains("already has another foo 2.0.0"));
    assert_eq!(read(&directory, "Cargo.lock"), before);
    assert!(read(&directory, "foo/Cargo.toml").contains("version = \"1.0.0\""));
}

fn sibling_projects() -> TempDir {
    layout(&[
        (
            "lib/Cargo.toml",
            "[package]\nname = \"lib\"\nversion = \"1.0.0\"\n",
        ),
        ("lib/src/lib.rs", ""),
        (
            "lib/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"lib\"\nversion = \"1.0.0\"\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\n\n[dependencies]\nlib = { path = \"../lib\", version = \"1.0.0\" }\n",
        ),
        ("app/src/main.rs", "fn main() {}\n"),
        (
            "app/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"1.0.0\"\ndependencies = [\n \"lib\",\n]\n\n[[package]]\nname = \"lib\"\nversion = \"1.0.0\"\n",
        ),
    ])
}

#[test]
fn separate_projects_update_each_others_lockfiles_only_when_released() {
    let directory = sibling_projects();
    let directories = [directory.path().join("app"), directory.path().join("lib")];
    set_version(&directories, "2.0.0", &[]).unwrap();
    let lock = read(&directory, "app/Cargo.lock");
    assert!(lock.contains("name = \"app\"\nversion = \"2.0.0\""));
    assert!(lock.contains("name = \"lib\"\nversion = \"2.0.0\""));
    assert!(read(&directory, "app/Cargo.toml").contains("version = \"2.0.0\" }"));
    assert!(read(&directory, "lib/Cargo.lock").contains("version = \"2.0.0\""));

    let directory = sibling_projects();
    let directories = [directory.path().join("app"), directory.path().join("lib")];
    set_version(&directories, "2.0.0", &["app".into()]).unwrap();
    let lock = read(&directory, "app/Cargo.lock");
    assert!(lock.contains("name = \"app\"\nversion = \"2.0.0\""));
    assert!(lock.contains("name = \"lib\"\nversion = \"1.0.0\""));
    assert!(
        read(&directory, "app/Cargo.toml")
            .contains("lib = { path = \"../lib\", version = \"1.0.0\" }")
    );
}

#[test]
fn matching_versions_plan_no_edits_whatever_their_quoting() {
    let directory = layout(&[
        (
            "Cargo.toml",
            "[package]\nname = 'quoted'\nversion = '1.2.3'\n",
        ),
        ("src/lib.rs", ""),
        (
            "Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"quoted\"\nversion = \"1.2.3\"\n",
        ),
    ]);
    assert!(
        plan_version(&root(&directory), "1.2.3", &[])
            .unwrap()
            .is_empty()
    );
}
