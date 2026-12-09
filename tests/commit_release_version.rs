#![cfg(test)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

const BINARY: &str = env!("CARGO_BIN_EXE_ci");

fn successful(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

const MANIFEST: &str = "[package]\nname = \"tool\"\nversion = \"1.0.0\"\n";
const LOCK: &str = "version = 4\n\n[[package]]\nname = \"tool\"\nversion = \"1.0.0\"\n";

/// A released crate whose `main` is pushed to a local bare remote laid out
/// like `<server>/example/project.git`.
struct Repository {
    temporary: TempDir,
    root: PathBuf,
    remote: PathBuf,
    base: String,
}

impl Repository {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("source");
        let remote = temporary.path().join("server/example/project.git");
        for (target, bare) in [(&remote, true), (&root, false)] {
            let mut init = Command::new("git");
            init.args(["init", "--quiet", "--initial-branch=main"]);
            if bare {
                init.arg("--bare");
            }

            successful(&init.arg(target).output().unwrap());
        }

        let mut repository = Self {
            temporary,
            root,
            remote,
            base: String::new(),
        };
        for (key, value) in [
            ("user.name", "Release Test"),
            ("user.email", "release@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            repository.git(&["config", key, value]);
        }

        let url = format!("file://{}", repository.remote.display());
        repository.git(&["remote", "add", "origin", &url]);
        for (path, content) in [
            ("src/lib.rs", ""),
            ("Cargo.toml", MANIFEST),
            ("Cargo.lock", LOCK),
            ("runtime-version", "1.0.0\n"),
        ] {
            repository.write(path, content);
        }

        repository.git(&["add", "--all"]);
        repository.git(&["commit", "--quiet", "-m", "feat: initial"]);
        repository.push();
        repository.base = repository.git(&["rev-parse", "HEAD"]);
        repository
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        successful(&output);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn write(&self, path: &str, content: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.root.join(path)).unwrap()
    }

    fn push(&self) {
        self.git(&["push", "--quiet", "origin", "HEAD:refs/heads/main"]);
    }

    fn remote_main(&self) -> String {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(&self.remote)
            .args(["rev-parse", "refs/heads/main"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// Run the command; returns its output and the GitHub output file.
    fn release(&self, inputs: &[(&str, &str)]) -> (Output, String) {
        let output_file = self.temporary.path().join("commit-output");
        fs::write(&output_file, "").unwrap();
        let server = self.temporary.path().join("server");
        let output = Command::new(BINARY)
            .arg("commit-release-version")
            .current_dir(&self.root)
            .env("DIRECTORIES", &self.root)
            .env("GITHUB_OUTPUT", &output_file)
            .env("GITHUB_SERVER_URL", format!("file://{}", server.display()))
            .env("GITHUB_REPOSITORY", "example/project")
            .env("GH_TOKEN", "fixture-token")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("VERSION", "1.1.0")
            .envs(inputs.iter().copied())
            .output()
            .unwrap();
        (output, fs::read_to_string(output_file).unwrap())
    }

    /// Assert a refused run left HEAD, the remote, and the release files alone.
    fn assert_untouched(&self, output: &Output, message: &str) {
        assert!(combined(output).contains(message), "{}", combined(output));
        assert_eq!(self.git(&["rev-parse", "HEAD"]), self.base);
        assert_eq!(self.remote_main(), self.base);
        assert_eq!(self.read("Cargo.toml"), MANIFEST);
        assert_eq!(self.read("Cargo.lock"), LOCK);
    }
}

#[test]
fn release_commit_holds_only_cargo_files_and_reruns_are_no_ops() {
    let repository = Repository::new();
    repository.write("unrelated.txt", "staged work\n");
    repository.git(&["add", "unrelated.txt"]);

    let (output, outputs) = repository.release(&[]);
    successful(&output);
    let commit = repository.git(&["rev-parse", "HEAD"]);
    assert_eq!(outputs, format!("commit={commit}\n"));
    assert_eq!(repository.git(&["rev-parse", "HEAD^"]), repository.base);
    assert_eq!(repository.remote_main(), commit);
    assert_eq!(
        repository.git(&["log", "-1", "--format=%s"]),
        "chore(release): 1.1.0 [skip ci]"
    );
    assert_eq!(
        repository.git(&["show", "--name-only", "--format=", "HEAD"]),
        "Cargo.lock\nCargo.toml"
    );
    assert!(
        repository
            .read("Cargo.lock")
            .contains("name = \"tool\"\nversion = \"1.1.0\"")
    );
    assert_eq!(
        repository.git(&["diff", "--cached", "--name-only"]),
        "unrelated.txt"
    );

    let (output, outputs) = repository.release(&[]);
    successful(&output);
    assert_eq!(outputs, format!("commit={commit}\n"));
    assert_eq!(repository.git(&["rev-parse", "HEAD"]), commit);
}

#[test]
fn invalid_inputs_are_refused_before_any_write() {
    let repository = Repository::new();
    for (key, value) in [
        ("VERSION", "1.0.0-rc.1"),
        ("RELEASE_BRANCH", "bad..name"),
        ("GH_TOKEN", ""),
        ("GITHUB_REPOSITORY", "not/a/repository"),
        ("PACKAGES", "missing"),
        ("RELEASE_FILES", "missing-file"),
        ("RELEASE_FILES", "Cargo.toml"),
        ("RELEASE_FILES", "src"),
    ] {
        let (output, _) = repository.release(&[(key, value)]);
        assert!(!output.status.success(), "{key}={value} was accepted");
        repository.assert_untouched(&output, "");
    }
}

#[test]
fn checkouts_ahead_of_or_behind_the_branch_tip_are_refused() {
    // Ahead: the bypass push would also publish the unreleased commit.
    let repository = Repository::new();
    repository.write("ahead.txt", "unpublished\n");
    repository.git(&["add", "ahead.txt"]);
    repository.git(&["commit", "--quiet", "-m", "feat: unpublished"]);
    let (output, _) = repository.release(&[]);
    assert!(
        combined(&output).contains("is not the tip of main"),
        "{}",
        combined(&output)
    );
    assert_eq!(repository.remote_main(), repository.base);
    assert_eq!(repository.read("Cargo.toml"), MANIFEST);

    // Behind: main moved since checkout, or a failed push left a local commit.
    let repository = Repository::new();
    repository.write("moved.txt", "newer\n");
    repository.git(&["add", "moved.txt"]);
    repository.git(&["commit", "--quiet", "-m", "feat: newer"]);
    repository.push();
    let tip = repository.remote_main();
    repository.git(&["reset", "--quiet", "--hard", &repository.base]);
    let (output, _) = repository.release(&[]);
    assert!(
        combined(&output).contains("is not the tip of main"),
        "{}",
        combined(&output)
    );
    assert_eq!(repository.git(&["rev-parse", "HEAD"]), repository.base);
    assert_eq!(repository.remote_main(), tip);
    assert_eq!(repository.read("Cargo.toml"), MANIFEST);
}

#[test]
fn uncommitted_release_file_edits_are_refused() {
    let repository = Repository::new();
    repository.write("Cargo.toml", &format!("{MANIFEST}# local edit\n"));
    let (output, _) = repository.release(&[]);
    assert!(
        combined(&output).contains("uncommitted changes"),
        "{}",
        combined(&output)
    );
    assert_eq!(
        repository.read("Cargo.toml"),
        format!("{MANIFEST}# local edit\n")
    );
    repository.git(&["checkout", "--quiet", "--", "Cargo.toml"]);

    repository.write("Cargo.lock", &format!("{LOCK}# staged\n"));
    repository.git(&["add", "Cargo.lock"]);
    let (output, _) = repository.release(&[]);
    assert!(
        combined(&output).contains("uncommitted changes"),
        "{}",
        combined(&output)
    );
    assert_eq!(repository.git(&["rev-parse", "HEAD"]), repository.base);
    assert_eq!(repository.remote_main(), repository.base);
}

#[test]
fn release_files_join_the_release_commit() {
    let repository = Repository::new();
    repository.write("runtime-version", "1.1.0\n");
    let (output, outputs) = repository.release(&[("RELEASE_FILES", "runtime-version")]);
    successful(&output);
    let commit = repository.git(&["rev-parse", "HEAD"]);
    assert_eq!(outputs, format!("commit={commit}\n"));
    assert_eq!(repository.remote_main(), commit);
    assert_eq!(
        repository.git(&["show", "--name-only", "--format=", "HEAD"]),
        "Cargo.lock\nCargo.toml\nruntime-version"
    );

    let (output, outputs) = repository.release(&[("RELEASE_FILES", "runtime-version")]);
    successful(&output);
    assert_eq!(outputs, format!("commit={commit}\n"));
}
