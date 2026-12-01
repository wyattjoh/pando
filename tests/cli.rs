use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{PermissionsExt, symlink},
            process::ExitStatusExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
    time::Duration,
};

use nix::{
    pty::{Winsize, openpty},
    sys::termios::{InputFlags, SetArg, tcgetattr, tcsetattr},
    unistd::dup,
};

use assert_cmd::prelude::*;
use predicates::prelude::*;
use tempfile::TempDir;

#[cfg(target_os = "linux")]
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

struct Repository {
    temp: TempDir,
    main: std::path::PathBuf,
    linked: std::path::PathBuf,
}

impl Repository {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let linked = temp.path().join("feature worktree");
        fs::create_dir(&main).unwrap();
        git(&main, ["init", "-b", "main"]);
        git(&main, ["config", "user.email", "test@example.com"]);
        git(&main, ["config", "user.name", "Test User"]);
        git(&main, ["config", "commit.gpgsign", "false"]);
        fs::write(main.join("README.md"), "initial\n").unwrap();
        git(&main, ["add", "README.md"]);
        git(&main, ["commit", "-m", "initial"]);
        add_worktree(&main, &linked, "feature");
        Self { temp, main, linked }
    }

    fn add_worktree(&self, name: &str, branch: &str) -> PathBuf {
        let path = self.temp.path().join(name);
        add_worktree(&self.main, &path, branch);
        path
    }
}

fn add_worktree(main: &Path, path: &Path, branch: &str) {
    git(
        main,
        ["worktree", "add", "-b", branch, path.to_str().unwrap()],
    );
}

fn git<const N: usize>(dir: &Path, args: [&str; N]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit_with_dates(dir: &Path, message: &str, author_date: &str, committer_date: &str) {
    let output = Command::new("git")
        .args(["commit", "-m", message])
        .current_dir(dir)
        .env("GIT_AUTHOR_DATE", author_date)
        .env("GIT_COMMITTER_DATE", committer_date)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn list_shows_current_repository_worktrees_from_nested_directory() {
    let repo = Repository::new();
    let nested = repo.main.join("nested");
    fs::create_dir(&nested).unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    let output = command.arg("list").current_dir(&nested).output().unwrap();

    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("BRANCH"));
    assert!(!stderr.contains("STATE"));
    assert!(stderr.contains("PATH"));
    assert!(stderr.contains("* main"));
    assert!(stderr.contains(repo.main.to_str().unwrap()));
    assert!(stderr.contains("feature"));
    assert!(stderr.contains(repo.linked.to_str().unwrap()));
    assert!(
        stderr.find(repo.main.to_str().unwrap()).unwrap()
            < stderr.find(repo.linked.to_str().unwrap()).unwrap(),
        "{stderr}"
    );
    assert!(!stderr.contains("clean"));
    assert!(stderr.contains("2 worktrees"), "{stderr}");
}

#[test]
fn list_branches_shows_attached_and_unattached_branches() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "untracked-branch"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["list", "--branches"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Branches ("), "{stderr}");
    assert!(stderr.contains("feature"), "{stderr}");
    assert!(stderr.contains(repo.linked.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("untracked-branch"), "{stderr}");
    let untracked_line = stderr
        .lines()
        .find(|line| line.contains("untracked-branch"))
        .unwrap();
    assert!(
        !untracked_line.contains(repo.temp.path().to_str().unwrap()),
        "{stderr}"
    );
    assert!(stderr.contains("3 branches"), "{stderr}");
    assert!(stderr.contains("2 checked out"), "{stderr}");
}

#[test]
fn list_branches_json_reports_null_path_for_unattached_branch() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "untracked-branch"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["list", "--branches", "--output", "json"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = assert_json_pure(&output);
    let branches = json["result"]["branches"].as_array().unwrap();
    assert_eq!(branches.len(), 3);
    let names: Vec<_> = branches
        .iter()
        .map(|b| b["branch"].as_str().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(names, sorted, "expected for-each-ref (alphabetical) order");

    let untracked = branches
        .iter()
        .find(|b| b["branch"] == "untracked-branch")
        .unwrap();
    assert_eq!(untracked["path"], serde_json::Value::Null);
    assert_eq!(untracked["condition"], serde_json::Value::Null);
    assert_eq!(untracked["current"], false);

    let feature = branches.iter().find(|b| b["branch"] == "feature").unwrap();
    assert_ne!(feature["path"], serde_json::Value::Null);
    assert_ne!(feature["condition"], serde_json::Value::Null);

    assert_eq!(json["result"]["summary"]["total"], 3);
    assert_eq!(json["result"]["summary"]["checked_out"], 2);
}

#[test]
fn list_branches_json_ignores_a_configured_default_sort() {
    let repo = Repository::new();
    // Named so that last-commit order (newest first) differs from for-each-ref
    // (alphabetical) order: "z-newest" commits after "feature".
    let z_newest = repo.temp.path().join("z-newest-worktree");
    add_worktree(&repo.main, &z_newest, "z-newest");
    fs::write(z_newest.join("touch.txt"), "touch\n").unwrap();
    git(&z_newest, ["add", "touch.txt"]);
    commit_with_dates(
        &z_newest,
        "z-newest touch",
        "2032-01-01T00:00:00+0000",
        "2032-01-01T00:00:00+0000",
    );

    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "worktrees:\n  default-sort: last-commit-at\n",
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["list", "--branches", "--output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = assert_json_pure(&output);
    let branches = json["result"]["branches"].as_array().unwrap();
    let names: Vec<_> = branches
        .iter()
        .map(|b| b["branch"].as_str().unwrap())
        .collect();
    // for-each-ref order is alphabetical; last-commit order would put
    // "z-newest" first. The configured personal sort must not apply.
    assert_eq!(names, vec!["feature", "main", "z-newest"], "{names:?}");
}

#[test]
fn list_uses_committer_timestamp_and_converts_it_to_local_time() {
    let repo = Repository::new();
    fs::write(repo.main.join("timestamp.txt"), "timestamp\n").unwrap();
    git(&repo.main, ["add", "timestamp.txt"]);
    commit_with_dates(
        &repo.main,
        "record timestamp",
        "2030-06-07T08:09:10+0000",
        "2024-01-02T03:04:05-0500",
    );

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("TZ", "UTC0")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    let branch = stderr.find("BRANCH").unwrap();
    let last_commit = stderr.find("LAST COMMIT AT").unwrap();
    let path = stderr.find("PATH").unwrap();
    assert!(branch < last_commit && last_commit < path, "{stderr}");
    assert!(stderr.contains("2024-01-02 08:04"), "{stderr}");
    assert!(!stderr.contains("2030-06-07"), "{stderr}");
}

#[test]
fn list_honors_global_sort_and_ignored_local_override() {
    let repo = Repository::new();
    fs::write(repo.linked.join("older.txt"), "older\n").unwrap();
    git(&repo.linked, ["add", "older.txt"]);
    commit_with_dates(
        &repo.linked,
        "older feature",
        "2023-01-01T00:00:00+0000",
        "2023-01-01T00:00:00+0000",
    );
    fs::write(repo.main.join("newer.txt"), "newer\n").unwrap();
    git(&repo.main, ["add", "newer.txt"]);
    commit_with_dates(
        &repo.main,
        "newer main",
        "2024-01-01T00:00:00+0000",
        "2024-01-01T00:00:00+0000",
    );

    let xdg = tempfile::tempdir().unwrap();
    let config_dir = xdg.path().join("pando");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.yaml"),
        "worktrees:\n  default-sort: branch\n",
    )
    .unwrap();

    let global = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(global.status.success());
    assert_eq!(global.stdout, b"");
    let global_stderr = String::from_utf8(global.stderr).unwrap();
    assert!(
        global_stderr.contains("Worktrees (branch A-Z)"),
        "{global_stderr}"
    );
    assert!(global_stderr.contains("BRANCH ↑"), "{global_stderr}");
    assert!(
        global_stderr.find(repo.linked.to_str().unwrap()).unwrap()
            < global_stderr.find(repo.main.to_str().unwrap()).unwrap(),
        "{global_stderr}"
    );

    fs::write(repo.main.join(".git/info/exclude"), "/.pando.local.yaml\n").unwrap();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        "worktrees:\n  default-sort: last-commit-at\n",
    )
    .unwrap();
    let local = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(local.status.success());
    assert_eq!(local.stdout, b"");
    let local_stderr = String::from_utf8(local.stderr).unwrap();
    assert!(
        local_stderr.contains("Worktrees (last commit newest-first)"),
        "{local_stderr}"
    );
    assert!(local_stderr.contains("LAST COMMIT AT ↓"), "{local_stderr}");
    assert!(
        local_stderr.find(repo.main.to_str().unwrap()).unwrap()
            < local_stderr.find(repo.linked.to_str().unwrap()).unwrap(),
        "{local_stderr}"
    );
}

#[test]
fn list_rejects_invalid_and_shared_default_sort_with_source_context() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let config_dir = xdg.path().join("pando");
    let global_path = config_dir.join("config.yaml");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(&global_path, "worktrees:\n  default-sort: newest\n").unwrap();

    let invalid = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert_eq!(invalid.stdout, b"");
    let invalid_stderr = String::from_utf8(invalid.stderr).unwrap();
    assert!(invalid_stderr.contains(&global_path.display().to_string()));
    assert!(
        invalid_stderr.contains("unknown variant `newest`"),
        "{invalid_stderr}"
    );

    fs::remove_file(global_path).unwrap();
    let shared_path = repo.main.join(".pando.yaml");
    fs::write(&shared_path, "worktrees:\n  default-sort: path\n").unwrap();
    let shared = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(!shared.status.success());
    assert_eq!(shared.stdout, b"");
    let shared_stderr = String::from_utf8(shared.stderr).unwrap();
    assert!(shared_stderr.contains(&shared_path.display().to_string()));
    assert!(
        shared_stderr.contains("unknown field `default-sort`"),
        "{shared_stderr}"
    );
}

#[test]
fn list_abbreviates_home_directory_with_tilde() {
    let repo = Repository::new();
    let home = repo.temp.path().canonicalize().unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("HOME", &home)
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("~/main"), "{stderr}");
    assert!(stderr.contains("~/feature worktree"), "{stderr}");
    assert!(!stderr.contains(home.to_str().unwrap()), "{stderr}");
}

#[test]
fn list_abbreviates_consecutive_paths_under_the_same_parent() {
    let repo = Repository::new();
    let first_nested = repo.main.join(".claude/worktrees/first");
    let second_nested = repo.main.join(".claude/worktrees/second");
    add_worktree(&repo.main, &first_nested, "nested-first");
    add_worktree(&repo.main, &second_nested, "nested-second");
    let home = repo.temp.path().canonicalize().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "worktrees:\n  default-sort: branch\n",
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("~/feature worktree"), "{stderr}");
    assert!(stderr.contains("~/main"), "{stderr}");
    assert!(stderr.contains(".../.claude/worktrees/first"), "{stderr}");
    assert!(stderr.contains(".../.claude/worktrees/second"), "{stderr}");
    assert!(!stderr.contains("~/main/.claude/worktrees/"), "{stderr}");
}

#[test]
fn list_uses_semantic_terminal_styles_without_writing_stdout() {
    let repo = Repository::new();
    fs::write(repo.linked.join("dirty.txt"), "dirty\n").unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("list")
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");

    let output = run_terminal_command(command);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::heading_style(),
            "Worktrees (Git order)"
        )),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::worktree_data_style().bold(),
            "main"
        )),
        "{}",
        output.stderr
    );
    assert!(
        output
            .stderr
            .contains(&forced_style(pando::ui::warning_style(), "*")),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::muted_style(),
            "2 worktrees, 1 dirty"
        )),
        "{}",
        output.stderr
    );

    let mut no_color = Command::cargo_bin("pando").unwrap();
    no_color
        .arg("list")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");
    let plain = run_terminal_command(no_color);
    assert!(plain.status.success(), "{}", plain.stderr);
    assert_eq!(plain.stdout, "");
    assert!(!plain.stderr.contains('\u{1b}'), "{}", plain.stderr);
    assert!(plain.stderr.contains("* main"), "{}", plain.stderr);
}

#[test]
fn current_worktree_paths_with_trailing_spaces_are_marked_and_defaulted() {
    let repo = Repository::new();
    let trailing = repo.add_worktree("trailing-space ", "trailing-branch");

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&trailing)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("* trailing-branch"), "{stderr}");

    let switched = run_switch(&trailing, b"\r");
    assert!(switched.status.success(), "{}", switched.stderr);
    assert_eq!(
        switched.stdout,
        format!("{}\n", trailing.canonicalize().unwrap().display())
    );
}

#[test]
fn list_labels_staged_unstaged_and_untracked_changes_dirty() {
    let repo = Repository::new();
    let untracked = repo.add_worktree("untracked", "untracked-branch");

    fs::write(repo.main.join("staged.txt"), "staged\n").unwrap();
    git(&repo.main, ["add", "staged.txt"]);
    fs::write(repo.linked.join("README.md"), "unstaged\n").unwrap();
    fs::write(untracked.join("new.txt"), "untracked\n").unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("* main *"), "{stderr}");
    assert!(stderr.contains("feature *"), "{stderr}");
    assert!(stderr.contains("untracked-branch *"), "{stderr}");
    assert_eq!(stderr.matches("dirty").count(), 1, "{stderr}");
    assert!(stderr.contains("3 worktrees, 3 dirty"), "{stderr}");
}

#[test]
fn list_preserves_detached_locked_prunable_and_bare_records() {
    let repo = Repository::new();
    let missing = repo.add_worktree("missing", "missing-branch");
    git(&repo.linked, ["checkout", "--detach"]);
    git(
        &repo.main,
        [
            "worktree",
            "lock",
            "--reason",
            "maintenance",
            repo.linked.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&missing).unwrap();

    let bare = repo.temp.path().join("bare.git");
    git(
        repo.temp.path(),
        [
            "clone",
            "--bare",
            repo.main.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let bare_linked = repo.temp.path().join("bare-linked");
    git(
        &bare,
        ["worktree", "add", bare_linked.to_str().unwrap(), "main"],
    );

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("(detached)"), "{stderr}");
    assert!(stderr.contains("feature"), "{stderr}");
    assert!(stderr.contains("missing-branch"), "{stderr}");
    assert!(stderr.contains("1 locked, 1 prunable"), "{stderr}");

    let bare_output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&bare_linked)
        .output()
        .unwrap();
    assert_eq!(bare_output.stdout, b"");
    let bare_stderr = String::from_utf8(bare_output.stderr).unwrap();
    assert!(bare_stderr.contains("(bare)"), "{bare_stderr}");
    assert!(bare_stderr.contains("bare"), "{bare_stderr}");
}

#[test]
fn inaccessible_worktrees_are_labeled_and_not_selectable_when_permissions_allow() {
    let repo = Repository::new();
    let original_permissions = fs::metadata(&repo.linked).unwrap().permissions();
    fs::set_permissions(&repo.linked, fs::Permissions::from_mode(0o000)).unwrap();
    let platform_can_still_enter = Command::new("sh")
        .arg("-c")
        .arg(":")
        .current_dir(&repo.linked)
        .status()
        .is_ok_and(|status| status.success());
    if platform_can_still_enter {
        fs::set_permissions(&repo.linked, original_permissions).unwrap();
        eprintln!("skipping inaccessible-path assertions: permissions are bypassed");
        return;
    }

    let listed = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .output()
        .unwrap();
    let switched = run_switch(&repo.main, b"\r");
    fs::set_permissions(&repo.linked, original_permissions).unwrap();

    assert!(listed.status.success());
    assert_eq!(listed.stdout, b"");
    let stderr = String::from_utf8(listed.stderr).unwrap();
    assert!(stderr.contains("inaccessible"), "{stderr}");
    assert!(switched.status.success(), "{}", switched.stderr);
    assert!(!switched.stderr.contains("feature"), "{}", switched.stderr);
}

#[test]
fn list_reports_unknown_when_git_status_fails() {
    let repo = Repository::new();
    let fake_bin = repo.temp.path().join("bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nif [ \"$1\" = status ]; then exit 71; fi\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let real_git = find_executable("git");

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", real_git)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.matches("unknown").count(), 1, "{stderr}");
    assert!(stderr.contains("2 worktrees, 2 unknown"), "{stderr}");
}

#[test]
fn metadata_failure_warns_once_for_human_list_and_is_structured_for_json() {
    let repo = Repository::new();
    let fake_bin = repo.temp.path().join("metadata-failure-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nif [ \"$1\" = cat-file ]; then cat >/dev/null; echo 'metadata command failed' >&2; exit 71; fi\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let real_git = find_executable("git");

    let human = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", &real_git)
        .output()
        .unwrap();

    assert!(human.status.success());
    assert_eq!(human.stdout, b"");
    let human_stderr = String::from_utf8(human.stderr).unwrap();
    let stderr = console::strip_ansi_codes(&human_stderr);
    assert_eq!(
        stderr
            .matches("failed to load last-commit metadata")
            .count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains("metadata command failed"), "{stderr}");

    let json = Command::cargo_bin("pando")
        .unwrap()
        .args(["list", "--output", "json"])
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", &real_git)
        .output()
        .unwrap();

    assert!(json.status.success());
    let json = assert_json_pure(&json);
    assert!(
        json["result"]["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .all(|worktree| worktree["last_commit_at"].is_null())
    );
    let diagnostics = json["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "{json}");
    assert_eq!(diagnostics[0]["source"], "git.commit_metadata");
    assert_eq!(diagnostics[0]["stream"], "metadata");
    assert!(
        diagnostics[0]["content"]
            .as_str()
            .unwrap()
            .contains("metadata command failed"),
        "{json}"
    );
}

#[test]
fn metadata_uses_one_batch_and_is_skipped_for_get() {
    let repo = Repository::new();
    fs::write(repo.main.join("main-head.txt"), "main\n").unwrap();
    git(&repo.main, ["add", "main-head.txt"]);
    git(&repo.main, ["commit", "-m", "main head"]);
    fs::write(repo.linked.join("feature-head.txt"), "feature\n").unwrap();
    git(&repo.linked, ["add", "feature-head.txt"]);
    git(&repo.linked, ["commit", "-m", "feature head"]);

    let fake_bin = repo.temp.path().join("metadata-batch-bin");
    fs::create_dir(&fake_bin).unwrap();
    let real_cat = find_executable("cat");
    std::os::unix::fs::symlink(real_cat, fake_bin.join("cat")).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nif [ \"$1\" = cat-file ]; then printf 'call\\n' >> \"$CALL_LOG\"; cat > \"$INPUT_LOG\"; exec \"$REAL_GIT\" \"$@\" < \"$INPUT_LOG\"; fi\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let real_git = find_executable("git");
    let call_log = repo.temp.path().join("cat-file-calls");
    let input_log = repo.temp.path().join("cat-file-input");

    let get = Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "branch"])
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", &real_git)
        .env("CALL_LOG", &call_log)
        .env("INPUT_LOG", &input_log)
        .output()
        .unwrap();
    assert!(
        get.status.success(),
        "{}",
        String::from_utf8_lossy(&get.stderr)
    );
    assert!(!call_log.exists());

    let list = Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", &real_git)
        .env("CALL_LOG", &call_log)
        .env("INPUT_LOG", &input_log)
        .output()
        .unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    assert_eq!(fs::read_to_string(&call_log).unwrap(), "call\n");
    let requested_heads = fs::read_to_string(&input_log).unwrap();
    assert_eq!(requested_heads.lines().count(), 2, "{requested_heads}");
}

#[test]
fn list_reports_an_actionable_error_outside_a_repository() {
    let temp = tempfile::tempdir().unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("list")
        .current_dir(temp.path())
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("Git worktrees").or(predicate::str::contains("git worktree")),
        );
}

#[test]
fn list_reports_when_git_cannot_be_started() {
    let temp = tempfile::tempdir().unwrap();
    let empty_path = tempfile::tempdir().unwrap();

    Command::cargo_bin("pando")
        .unwrap()
        .arg("list")
        .current_dir(temp.path())
        .env("PATH", empty_path.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("failed to list Git worktrees"));
}

#[test]
fn switch_defaults_to_current_worktree_and_keeps_stdout_pure() {
    let repo = Repository::new();

    let output = run_switch(&repo.linked, b"\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.linked.canonicalize().unwrap().display())
    );
    assert!(
        output.stderr.contains("Choose a worktree"),
        "{}",
        output.stderr
    );
    assert!(output.stderr.contains("feature"), "{}", output.stderr);
}

#[test]
fn switch_ctrl_s_preserves_selection_and_stdout_purity() {
    let repo = Repository::new();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1");

    let output =
        run_resized_pty_command(command, (24, 600), (24, 600), b"\x1b[B\x13\x13\x13\x13\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.linked.canonicalize().unwrap().display())
    );
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(stderr.contains("BRANCH ↑"), "{stderr}");
    assert!(stderr.contains("Ctrl-S sort"), "{stderr}");
    assert!(stderr.contains("Ctrl-B branches"), "{stderr}");
    assert!(stderr.contains("LAST COMMIT AT ↓"), "{stderr}");
    assert!(stderr.contains("PATH ↑"), "{stderr}");
    assert!(!stderr.contains("branch A-Z"), "{stderr}");
    assert!(!stderr.contains("last commit newest-first"), "{stderr}");
    assert!(!stderr.contains("path A-Z"), "{stderr}");
    assert!(!stderr.contains("Git order"), "{stderr}");
}

#[test]
fn switch_branches_flag_opens_directly_in_branch_view() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "untracked-branch"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "--branches"])
        .current_dir(&repo.main);
    let output = run_pty_command(command, b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(stderr.contains("Choose a branch"), "{stderr}");
    assert!(!stderr.contains("Choose a worktree"), "{stderr}");
    assert!(stderr.contains("untracked-branch"), "{stderr}");
}

#[test]
fn switch_branches_selecting_an_attached_branch_navigates_to_its_worktree() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "untracked-branch"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "--branches"])
        .current_dir(&repo.main);
    let output = run_pty_command(command, b"feature\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.linked.canonicalize().unwrap().display())
    );
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(stderr.contains("Choose a branch"), "{stderr}");
}

#[test]
fn switch_ctrl_b_toggles_between_worktree_and_branch_view() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "untracked-branch"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command.arg("switch").current_dir(&repo.main);
    // Toggle to branch view, then back to worktree view, then cancel.
    let output = run_pty_command(command, b"\x02\x02\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(stderr.contains("Choose a worktree"), "{stderr}");
    assert!(stderr.contains("Choose a branch"), "{stderr}");
    assert!(stderr.contains("untracked-branch"), "{stderr}");
    let last_heading = stderr.rfind("Choose a").unwrap();
    assert!(
        stderr[last_heading..].starts_with("Choose a worktree"),
        "expected the picker to end back in worktree view: {stderr}"
    );
}

#[test]
fn switch_branches_selecting_an_unattached_branch_creates_its_worktree() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "untracked-branch"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "--branches"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"untracked\r");

    assert!(output.status.success(), "{}", output.stderr);
    let destination = root.join("untracked-branch");
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display())
    );
    assert!(destination.exists(), "{}", output.stderr);
}

/// Guards the PTY flow-control setup in `start_pty_command`.
///
/// Writing the keys immediately after spawn guarantees they reach the line
/// discipline before the picker enters raw mode, which is the losing side of
/// the race that used to wedge `switch_ctrl_s_preserves_selection_and_stdout_purity`
/// under CI scheduling. With IXON left enabled the child suspends on XOFF and
/// blocks in `write` forever, so this test hangs rather than fails.
#[test]
fn switch_ctrl_s_before_raw_mode_is_not_treated_as_flow_control() {
    let repo = Repository::new();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1");

    let output = run_pty_command_with_size(command, b"\x1b[B\x13\x13\x13\x13\r", 24, 600);

    assert!(output.status.success(), "{}", output.stderr);
    assert_ne!(output.stdout, "");
}

#[test]
fn switch_picker_preflights_stdin_before_rendering() {
    let repo = Repository::new();
    let mut command = Command::cargo_bin("pando").unwrap();
    command.arg("switch").current_dir(&repo.main);

    let output = run_terminal_command(command);

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("no interactive terminal"),
        "{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("Choose a worktree"),
        "{}",
        output.stderr
    );
}

#[test]
fn switch_picker_uses_semantic_styles_and_keeps_stdout_pure() {
    let repo = Repository::new();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");

    let output = run_pty_command(command, b"\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::heading_style(),
            "Choose a worktree"
        )),
        "{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("Worktree destination printed."),
        "the rail no longer restates that a path reached stdout: {}",
        output.stderr
    );
    assert!(
        output.stderr.contains("Esc/Ctrl-C"),
        "the picker's own closing bar ends the sequence: {}",
        output.stderr
    );
    let repository = pando::git::RepositoryObservation::new(&repo.main)
        .repository_with_metadata()
        .unwrap();
    let choices: Vec<_> = repository
        .worktrees
        .iter()
        .filter(|worktree| worktree.navigable())
        .collect();
    let rows: Vec<_> = choices
        .iter()
        .map(|worktree| pando::Row::from_worktree(worktree))
        .collect();
    let row_refs: Vec<_> = rows.iter().collect();
    let labels = pando::render::menu_labels(&row_refs, pando::SortMode::Git);
    let current = choices
        .iter()
        .position(|worktree| worktree.current)
        .unwrap();
    let selected_label = console::strip_ansi_codes(&labels[current]);
    assert!(
        output
            .stderr
            .contains(&forced_style(pando::ui::selected_style(), selected_label)),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::worktree_data_style().bold(),
            "feature"
        )),
        "{}",
        output.stderr
    );
    assert!(
        output
            .stderr
            .contains(&forced_style(pando::ui::muted_style(), "type to filter")),
        "{}",
        output.stderr
    );
    for shortcut in ["Ctrl-A then 1–9", "Shift-Tab", "Enter", "Esc/Ctrl-C"] {
        assert!(
            output
                .stderr
                .contains(&forced_style(pando::ui::shortcut_style(), shortcut)),
            "missing semantic shortcut {shortcut:?}: {}",
            output.stderr
        );
    }
}

#[test]
fn switch_picker_honors_disabled_color_without_polluting_stdout() {
    let repo = Repository::new();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE");

    let output = run_pty_command(command, b"\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    assert!(!output.stdout.contains('\u{1b}'));
    assert!(!contains_sgr(&output.stderr), "{}", output.stderr);
    assert!(
        output.stderr.contains("Choose a worktree"),
        "{}",
        output.stderr
    );
    assert!(output.stderr.contains("* main"), "{}", output.stderr);
}

#[test]
fn switch_pagination_hint_uses_muted_semantic_style() {
    let repo = Repository::new();
    for index in 0..8 {
        repo.add_worktree(&format!("page-{index}"), &format!("page-{index}"));
    }
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");

    let output = run_pty_command_with_rows(command, b"\r", 10);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    let plain = console::strip_ansi_codes(&output.stderr);
    let hint = plain
        .lines()
        .find_map(|line| line.find('↓').map(|start| line[start..].trim().to_owned()))
        .expect("a constrained terminal should show a lower-page hint");
    assert!(
        output
            .stderr
            .contains(&forced_style(pando::ui::muted_style(), &hint)),
        "{}",
        output.stderr
    );
}

#[test]
fn switch_picker_redraws_for_a_narrower_terminal() {
    let repo = Repository::new();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1");

    let terminal_columns = 18;
    let output = run_resized_pty_command(command, (24, 80), (10, terminal_columns), b"m\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let frame_start = output
        .stderr
        .rfind("◆  Choose")
        .expect("the resized frame should retain its header");
    let frame_end = output.stderr[frame_start..]
        .find("\x1b[?25h")
        .map_or(output.stderr.len(), |offset| frame_start + offset);
    let frame = &output.stderr[frame_start..frame_end];
    assert!(
        frame.lines().any(|line| line.trim_end() == "│  m"),
        "{frame}"
    );
    assert!(frame.contains("● * main"), "{frame}");
    assert!(frame.contains("└"), "{frame}");
    assert!(frame.lines().all(|line| {
        unicode_width::UnicodeWidthStr::width(console::strip_ansi_codes(line).as_ref())
            <= usize::from(terminal_columns)
    }));
    assert!(
        frame.lines().count() <= 10,
        "resized frame exceeded terminal rows: {frame}"
    );
    assert!(
        output.stderr.contains("selection cancelled"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("panicked"), "{}", output.stderr);
}

#[test]
fn switch_ctrl_a_number_selects_the_numbered_worktree() {
    let repo = Repository::new();
    let second = repo.add_worktree("second-shortcut", "second-shortcut");

    let output = run_switch(&repo.main, b"\x012\x1b");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", second.canonicalize().unwrap().display())
    );
}

#[test]
fn switch_filter_mode_filters_choices_and_selects_the_match() {
    let repo = Repository::new();
    let filtered = repo.add_worktree("filtered-choice", "needle-filter");

    let output = run_switch(&repo.main, b"needle\x1b[B\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", filtered.canonicalize().unwrap().display())
    );
    assert!(output.stderr.contains("needle-filter"), "{}", output.stderr);
}

#[test]
fn switch_empty_filter_can_be_recovered_with_backspace() {
    let repo = Repository::new();

    let output = run_switch(&repo.main, b"mainx\x7f\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    assert!(!output.stderr.contains("panicked"), "{}", output.stderr);
}

#[test]
fn switch_empty_filter_can_be_cancelled_without_panicking() {
    let repo = Repository::new();

    let output = run_switch(&repo.main, b"no-such-worktree\r\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("No worktrees match this filter"),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("selection cancelled"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("panicked"), "{}", output.stderr);
}

#[test]
fn switch_picker_marks_dirty_branches_and_shows_paths() {
    let repo = Repository::new();
    let long = repo.add_worktree(
        &format!("worktree-{}", "very-long-path-segment-".repeat(8)),
        "long-path-choice",
    );
    fs::write(long.join("dirty.txt"), "dirty\n").unwrap();

    let output = run_switch(&repo.main, b"\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    let picker = console::strip_ansi_codes(&output.stderr);
    assert!(output.stderr.contains("main"), "{}", output.stderr);
    assert!(
        output.stderr.contains(repo.main.to_str().unwrap()),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains(long.to_str().unwrap()),
        "{}",
        output.stderr
    );
    assert!(picker.contains("* main"), "{}", output.stderr);
    assert!(picker.contains("long-path-choice *"), "{}", output.stderr);
    assert!(
        !output.stderr.contains("current, clean"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("dirty"), "{}", output.stderr);
}

#[test]
fn switch_picker_abbreviates_consecutive_paths_under_the_same_parent() {
    let repo = Repository::new();
    let first_nested = repo.main.join(".claude/worktrees/first");
    let second_nested = repo.main.join(".claude/worktrees/second");
    add_worktree(&repo.main, &first_nested, "nested-first");
    add_worktree(&repo.main, &second_nested, "nested-second");
    let home = repo.temp.path().canonicalize().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "worktrees:\n  default-sort: branch\n",
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("switch")
        .current_dir(&repo.main)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("NO_COLOR", "1");

    let output = run_pty_command(command, b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let picker = console::strip_ansi_codes(&output.stderr);
    assert!(picker.contains(".../.claude/worktrees/first"), "{picker}");
    assert!(picker.contains(".../.claude/worktrees/second"), "{picker}");
    assert!(!picker.contains("~/main/.claude/worktrees/"), "{picker}");
}

#[test]
fn switch_omits_missing_and_bare_records() {
    let repo = Repository::new();
    let missing = repo.add_worktree("missing-switch", "missing-switch-branch");
    fs::remove_dir_all(&missing).unwrap();

    let output = run_switch(&repo.main, b"feature\x1b[B\r");
    assert!(output.status.success(), "{}", output.stderr);
    assert!(!output.stderr.contains("missing-switch-branch"));

    let bare = repo.temp.path().join("switch-bare.git");
    git(
        repo.temp.path(),
        [
            "clone",
            "--bare",
            repo.main.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let linked = repo.temp.path().join("switch-bare-linked");
    git(&bare, ["worktree", "add", linked.to_str().unwrap(), "main"]);
    let bare_output = run_switch(&linked, b"\r");
    assert!(bare_output.status.success(), "{}", bare_output.stderr);
    assert!(!bare_output.stderr.contains("(bare)"));
}

#[test]
fn switch_escape_cancels_without_a_destination() {
    let repo = Repository::new();

    let output = run_switch(&repo.main, b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("selection cancelled"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("error:"), "{}", output.stderr);
    assert!(
        !output.stderr.contains("failed to read"),
        "{}",
        output.stderr
    );
}

#[test]
fn switch_rejects_a_repository_with_no_navigable_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let bare = temp.path().join("only-bare.git");
    git(temp.path(), ["init", "--bare", bare.to_str().unwrap()]);

    Command::cargo_bin("pando")
        .unwrap()
        .arg("switch")
        .current_dir(&bare)
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("no navigable worktrees"));
}

#[test]
fn lifecycle_completion_uses_semantic_success_without_polluting_stdout() {
    let repo = Repository::new();
    let mut remove = Command::cargo_bin("pando").unwrap();
    remove
        .args(["remove", "feature"])
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");

    let removed = run_pty_command(remove, b"");

    assert!(removed.status.success(), "{}", removed.stderr);
    assert_eq!(removed.stdout, "");
    // The outro names the space reclaimed, which varies per run, so the styling
    // is asserted by the sequence that opens it rather than a whole string.
    let styled = forced_style(pando::ui::success_style(), "\u{0}");
    let (open, _) = styled.split_once('\u{0}').unwrap();
    assert!(
        removed.stderr.contains(&format!(
            "{open}Removed 1 worktree; branches retained. Reclaimed up to "
        )),
        "{}",
        removed.stderr
    );
    let plain = console::strip_ansi_codes(&removed.stderr).into_owned();
    assert!(plain.contains("Measured 1 worktree (up to "), "{plain}");
    assert!(plain.contains("Removing feature (up to "), "{plain}");
    assert!(plain.contains("Removed feature (up to "), "{plain}");
    git(&repo.main, ["show-ref", "--verify", "refs/heads/feature"]);

    let topic = repo.add_worktree("merge-topic", "merge-topic");
    fs::write(
        topic.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    git(&topic, ["add", ".pando.yaml"]);
    git(&topic, ["commit", "-m", "configure merge target"]);
    let mut merge = Command::cargo_bin("pando").unwrap();
    merge
        .args(["merge", "--no-remove"])
        .current_dir(&topic)
        .env("CLICOLOR_FORCE", "1");

    let merged = run_pty_command(merge, b"");

    assert!(merged.status.success(), "{}", merged.stderr);
    assert_eq!(merged.stdout, "");
    assert!(
        merged.stderr.contains(&format!(
            "{} {} {} {}{}",
            forced_style(pando::ui::success_style(), "Merged"),
            forced_style(pando::ui::worktree_data_style(), "merge-topic"),
            forced_style(pando::ui::success_style(), "into"),
            forced_style(pando::ui::worktree_data_style(), "main"),
            forced_style(pando::ui::success_style(), "; worktree retained.")
        )),
        "{}",
        merged.stderr
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "configure merge target"
    );
}

#[test]
fn human_and_json_execute_the_same_clean_retained_topic_plan() {
    let human = Repository::new();
    let json = Repository::new();
    for repo in [&human, &json] {
        fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
        git(&repo.linked, ["add", "topic.txt"]);
        git(&repo.linked, ["commit", "-m", "add topic"]);
    }

    let mut human_command = Command::cargo_bin("pando").unwrap();
    human_command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&human.linked);
    let human_output = run_pty_command(human_command, b"");
    assert!(human_output.status.success(), "{}", human_output.stderr);
    assert_eq!(human_output.stdout, "");
    assert!(human_output.stderr.contains("worktree retained"));

    let json_output = json_command(
        &json.linked,
        &["merge", "--no-remove", "--no-squash", "--output", "json"],
        None,
    );
    assert!(
        json_output.status.success(),
        "{}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let value = assert_json_pure(&json_output);
    assert_eq!(value["result"]["outcome"], "retained");
    assert_eq!(value["result"]["destination"], serde_json::Value::Null);
    for action in ["journal", "pre_merge_hooks", "fast_forward_merge"] {
        let effect = value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|effect| effect["action"] == action)
            .unwrap_or_else(|| panic!("missing {action} effect"));
        assert_eq!(effect["attempted"], true, "{action}");
        assert_eq!(effect["completed"], true, "{action}");
    }
    for action in [
        "rebase",
        "squash",
        "pre_remove_hooks",
        "remove_worktree",
        "destination",
    ] {
        let effect = value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|effect| effect["action"] == action)
            .unwrap_or_else(|| panic!("missing {action} effect"));
        assert_eq!(effect["attempted"], false, "{action}");
        assert_eq!(effect["completed"], false, "{action}");
    }

    assert_eq!(
        git_output(&human.main, ["show", "HEAD:topic.txt"]),
        git_output(&json.main, ["show", "HEAD:topic.txt"])
    );
    assert_eq!(
        git_output(&human.main, ["rev-list", "--count", "main"]),
        git_output(&json.main, ["rev-list", "--count", "main"])
    );
    assert!(human.linked.exists());
    assert!(json.linked.exists());
    for repo in [&human, &json] {
        let journal_dir = repo.main.join(".git/pando-state/lifecycle");
        assert_eq!(fs::read_dir(journal_dir).unwrap().count(), 0);
    }
}

#[test]
fn merge_renders_git_output_inside_the_terminal_ui_rail() {
    let repo = Repository::new();
    fs::write(repo.main.join("main.txt"), "main\n").unwrap();
    git(&repo.main, ["add", "main.txt"]);
    git(&repo.main, ["commit", "-m", "main advances"]);
    fs::write(repo.linked.join("feature.txt"), "feature\n").unwrap();
    git(&repo.linked, ["add", "feature.txt"]);
    git(&repo.linked, ["commit", "-m", "feature change"]);

    let mut merge = Command::cargo_bin("pando").unwrap();
    merge
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("CLICOLOR_FORCE", "1");
    let merged = run_pty_command(merge, b"");

    assert!(merged.status.success(), "{}", merged.stderr);
    assert_eq!(merged.stdout, "", "{}", merged.stdout);
    for progress in [
        "Rebasing onto main...",
        "Rebased onto main",
        "Merging into main...",
        "Merged into main",
    ] {
        assert!(
            merged
                .stderr
                .contains(&forced_style(pando::ui::heading_style(), progress)),
            "missing {progress:?} in {}",
            merged.stderr
        );
    }
    // Git's own reporting is rendered as rail steps rather than streamed raw.
    let plain = console::strip_ansi_codes(&merged.stderr);
    for line in [
        "│  Fast-forward",
        "│  feature.txt | 1 +",
        "│  1 file changed, 1 insertion(+)",
    ] {
        assert!(plain.contains(line), "missing {line:?} in {plain}");
    }
    assert!(
        merged.stderr.contains(&forced_style(
            pando::ui::worktree_data_style(),
            "feature.txt"
        )),
        "{}",
        merged.stderr
    );
    // Git redraws its counters with carriage returns, which a captured pipe
    // preserves; only the final revision of each line may survive.
    assert!(
        plain.contains("Successfully rebased and updated refs/heads/feature."),
        "{plain}"
    );
    assert!(!plain.contains("Rebasing (1/1)"), "{plain}");
}

#[test]
fn merge_reports_a_rebase_conflict_and_resumes_without_an_editor() {
    let repo = Repository::new();
    fs::write(repo.main.join("README.md"), "main version\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    git(&repo.main, ["commit", "-m", "main edits readme"]);
    fs::write(repo.linked.join("README.md"), "feature version\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    git(&repo.linked, ["commit", "-m", "feature edits readme"]);

    let mut conflicting = Command::cargo_bin("pando").unwrap();
    conflicting
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("CLICOLOR_FORCE", "1");
    let conflicted = run_pty_command(conflicting, b"");

    assert!(!conflicted.status.success(), "{}", conflicted.stderr);
    assert_eq!(conflicted.stdout, "", "{}", conflicted.stdout);
    let plain = console::strip_ansi_codes(&conflicted.stderr);
    for line in [
        "│  CONFLICT (content): Merge conflict in README.md",
        "│  hint: Resolve all conflicts manually, mark them as resolved with",
    ] {
        assert!(plain.contains(line), "missing {line:?} in {plain}");
    }

    fs::write(repo.linked.join("README.md"), "resolved\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    // A captured continuation has no terminal for an editor. `GIT_EDITOR=false`
    // stands in for an inherited interactive editor: the run must neutralize it
    // and reuse the recorded message rather than hand it a pipe.
    let mut resuming = Command::cargo_bin("pando").unwrap();
    resuming
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("CLICOLOR_FORCE", "1")
        .env("GIT_EDITOR", "false");
    let resumed = run_pty_command(resuming, b"");

    assert!(resumed.status.success(), "{}", resumed.stderr);
    assert!(
        resumed.stderr.contains(&forced_style(
            pando::ui::heading_style(),
            "Continued rebase"
        )),
        "{}",
        resumed.stderr
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feature edits readme"
    );
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "resolved\n"
    );
}

#[test]
fn json_merge_into_dry_run_selects_requested_local_target() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "integration"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"into": "integration", "dry_run": true}
    });
    let output = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "merge.target_unavailable");
    assert_eq!(value["context"]["target_branch"], "integration");
    assert_eq!(value["context"]["target_source"], "argument");
}

#[test]
fn merge_into_dry_runs_report_argument_without_mutation() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "integration"]);
    commit_feature_change(&repo);
    let before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--into", "integration", "--dry-run"])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    assert_eq!(human.stdout, b"");
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("requested target branch") && stderr.contains("from --into"),
        "{stderr}"
    );
    let request =
        serde_json::json!({"schema_version": 1, "input": {"into": "integration", "dry_run": true}});
    let output = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["context"]["target_branch"], "integration");
    assert_eq!(value["context"]["target_source"], "argument");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), before);
    assert!(repo.linked.exists());
}

#[test]
fn merge_into_overrides_configuration_and_lands_in_target_worktree() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "integration"]);
    commit_feature_change(&repo);
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "worktrees:\n  target-branch: missing-global\n",
    )
    .unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        "worktrees:\n  target-branch: missing-shared\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure target"]);
    write_ignored_local_config(&repo, "worktrees:\n  target-branch: missing-local\n");
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--into", "integration", "--no-squash"])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected = repo
        .main
        .canonicalize()
        .unwrap()
        .as_os_str()
        .as_bytes()
        .to_vec();
    expected.push(b'\n');
    assert_eq!(output.stdout, expected);
    assert!(String::from_utf8_lossy(&output.stderr).contains("requested target branch"));
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "configure target"
    );
}

#[test]
fn merge_uses_the_recorded_parent_by_default() {
    let repo = Repository::new();
    let parent = repo.add_worktree("parent worktree", "stack/parent.v1");
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with(&root, "  target-branch: main\n");
    let created = create_command(
        &repo,
        &xdg,
        &[
            "create",
            "child",
            "--from",
            "stack/parent.v1",
            "--output",
            "json",
        ],
    );
    assert!(created.status.success());
    let tip = assert_json_pure(&created)["result"]["start_point"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = root.join("child");
    git(&child, ["commit", "--allow-empty", "-m", "child changes"]);
    let child_head = git_output(&child, ["rev-parse", "HEAD"]);

    let run = |args: &[&str]| {
        Command::cargo_bin("pando")
            .unwrap()
            .args(args)
            .current_dir(&child)
            .env("HOME", repo.temp.path())
            .env("XDG_CONFIG_HOME", xdg.path())
            .output()
            .unwrap()
    };
    let preview = run(&["merge", "--dry-run", "--output", "json"]);
    assert!(preview.status.success(), "{preview:?}");
    let value = assert_json_pure(&preview);
    assert_eq!(value["context"]["target_branch"], "stack/parent.v1");
    assert_eq!(value["context"]["target_source"], "parent");
    assert_eq!(value["context"]["parent_branch"], "stack/parent.v1");
    assert_eq!(git_output(&parent, ["rev-parse", "HEAD"]), tip);
    let human_preview = run(&["merge", "--dry-run"]);
    assert!(human_preview.status.success());
    assert_eq!(human_preview.stdout, b"");
    assert!(String::from_utf8_lossy(&human_preview.stderr).contains("from the recorded parent"));

    let merged = run(&["merge"]);
    assert!(merged.status.success(), "{merged:?}");
    assert_eq!(
        String::from_utf8_lossy(&merged.stdout),
        format!("{}\n", parent.canonicalize().unwrap().display())
    );
    assert!(String::from_utf8_lossy(&merged.stderr).contains("Merged into stack/parent.v1"));
    assert_eq!(git_output(&parent, ["rev-parse", "HEAD"]), child_head);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), tip);
    assert!(!child.exists());
}

fn commit_merge_file(worktree: &Path, file: &str, contents: &str, subject: &str) {
    fs::write(worktree.join(file), contents).unwrap();
    git(worktree, ["add", file]);
    git(worktree, ["commit", "-m", subject]);
}

fn record_feature_parent(repo: &Repository, parent: &str, tip: &str) {
    set_branch_parent(repo, "feature", parent, tip);
}

fn set_branch_parent(repo: &Repository, branch: &str, parent: &str, tip: &str) {
    for (key, value) in [("pando-parent-tip", tip), ("pando-parent", parent)] {
        git(
            &repo.main,
            [
                "config",
                "--local",
                &format!("branch.{branch}.{key}"),
                value,
            ],
        );
    }
}

fn assert_branch_parent(repo: &Repository, branch: &str, parent: &str, tip: &str) {
    for (key, value) in [("pando-parent", parent), ("pando-parent-tip", tip)] {
        assert_eq!(
            git_output(
                &repo.main,
                ["config", "--local", &format!("branch.{branch}.{key}")]
            ),
            value
        );
    }
}

#[test]
fn reparent_after_squash_lands_the_child_without_replaying_its_parent() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    record_feature_parent(&repo, "main", &main_before);
    commit_merge_file(&repo.linked, "README.md", "first\n", "first parent change");
    let first = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let created = create_command(
        &repo,
        &xdg,
        &["create", "stack/child.v1", "--from", "feature"],
    );
    assert!(created.status.success(), "{created:?}");
    let child = root.join("stack/child.v1");
    assert_eq!(
        created.stdout,
        format!("{}\n", child.canonicalize().unwrap().display()).as_bytes()
    );
    assert!(String::from_utf8_lossy(&created.stderr).contains("feature"));
    commit_merge_file(&child, "child.txt", "child\n", "only child change");
    commit_merge_file(
        &repo.linked,
        "README.md",
        "second\n",
        "second parent change",
    );
    let prompt = repo.temp.path().join("reparent-prompt");
    squash_generator_config(xdg.path(), &prompt);

    let landed = Command::cargo_bin("pando")
        .unwrap()
        .arg("merge")
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(landed.status.success(), "{landed:?}");
    let destination = format!("{}\n", repo.main.canonicalize().unwrap().display());
    assert_eq!(landed.stdout, destination.as_bytes());
    let rail = String::from_utf8_lossy(&landed.stderr);
    assert!(rail.contains("Reparented 1 child branch"), "{rail}");
    assert!(!repo.linked.exists());
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), main_before);
    assert_eq!(
        git_output(&repo.main, ["config", "branch.stack/child.v1.pando-parent"]),
        "main"
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "branch.stack/child.v1.pando-parent-tip"]
        ),
        first
    );
    let squash = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let child_landed = json_command_with_env(
        &child,
        &["merge", "--input-output", "json"],
        Some(&serde_json::json!({"schema_version": 1, "input": {}})),
        &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
    );
    assert!(child_landed.status.success(), "{child_landed:?}");
    let response = assert_json_pure(&child_landed);
    assert_eq!(response["context"]["initial"]["rebase_upstream"], first);
    assert_eq!(response["result"]["outcome"], "removed");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), squash);
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "only child change"
    );
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "second\n"
    );
}

#[test]
fn reparent_refines_a_rebased_child_to_the_pinned_pre_rebase_tip_only() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_merge_file(&repo.linked, "README.md", "first\n", "first parent change");
    let first = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let created = create_command(
        &repo,
        &xdg,
        &["create", "child", "--from", "feature", "--output", "json"],
    );
    assert!(created.status.success());
    assert_json_pure(&created);
    let child = root.join("child");
    commit_merge_file(&child, "child.txt", "child\n", "child change");
    commit_merge_file(
        &repo.linked,
        "README.md",
        "second\n",
        "second parent change",
    );
    let original_parent_tip = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    git(&child, ["rebase", "feature"]);
    let child_tip = git_output(&child, ["rev-parse", "HEAD"]);
    git(&repo.main, ["branch", "grandchild", &child_tip]);
    set_branch_parent(&repo, "grandchild", "child", &child_tip);
    git(&repo.main, ["branch", "unrelated"]);
    set_branch_parent(&repo, "unrelated", "main", &main_before);
    // This config entry is not a local branch, even though it names the parent.
    set_branch_parent(&repo, "orphaned-config", "feature", &first);
    commit_merge_file(
        &repo.main,
        "target.txt",
        "target\n",
        "advance main before landing",
    );
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
    squash_generator_config(xdg.path(), &repo.temp.path().join("prompt"));
    let merge = |cwd: &Path, input| {
        json_command_with_env(
            cwd,
            &["merge", "--input-output", "json"],
            Some(&serde_json::json!({"schema_version": 1, "input": input})),
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        )
    };
    let planned = merge(
        &repo.linked,
        serde_json::json!({"no_remove": true, "dry_run": true}),
    );
    assert!(planned.status.success(), "{planned:?}");
    let preview = assert_json_pure(&planned);
    let expected = serde_json::json!([{"branch": "child", "from": "feature", "to": "main"}]);
    let effect = merge_effect(&preview, "reparent_children");
    assert_eq!(effect["details"]["children"], expected);
    assert_eq!(effect["attempted"], false);
    assert_eq!(effect["completed"], false);
    assert_branch_parent(&repo, "child", "feature", &first);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        original_parent_tip
    );
    assert!(!repo.main.join(".git/pando-state/lifecycle").exists());

    let landed = merge(&repo.linked, serde_json::json!({"no_remove": true}));
    assert!(landed.status.success(), "{landed:?}");
    let value = assert_json_pure(&landed);
    assert_eq!(value["result"]["outcome"], "retained");
    let effect = merge_effect(&value, "reparent_children");
    assert_eq!(effect["details"]["children"], expected);
    assert_eq!(effect["completed"], true);
    assert!(repo.linked.exists());
    assert_branch_parent(&repo, "child", "main", &original_parent_tip);
    assert_branch_parent(&repo, "grandchild", "child", &child_tip);
    assert_branch_parent(&repo, "unrelated", "main", &main_before);
    assert_branch_parent(&repo, "orphaned-config", "feature", &first);
    let squash = git_output(&repo.main, ["rev-parse", "HEAD"]);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);

    let child_landed = merge(&child, serde_json::json!({}));
    assert!(child_landed.status.success(), "{child_landed:?}");
    let response = assert_json_pure(&child_landed);
    assert_eq!(
        response["context"]["initial"]["rebase_upstream"],
        original_parent_tip
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), squash);
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "child change"
    );
}

#[test]
fn reparent_preserves_a_newer_child_cut_when_the_parent_was_rewound() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    commit_merge_file(&repo.linked, "kept.txt", "kept\n", "kept parent change");
    let kept = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    commit_merge_file(
        &repo.linked,
        "discarded-parent.txt",
        "discarded\n",
        "discarded parent change",
    );
    let cut = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let created = create_command(&repo, &xdg, &["create", "child", "--from", "feature"]);
    assert!(created.status.success(), "{created:?}");
    let child = root.join("child");
    commit_merge_file(&child, "child.txt", "child\n", "only child change");
    git(&repo.linked, ["reset", "--hard", &kept]);

    let merge = |cwd: &Path| {
        let output = json_command_with_env(
            cwd,
            &["merge", "--input-output", "json"],
            Some(&serde_json::json!({"schema_version": 1, "input": {"no_squash": true}})),
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        );
        assert!(output.status.success(), "{output:?}");
        assert_json_pure(&output)
    };
    let parent_landed = merge(&repo.linked);
    assert_eq!(parent_landed["result"]["outcome"], "removed");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), kept);
    let child_landed = merge(&child);
    assert_eq!(child_landed["result"]["outcome"], "removed");
    assert!(repo.main.join("child.txt").is_file());
    assert!(!repo.main.join("discarded-parent.txt").exists());
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), kept);
    assert_eq!(child_landed["context"]["initial"]["rebase_upstream"], cut);
    assert_branch_parent(&repo, "child", "main", &cut);
}

#[test]
fn reparent_ancestry_processes_do_not_grow_with_the_number_of_children() {
    let mut ancestry_processes = Vec::new();
    for count in [4, 24] {
        let repo = Repository::new();
        // Git can trigger pack-refs independently of Pando as the fixture grows.
        git(&repo.main, ["config", "maintenance.auto", "false"]);
        let old = git_output(&repo.main, ["rev-parse", "HEAD"]);
        commit_feature_change(&repo);
        let proposed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        commit_merge_file(&repo.linked, "later.txt", "later\n", "later child cut");
        let newer = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        git(&repo.linked, ["reset", "--hard", &proposed]);
        let missing = "1234567890123456789012345678901234567890";
        let mut expected = Vec::new();
        for i in 0..count {
            let branch = format!("child-{i:02}");
            let (head, cut, refined) = match i % 4 {
                0 => (&proposed[..], &old[..], &proposed[..]),
                1 => (&newer[..], &newer[..], &newer[..]),
                2 => (&proposed[..], missing, &proposed[..]),
                _ => (&old[..], &old[..], &old[..]),
            };
            git(&repo.main, ["branch", &branch, head]);
            set_branch_parent(&repo, &branch, "feature", cut);
            expected.push((branch, refined));
        }
        let trace = repo.temp.path().join("ancestry-trace");
        let landed = bounded_json_request(
            &repo,
            &repo.linked,
            "merge",
            &serde_json::json!({"no_squash":true,"no_remove":true}),
            &[("GIT_TRACE", &trace)],
        );
        let value = assert_json_pure(&landed);
        assert!(landed.status.success(), "{value}");
        let reparent = merge_effect(&value, "reparent_children");
        assert_eq!(reparent["completed"], true);
        assert_eq!(
            reparent["details"]["children"].as_array().unwrap().len(),
            count
        );
        for (branch, cut) in expected {
            assert_branch_parent(&repo, &branch, "main", cut);
        }
        let trace = fs::read_to_string(trace).unwrap();
        ancestry_processes.push((
            trace
                .matches("built-in: git merge-base --is-ancestor")
                .count(),
            trace
                .matches("built-in: git rev-list --parents --topo-order --stdin")
                .count(),
            trace
                .lines()
                .filter_map(|line| {
                    line.split_once("built-in: git ")
                        .map(|(_, command)| command)
                })
                .filter(|command| !command.starts_with("config --local --replace-all"))
                .count(),
        ));
    }
    eprintln!(
        "Git subprocesses (merge-base probes, batched walks, all excluding config writes): {ancestry_processes:?}"
    );
    assert_eq!(
        ancestry_processes[0], ancestry_processes[1],
        "{ancestry_processes:?}"
    );
    assert_eq!(ancestry_processes[1].1, 1, "{ancestry_processes:?}");
}

#[test]
fn reparent_in_place_only_changes_children_still_recorded_after_integration() {
    let repo = Repository::new();
    let base = git_output(&repo.main, ["rev-parse", "HEAD"]);
    git(&repo.main, ["switch", "-c", "in-place"]);
    commit_merge_file(&repo.main, "in-place.txt", "parent\n", "in-place parent");
    let landed = git_output(&repo.main, ["rev-parse", "HEAD"]);
    for branch in ["still-child", "moved-child"] {
        git(&repo.main, ["branch", branch]);
        set_branch_parent(&repo, branch, "in-place", &base);
    }
    // A native tool changes a child record after planning but before cleanup.
    let (_bin, path, real_git) = git_with_injection(
        "merge",
        "--ff-only",
        r#"
        "$REAL_GIT" "$@" || exit $?
        "$REAL_GIT" config --local branch.moved-child.pando-parent feature
        exit $?"#,
    );
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--into", "main", "--no-squash"])
        .current_dir(&repo.main)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .env("PATH", path)
        .env("REAL_GIT", real_git)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Reparented 1 child branch to main"),
        "{stderr}"
    );
    assert_eq!(git_output(&repo.main, ["branch", "--show-current"]), "main");
    assert_branch_parent(&repo, "still-child", "main", &landed);
    assert_branch_parent(&repo, "moved-child", "feature", &base);
}

// Record Git config writes and make real Git refuse the second child's parent
// name, after its tip and the first child's complete record have been written.
fn git_with_parent_write_fault(
    log: &Path,
    allow: &Path,
    lock: &Path,
) -> (TempDir, String, PathBuf) {
    git_with_injection(
        "config",
        "--local",
        &format!(
            r#"if [ "$3" = '--replace-all' ]; then
            printf '%s\n' "$4" >> {}
            if [ "$4" = 'branch.z-child.pando-parent' ] && [ ! -f {} ]; then : > {}; fi
        fi"#,
            shell_quote(log),
            shell_quote(allow),
            shell_quote(lock)
        ),
    )
}

fn bounded_json_request(
    repo: &Repository,
    worktree: &Path,
    leaf: &str,
    input: &serde_json::Value,
    env: &[(&str, &Path)],
) -> std::process::Output {
    let mut command = assert_cmd::Command::from_std(Command::cargo_bin("pando").unwrap());
    command
        .args([leaf, "--input-output", "json"])
        .current_dir(worktree)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .envs(env.iter().copied())
        .write_stdin(serde_json::json!({"schema_version": 1, "input": input}).to_string())
        .timeout(Duration::from_secs(20))
        .output()
        .unwrap()
}

fn wait_for_git_pause(ready: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "Git never signaled {}",
            ready.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn git_pause_script(ready: &Path, release: &Path) -> String {
    format!(
        r#": > {ready}
        n=0
        while [ ! -f {release} ]; do
            n=$((n + 1))
            [ "$n" -lt 400 ] || exit 97
            sleep 0.025
        done"#,
        ready = shell_quote(ready),
        release = shell_quote(release),
    )
}

fn git_pauses_before_parent_write(
    branch: &str,
    ready: &Path,
    release: &Path,
) -> (TempDir, String, PathBuf) {
    git_with_injection(
        "config",
        "--local",
        &format!(
            r#"if [ "$3" = '--replace-all' ] && [ "$4" = {} ]; then
                {}
            fi"#,
            shell_quote(Path::new(&format!("branch.{branch}.pando-parent"))),
            git_pause_script(ready, release),
        ),
    )
}

#[test]
fn concurrent_cross_topic_merges_do_not_land_into_a_new_recorded_descendant() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    for (branch, parent) in [("a", "main"), ("b", "a"), ("c", "main"), ("d", "c")] {
        let created = create_command(&repo, &xdg, &["create", branch, "--from", parent]);
        assert!(created.status.success(), "{created:?}");
    }
    let [a, b, c, d] = ["a", "b", "c", "d"].map(|name| root.join(name));
    let base = git_output(&b, ["rev-parse", "HEAD"]);
    commit_merge_file(&a, "a.txt", "a\n", "A change");
    commit_merge_file(&c, "c.txt", "c\n", "C change");
    let landed = git_output(&a, ["rev-parse", "HEAD"]);

    // Pause A after its cleanup snapshot, before the actual Git config write.
    // An unlocked C can finish based on the old graph; resuming A then leaves
    // b -> d -> b. The shim itself does not mutate Git state.
    let ready = repo.temp.path().join("a-ready");
    let release = repo.temp.path().join("a-release");
    let (_bin, path, real_git) = git_pauses_before_parent_write("b", &ready, &release);
    let input_a = serde_json::json!({"into": "d", "no_squash": true, "no_remove": true});
    let input_c = serde_json::json!({"into": "b", "no_squash": true, "no_remove": true});
    let (first, second) = thread::scope(|scope| {
        let first = scope.spawn(|| {
            bounded_json_request(
                &repo,
                &a,
                "merge",
                &input_a,
                &[("PATH", Path::new(&path)), ("REAL_GIT", &real_git)],
            )
        });
        wait_for_git_pause(&ready);
        let second = bounded_json_request(&repo, &c, "merge", &input_c, &[]);
        fs::write(&release, "release\n").unwrap();
        (first.join().unwrap(), second)
    });
    assert!(first.status.success(), "{first:?}");
    assert!(d.exists());
    assert_eq!(git_output(&d, ["rev-parse", "HEAD"]), landed);
    let first = assert_json_pure(&first);
    let second_status = second.status.code();
    let second = assert_json_pure(&second);
    assert_eq!(second_status, Some(1), "A: {first}; C: {second}");
    assert_eq!(second["error"]["code"], "merge.busy", "{second}");
    assert_eq!(second["context"]["phase"], "integration");
    assert_eq!(second["context"]["journaled"], true);
    assert_eq!(second["context"]["cleanup_pending"], false);
    assert_eq!(merge_effect(&second, "pre_merge_hooks")["completed"], true);
    assert_eq!(merge_effect(&first, "reparent_children")["completed"], true);
    for action in [
        "fast_forward_merge",
        "reparent_children",
        "remove_worktree",
        "journal_cleanup",
    ] {
        assert_eq!(merge_effect(&second, action)["attempted"], false);
    }
    assert_eq!(git_output(&b, ["rev-parse", "HEAD"]), base);
    assert_branch_parent(&repo, "b", "d", &base);
    assert_branch_parent(&repo, "d", "c", &base);
    assert!(c.exists());
    let journal = merge_journal_path(&repo);
    let saved = fs::read(&journal).unwrap();
    let recovery = &second["next_steps"][0];
    assert_eq!(recovery["action"], "merge.retry");
    let retry_input = &recovery["invocation"]["stdin"]["input"];
    assert_eq!(retry_input["into"], "b");
    assert_eq!(retry_input["no_squash"], true);
    assert_eq!(retry_input["no_remove"], true);
    let retry = bounded_json_request(&repo, &c, "merge", retry_input, &[]);
    assert_eq!(retry.status.code(), Some(1), "{retry:?}");
    assert_eq!(
        assert_json_pure(&retry)["error"]["code"],
        "merge.target_descendant"
    );
    assert_eq!(fs::read(journal).unwrap(), saved);
    assert_eq!(git_output(&b, ["rev-parse", "HEAD"]), base);
}

#[test]
fn create_does_not_publish_a_cycle_when_a_merge_reparents_its_start_branch() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let base = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let created = create_command(&repo, &xdg, &["create", "b", "--from", "feature"]);
    assert!(created.status.success(), "{created:?}");
    commit_feature_change(&repo);
    let tip = git_output(&repo.linked, ["rev-parse", "HEAD"]);

    // The new branch is already a legal target, but its parent record isn't
    // published yet. Landing feature into it makes b one of its children.
    let ready = repo.temp.path().join("create-ready");
    let release = repo.temp.path().join("create-release");
    let (_bin, path, real_git) = git_with_injection(
        "worktree",
        "add",
        &format!(
            "\"$REAL_GIT\" \"$@\" || exit $?\n{}\nexit 0",
            git_pause_script(&ready, &release),
        ),
    );
    let (create, merge) = thread::scope(|scope| {
        let create = scope.spawn(|| {
            bounded_json_request(
                &repo,
                &repo.main,
                "create",
                &serde_json::json!({"branch": "new-topic", "from": "b"}),
                &[
                    ("PATH", Path::new(&path)),
                    ("REAL_GIT", &real_git),
                    ("XDG_CONFIG_HOME", xdg.path()),
                ],
            )
        });
        wait_for_git_pause(&ready);
        let merge = bounded_json_request(
            &repo,
            &repo.linked,
            "merge",
            &serde_json::json!({"into": "new-topic", "no_squash": true, "no_remove": true}),
            &[],
        );
        fs::write(&release, "release\n").unwrap();
        (create.join().unwrap(), merge)
    });
    assert!(merge.status.success(), "{merge:?}");
    assert_eq!(
        merge_effect(&assert_json_pure(&merge), "reparent_children")["completed"],
        true
    );
    assert_eq!(create.status.code(), Some(1), "{create:?}");
    let failed = assert_json_pure(&create);
    assert_eq!(failed["error"]["code"], "create.parent_record_failed");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("cycle")
    );
    assert_eq!(failed["next_steps"], serde_json::json!([]));
    assert_eq!(merge_effect(&failed, "create_worktree")["completed"], true);
    assert_eq!(merge_effect(&failed, "record_parent")["completed"], false);
    assert_branch_parent(&repo, "b", "new-topic", &base);
    assert_no_branch_parent(&repo.main, "new-topic");
    assert_eq!(
        git_output(&root.join("new-topic"), ["rev-parse", "HEAD"]),
        tip
    );
}

#[test]
fn reparent_retries_a_partial_config_write_without_rewriting_completed_children() {
    let repo = Repository::new();
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_feature_change(&repo);
    let landed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    for branch in ["a-child", "z-child"] {
        git(&repo.main, ["branch", branch, &landed]);
        set_branch_parent(&repo, branch, "feature", &main_before);
    }
    let lock = repo.main.join(".git/config.lock");
    let log = repo.temp.path().join("parent-writes");
    let allow = repo.temp.path().join("allow-config");
    let (_bin, path, real_git) = git_with_parent_write_fault(&log, &allow, &lock);
    let input = serde_json::json!({"into": "main", "no_squash": true});
    let output = merge_request_with_git(&repo, &input, &path, &real_git);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let failed = assert_json_pure(&output);
    assert_eq!(failed["error"]["code"], "merge.cleanup_failed");
    assert!(
        failed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("z-child")
    );
    assert_eq!(failed["context"]["phase"], "cleanup");
    assert_eq!(failed["context"]["cleanup_pending"], true);
    let effect = merge_effect(&failed, "reparent_children");
    assert_eq!(effect["attempted"], true);
    assert_eq!(effect["completed"], false);
    assert_eq!(
        effect["details"]["children"],
        serde_json::json!([
            {"branch": "a-child", "from": "feature", "to": "main"}
        ])
    );
    assert_eq!(
        merge_effect(&failed, "fast_forward_merge")["completed"],
        true
    );
    for action in [
        "pre_remove_hooks",
        "remove_worktree",
        "destination",
        "journal_cleanup",
    ] {
        assert_eq!(merge_effect(&failed, action)["attempted"], false);
    }
    let journal = merge_journal_path(&repo);
    assert!(repo.linked.exists());
    assert!(journal.exists());
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), landed);
    assert_branch_parent(&repo, "a-child", "main", &landed);
    // The tip write landed, but the still-old parent name makes this child retryable.
    assert_branch_parent(&repo, "z-child", "feature", &landed);
    let recovery = &failed["next_steps"][0];
    assert_eq!(recovery["action"], "merge.retry");
    assert_eq!(recovery["invocation"]["stdin"]["input"]["into"], "main");
    fs::remove_file(lock).unwrap();
    fs::write(allow, "allow\n").unwrap();
    let output = merge_request_with_git(
        &repo,
        &recovery["invocation"]["stdin"]["input"],
        &path,
        &real_git,
    );
    assert!(output.status.success(), "{output:?}");
    let retried = assert_json_pure(&output);
    let effect = merge_effect(&retried, "reparent_children");
    assert_eq!(effect["attempted"], true);
    assert_eq!(effect["completed"], true);
    assert_eq!(
        effect["details"]["children"],
        serde_json::json!([
            {"branch": "z-child", "from": "feature", "to": "main"}
        ])
    );
    assert_eq!(
        merge_effect(&retried, "fast_forward_merge")["attempted"],
        false
    );
    assert_eq!(
        merge_effect(&retried, "pre_merge_hooks")["attempted"],
        false
    );
    assert_eq!(retried["result"]["outcome"], "removed");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), landed);
    assert_branch_parent(&repo, "z-child", "main", &landed);
    assert_eq!(
        fs::read_to_string(log).unwrap(),
        concat!(
            "branch.a-child.pando-parent-tip\n",
            "branch.a-child.pando-parent\n",
            "branch.z-child.pando-parent-tip\n",
            "branch.z-child.pando-parent\n",
            "branch.z-child.pando-parent\n"
        )
    );
    assert!(!repo.linked.exists());
    assert!(!journal.exists());
}

#[test]
fn lineage_contention_after_landing_preserves_exact_cleanup_retry() {
    let repo = Repository::new();
    let base = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_feature_change(&repo);
    git(&repo.main, ["branch", "feature-child", &base]);
    set_branch_parent(&repo, "feature-child", "feature", &base);
    let side = repo.add_worktree("side worktree", "side");
    let target = repo.add_worktree("target worktree", "target");
    commit_merge_file(&side, "side.txt", "side\n", "side change");
    let tip = git_output(&side, ["rev-parse", "HEAD"]);
    git(&repo.main, ["branch", "side-child", &tip]);
    set_branch_parent(&repo, "side-child", "side", &base);

    // Leave a completed landing whose child still needs its parent rewritten.
    let input = serde_json::json!({"into": "target", "no_rebase": true, "no_squash": true});
    let (_bin, path, real_git) = git_with_injection(
        "config",
        "--local",
        r#"if [ "$3" = '--replace-all' ] && [ "$4" = 'branch.side-child.pando-parent-tip' ]; then exit 91; fi"#,
    );
    let failed = bounded_json_request(
        &repo,
        &side,
        "merge",
        &input,
        &[("PATH", Path::new(&path)), ("REAL_GIT", &real_git)],
    );
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert_eq!(
        assert_json_pure(&failed)["error"]["code"],
        "merge.cleanup_failed"
    );
    assert_eq!(git_output(&target, ["rev-parse", "HEAD"]), tip);
    let journal = merge_journal_path(&repo);
    let saved = fs::read(&journal).unwrap();

    let ready = repo.temp.path().join("reparent-ready");
    let release = repo.temp.path().join("reparent-release");
    let (_bin, path, real_git) = git_pauses_before_parent_write("feature-child", &ready, &release);
    let (first, blocked) = thread::scope(|scope| {
        let first = scope.spawn(|| {
            bounded_json_request(
                &repo,
                &repo.linked,
                "merge",
                &serde_json::json!({"no_remove": true, "no_squash": true}),
                &[("PATH", Path::new(&path)), ("REAL_GIT", &real_git)],
            )
        });
        wait_for_git_pause(&ready);
        let blocked = bounded_json_request(&repo, &side, "merge", &input, &[]);
        fs::write(&release, "release\n").unwrap();
        (first.join().unwrap(), blocked)
    });
    assert!(first.status.success(), "{first:?}");
    assert_json_pure(&first);
    assert_eq!(blocked.status.code(), Some(1), "{blocked:?}");
    let blocked = assert_json_pure(&blocked);
    assert_eq!(blocked["error"]["code"], "merge.cleanup_failed");
    assert!(
        blocked["error"]["message"]
            .as_str()
            .unwrap()
            .contains("another Pando operation")
    );
    assert_eq!(blocked["context"]["phase"], "cleanup");
    assert_eq!(blocked["context"]["cleanup_pending"], true);
    assert_eq!(
        merge_effect(&blocked, "fast_forward_merge")["completed"],
        true
    );
    for action in [
        "pre_merge_hooks",
        "fast_forward_merge",
        "reparent_children",
        "pre_remove_hooks",
        "remove_worktree",
        "journal_cleanup",
    ] {
        assert_eq!(merge_effect(&blocked, action)["attempted"], false);
    }
    assert!(side.exists());
    assert_eq!(fs::read(&journal).unwrap(), saved);
    assert_branch_parent(&repo, "side-child", "side", &base);

    let next = &blocked["next_steps"][0];
    assert_eq!(next["action"], "merge.retry");
    let retry_input = &next["invocation"]["stdin"]["input"];
    assert_eq!(retry_input["into"], "target");
    assert_eq!(retry_input["no_rebase"], true);
    assert_eq!(retry_input["no_squash"], true);
    let retry = bounded_json_request(&repo, &side, "merge", retry_input, &[]);
    assert!(retry.status.success(), "{retry:?}");
    let retry = assert_json_pure(&retry);
    assert_eq!(retry["result"]["outcome"], "removed");
    assert_eq!(
        merge_effect(&retry, "fast_forward_merge")["attempted"],
        false
    );
    assert_eq!(merge_effect(&retry, "pre_merge_hooks")["attempted"], false);
    assert_eq!(merge_effect(&retry, "reparent_children")["completed"], true);
    assert_eq!(git_output(&target, ["rev-parse", "HEAD"]), tip);
    assert_branch_parent(&repo, "side-child", "target", &tip);
    assert!(!side.exists());
    assert!(!journal.exists());
}

#[test]
fn merge_retries_a_validated_candidate_after_lineage_contention_without_repeating_hooks() {
    for drift in [None, Some("source"), Some("target"), Some("hooks")] {
        let repo = Repository::new();
        let calls = repo.temp.path().join("validation-calls");
        let original_target = git_output(&repo.main, ["rev-parse", "HEAD"]);
        commit_feature_change(&repo);
        let candidate = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        write_ignored_local_config(
            &repo,
            &format!(
                "hooks:\n  pre-merge:\n    - command: printf x >> {}\n",
                shell_quote(&calls)
            ),
        );

        let state_dir = repo.main.join(".git/pando-state");
        fs::create_dir(&state_dir).unwrap();
        let lock = fs::File::create(state_dir.join("lineage.lock")).unwrap();
        fs2::FileExt::try_lock_exclusive(&lock).unwrap();
        let mut first = Command::cargo_bin("pando").unwrap();
        first
            .args(["merge", "--into", "main", "--no-squash", "--no-remove"])
            .current_dir(&repo.linked)
            .env("HOME", repo.temp.path())
            .env("XDG_CONFIG_HOME", repo.temp.path());
        let busy = run_pty_command(first, b"y\r");
        assert!(!busy.status.success(), "{}", busy.stderr);
        assert!(
            busy.stderr
                .contains("another Pando operation is updating branch lineage"),
            "{}",
            busy.stderr
        );
        assert_eq!(fs::read(&calls).unwrap(), b"x");
        assert_eq!(
            git_output(&repo.main, ["rev-parse", "HEAD"]),
            original_target
        );
        let journal = merge_journal_path(&repo);
        let saved = fs::read(&journal).unwrap();
        let checkpoint: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(checkpoint["validated_source"], candidate);
        assert_eq!(checkpoint["validated_target"], original_target);
        assert_eq!(checkpoint["cleanup_pending"], false);
        let input = serde_json::json!({"into": "main", "no_squash": true, "no_remove": true});
        if drift.is_none() {
            let still_busy = restack_request(&repo, &input);
            let value = assert_json_pure(&still_busy);
            assert_eq!(still_busy.status.code(), Some(1), "{value}");
            assert_eq!(value["error"]["code"], "merge.busy", "{value}");
            assert_eq!(merge_effect(&value, "pre_merge_hooks")["attempted"], false);
            assert_eq!(
                merge_effect(&value, "fast_forward_merge")["attempted"],
                false
            );
            assert_eq!(
                value["next_steps"][0]["invocation"]["stdin"]["input"]["into"],
                "main"
            );
            assert_eq!(fs::read(&journal).unwrap(), saved);
            assert_eq!(fs::read(&calls).unwrap(), b"x");
        }
        drop(lock);

        match drift {
            Some("source") => git(
                &repo.linked,
                ["commit", "--allow-empty", "-m", "source drift"],
            ),
            Some("target") => git(
                &repo.main,
                ["commit", "--allow-empty", "-m", "target drift"],
            ),
            Some("hooks") => {
                write_ignored_local_config(&repo, "hooks:\n  pre-merge:\n    - command: exit 23\n");
            }
            _ => {}
        }
        let target_before_retry = git_output(&repo.main, ["rev-parse", "HEAD"]);
        let result = restack_request(&repo, &input);
        let value = assert_json_pure(&result);
        if matches!(drift, Some("source" | "target")) {
            assert_eq!(result.status.code(), Some(1), "{value}");
            assert_eq!(value["error"]["code"], "merge.stale_plan", "{value}");
            assert_eq!(fs::read(journal).unwrap(), saved);
            assert_eq!(
                git_output(&repo.main, ["rev-parse", "HEAD"]),
                target_before_retry
            );
        } else {
            assert!(result.status.success(), "{value}");
            assert_eq!(merge_effect(&value, "pre_merge_hooks")["attempted"], false);
            assert_eq!(merge_effect(&value, "pre_merge_hooks")["completed"], true);
            assert_eq!(
                merge_effect(&value, "fast_forward_merge")["completed"],
                true
            );
            assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), candidate);
            assert!(!journal.exists());
        }
        assert_eq!(fs::read(&calls).unwrap(), b"x");
    }
}

#[test]
fn reparent_recovers_a_crash_after_fast_forward_with_v3_and_legacy_journals() {
    for version in [1, 2, 3] {
        let repo = Repository::new();
        let old_tip = git_output(&repo.main, ["rev-parse", "HEAD"]);
        commit_feature_change(&repo);
        let landed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        git(&repo.main, ["branch", "child", &landed]);
        set_branch_parent(&repo, "child", "feature", &old_tip);
        let input = serde_json::json!({"no_squash": true});
        let (_bin, path, real_git) = git_with_injection(
            "merge",
            "--ff-only",
            "\"$REAL_GIT\" \"$@\" || exit $?; kill -KILL \"$PPID\"; exit 91",
        );
        let killed = merge_request_with_git(&repo, &input, &path, &real_git);
        assert_eq!(killed.status.signal(), Some(libc::SIGKILL), "{killed:?}");
        assert!(
            killed.stdout.is_empty() && killed.stderr.is_empty(),
            "{killed:?}"
        );
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), landed);
        assert_branch_parent(&repo, "child", "feature", &old_tip);
        let journal_path = merge_journal_path(&repo);
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal["version"], 3);
        assert_eq!(journal["cleanup_pending"], false);
        assert_eq!(journal["validated_source"], landed);
        if version < 3 {
            journal["version"] = serde_json::json!(version);
            for field in [
                "into",
                "target_source",
                "rebase_upstream",
                "pre_rebase_source_tip",
            ] {
                journal.as_object_mut().unwrap().remove(field);
            }
            if version == 1 {
                journal["topic_path"] = journal["topic_path"]["display"].clone();
                journal["topic_identity"] = journal["topic_identity"]["display"].clone();
                journal["squashed"] = serde_json::json!(false);
            }
            fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
        }
        let output = restack_request(&repo, &input);
        assert!(output.status.success(), "V{version}: {output:?}");
        let result = assert_json_pure(&output);
        let effect = merge_effect(&result, "reparent_children");
        assert_eq!(effect["completed"], true, "V{version}");
        assert_eq!(
            effect["details"]["children"],
            serde_json::json!([
                {"branch": "child", "from": "feature", "to": "main"}
            ])
        );
        assert_eq!(
            merge_effect(&result, "fast_forward_merge")["attempted"],
            false
        );
        assert_eq!(merge_effect(&result, "pre_merge_hooks")["attempted"], false);
        assert_eq!(result["result"]["outcome"], "removed");
        assert_branch_parent(
            &repo,
            "child",
            "main",
            if version == 3 { &landed } else { &old_tip },
        );
        assert!(!repo.linked.exists());
        assert!(!journal_path.exists());
    }
}

#[test]
fn reparent_does_not_treat_a_cleanup_marker_as_integration_proof() {
    let repo = Repository::new();
    let old_tip = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_feature_change(&repo);
    let landed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    git(&repo.main, ["branch", "child", &landed]);
    set_branch_parent(&repo, "child", "feature", &old_tip);
    let input = serde_json::json!({"no_squash": true});
    let (_bin, path, real_git) = failing_git("merge", "--ff-only");
    let output = merge_request_with_git(&repo, &input, &path, &real_git);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "merge.execution_failed"
    );
    let journal = merge_journal_path(&repo);
    let mut state: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    state["cleanup_pending"] = serde_json::json!(true);
    state["validated_source"] = serde_json::Value::Null;
    let unproven = serde_json::to_vec(&state).unwrap();
    fs::write(&journal, &unproven).unwrap();

    let retry = restack_request(&repo, &input);
    assert_eq!(retry.status.code(), Some(1), "{retry:?}");
    assert_eq!(
        assert_json_pure(&retry)["error"]["code"],
        "merge.stale_plan"
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), old_tip);
    assert_branch_parent(&repo, "child", "feature", &old_tip);
    assert_eq!(fs::read(journal).unwrap(), unproven);
    assert!(repo.linked.exists());
}

#[test]
fn reparent_requires_the_exact_landed_target_before_cleanup_and_on_retry() {
    let repo = Repository::new();
    let old_tip = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_feature_change(&repo);
    let landed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    git(&repo.main, ["branch", "child", &landed]);
    set_branch_parent(&repo, "child", "feature", &old_tip);
    let input = serde_json::json!({"no_remove": true, "no_squash": true});
    // The Git command reports success, but the candidate is merely an ancestor
    // of the now-advanced target, which isn't enough to authorize reparenting.
    let (_bin, path, real_git) = git_with_injection(
        "merge",
        "--ff-only",
        "\"$REAL_GIT\" \"$@\" || exit $?; \"$REAL_GIT\" commit --allow-empty -m 'target drift'; exit $?",
    );
    let output = merge_request_with_git(&repo, &input, &path, &real_git);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let failed = assert_json_pure(&output);
    assert_eq!(failed["error"]["code"], "merge.stale_plan");
    assert_eq!(failed["context"]["phase"], "cleanup");
    assert_eq!(
        merge_effect(&failed, "reparent_children")["attempted"],
        false
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), landed);
    assert_branch_parent(&repo, "child", "feature", &old_tip);
    let journal = merge_journal_path(&repo);
    let saved = fs::read(&journal).unwrap();

    // A rewind all the way to the pre-validation target must not rerun the
    // merge even though the topic would be fast-forwardable onto it again.
    git(&repo.main, ["reset", "--hard", &old_tip]);
    let retry = restack_request(&repo, &input);
    assert_eq!(retry.status.code(), Some(1), "{retry:?}");
    assert_eq!(
        assert_json_pure(&retry)["error"]["code"],
        "merge.stale_plan"
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), old_tip);
    assert_branch_parent(&repo, "child", "feature", &old_tip);
    assert_eq!(fs::read(journal).unwrap(), saved);
    assert!(repo.linked.exists());
}

#[test]
fn reparent_blocks_a_new_cycle_after_fast_forward_until_exact_retry_is_safe() {
    let repo = Repository::new();
    let old_tip = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_feature_change(&repo);
    let landed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    git(&repo.main, ["branch", "child", &landed]);
    set_branch_parent(&repo, "child", "feature", &old_tip);
    let input = serde_json::json!({"into": "main", "no_squash": true});
    // Simulate a native Git writer changing the target's parent after the FF.
    let (_bin, path, real_git) = git_with_injection(
        "merge",
        "--ff-only",
        r#""$REAL_GIT" "$@" || exit $?
        "$REAL_GIT" config --local branch.main.pando-parent child
        exit $?"#,
    );
    let output = merge_request_with_git(&repo, &input, &path, &real_git);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let failed = assert_json_pure(&output);
    assert_eq!(failed["error"]["code"], "merge.stale_plan");
    assert_eq!(failed["context"]["phase"], "cleanup");
    assert_eq!(
        merge_effect(&failed, "fast_forward_merge")["completed"],
        true
    );
    assert_eq!(
        merge_effect(&failed, "reparent_children")["attempted"],
        false
    );
    let journal = merge_journal_path(&repo);
    let saved = fs::read(&journal).unwrap();
    for (request, code) in [
        (
            serde_json::json!({"no_squash": true}),
            "merge.policy_conflict",
        ),
        (input.clone(), "merge.target_descendant"),
    ] {
        let retry = restack_request(&repo, &request);
        assert_eq!(retry.status.code(), Some(1), "{retry:?}");
        assert_eq!(assert_json_pure(&retry)["error"]["code"], code);
        assert_eq!(fs::read(&journal).unwrap(), saved);
        assert_branch_parent(&repo, "child", "feature", &old_tip);
        assert!(repo.linked.exists());
    }
    git(
        &repo.main,
        ["config", "--local", "--unset", "branch.main.pando-parent"],
    );
    let output = restack_request(&repo, &input);
    assert!(output.status.success(), "{output:?}");
    let retried = assert_json_pure(&output);
    assert_eq!(retried["result"]["outcome"], "removed");
    assert_eq!(
        merge_effect(&retried, "pre_merge_hooks")["attempted"],
        false
    );
    assert_eq!(
        merge_effect(&retried, "fast_forward_merge")["attempted"],
        false
    );
    assert_eq!(
        merge_effect(&retried, "reparent_children")["completed"],
        true
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), landed);
    assert_branch_parent(&repo, "child", "main", &landed);
    assert!(!journal.exists());
}

#[test]
fn restack_replays_only_the_childs_commits_onto_an_amended_parent() {
    let (repo, upstream, target) = restack_fixture(false);
    let merged = restack_request(&repo, &serde_json::json!({}));
    assert!(merged.status.success(), "{merged:?}");
    let result = assert_json_pure(&merged);
    assert_eq!(result["context"]["initial"]["rebase_upstream"], upstream);
    assert_eq!(result["context"]["initial"]["parent_branch"], "main");
    assert_eq!(result["result"]["outcome"], "removed");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "child changes"
    );
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "amended parent\n"
    );
    assert_eq!(
        fs::read_to_string(repo.main.join("child.txt")).unwrap(),
        "child\n"
    );
}

#[test]
fn restack_keeps_flat_pinned_picks_despite_inherited_rebase_settings() {
    for setting in ["rebase.updateRefs", "rebase.rebaseMerges"] {
        let (repo, _, target) = restack_fixture(false);
        let first = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        git(&repo.linked, ["branch", "unrelated", &first]);
        git(&repo.linked, ["config", setting, "true"]);
        commit_merge_file(
            &repo.linked,
            "README.md",
            "child edit\n",
            "conflicting pick",
        );

        let input = serde_json::json!({"no_squash": true, "no_remove": true});
        let failed = restack_request(&repo, &input);
        assert_eq!(failed.status.code(), Some(1));
        let failed = assert_json_pure(&failed);
        assert_eq!(
            failed["error"]["code"], "merge.rebase_conflict",
            "{setting}: {failed}"
        );
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);

        fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
        git(&repo.linked, ["add", "README.md"]);
        let retried = restack_request(&repo, &input);
        let outcome = assert_json_pure(&retried);
        assert!(retried.status.success(), "{setting}: {outcome}");
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD~2"]), target);
        assert_eq!(git_output(&repo.main, ["rev-parse", "unrelated"]), first);
    }
}

#[test]
fn restack_refuses_a_diverged_parent_tip_without_mutation() {
    let repo = Repository::new();
    commit_merge_file(&repo.main, "README.md", "parent\n", "parent edits");
    let parent = git_output(&repo.main, ["rev-parse", "HEAD"]);
    commit_merge_file(&repo.linked, "child.txt", "child\n", "child changes");
    let child = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let worktrees = git_output(&repo.main, ["worktree", "list", "--porcelain"]);
    for tip in [
        &parent,
        &"1234567890123456789012345678901234567890".to_owned(),
    ] {
        record_feature_parent(&repo, "main", tip);
        let failed = json_command_with_env(
            &repo.linked,
            &["merge", "--no-squash", "--output", "json"],
            None,
            &[
                ("HOME", repo.temp.path()),
                ("XDG_CONFIG_HOME", repo.temp.path()),
            ],
        );
        assert_eq!(failed.status.code(), Some(1));
        let value = assert_json_pure(&failed);
        assert_eq!(
            value["error"]["code"], "merge.parent_tip_diverged",
            "{value}"
        );
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains(tip) && message.contains("rebase the topic manually"));
        assert!(message.contains("git config --local --unset-all 'branch.feature.pando-parent'"));
        assert_eq!(value["effects"], serde_json::json!([]));
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), parent);
        assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), child);
        assert_eq!(
            git_output(&repo.main, ["worktree", "list", "--porcelain"]),
            worktrees
        );
        assert_eq!(git_output(&repo.linked, ["status", "--porcelain"]), "");
        assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
    }
}

fn restack_fixture(conflict: bool) -> (Repository, String, String) {
    let repo = Repository::new();
    commit_merge_file(&repo.main, "README.md", "old parent\n", "original parent");
    let upstream = git_output(&repo.main, ["rev-parse", "HEAD"]);
    git(&repo.linked, ["reset", "--hard", &upstream]);
    record_feature_parent(&repo, "main", &upstream);
    if conflict {
        commit_merge_file(&repo.linked, "README.md", "child edit\n", "child changes");
    } else {
        commit_merge_file(&repo.linked, "child.txt", "child\n", "child changes");
    }
    fs::write(repo.main.join("README.md"), "amended parent\n").unwrap();
    git(&repo.main, ["commit", "-am", "amended parent", "--amend"]);
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
    (repo, upstream, target)
}

fn restack_request(repo: &Repository, input: &serde_json::Value) -> std::process::Output {
    json_command_with_env(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&serde_json::json!({"schema_version": 1, "input": input})),
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    )
}

fn merge_effect<'a>(value: &'a serde_json::Value, action: &str) -> &'a serde_json::Value {
    value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == action)
        .unwrap()
}

fn merge_journal_path(repo: &Repository) -> PathBuf {
    fs::read_dir(repo.main.join(".git/pando-state/lifecycle"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

#[test]
fn restack_conflict_retries_the_pinned_upstream_after_parent_record_changes() {
    let (repo, upstream, target) = restack_fixture(true);
    let input = serde_json::json!({"into": "main", "no_remove": true});
    let failed = restack_request(&repo, &input);
    assert_eq!(failed.status.code(), Some(1));
    let failure = assert_json_pure(&failed);
    assert_eq!(
        failure["error"]["code"], "merge.rebase_conflict",
        "{failure}"
    );
    assert_eq!(failure["context"]["rebase_upstream"], upstream);
    assert_eq!(failure["context"]["phase"], "rebase");
    assert_eq!(merge_effect(&failure, "journal")["completed"], true);
    assert_eq!(merge_effect(&failure, "rebase")["attempted"], true);
    assert_eq!(merge_effect(&failure, "rebase")["completed"], false);
    assert_eq!(
        merge_effect(&failure, "fast_forward_merge")["attempted"],
        false
    );
    let recovery = &failure["next_steps"][0];
    assert_eq!(recovery["action"], "merge.retry");
    assert_eq!(
        recovery["invocation"]["argv"],
        serde_json::json!(["pando", "merge", "--input-output", "json"])
    );
    assert_eq!(recovery["invocation"]["stdin"]["input"]["into"], "main");
    assert_eq!(recovery["invocation"]["stdin"]["input"]["no_remove"], true);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);

    record_feature_parent(&repo, "deleted-parent", &target);
    fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    let retried = restack_request(&repo, &recovery["invocation"]["stdin"]["input"]);
    assert!(retried.status.success(), "{retried:?}");
    let completed = assert_json_pure(&retried);
    assert_eq!(completed["context"]["initial"]["target_source"], "journal");
    assert_eq!(completed["context"]["initial"]["rebase_upstream"], upstream);
    assert_eq!(merge_effect(&completed, "journal")["attempted"], false);
    assert_eq!(merge_effect(&completed, "rebase")["completed"], true);
    assert_eq!(
        merge_effect(&completed, "journal_cleanup")["completed"],
        true
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "child changes"
    );
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "resolved child\n"
    );
    assert!(repo.linked.exists());
}

fn edit_restack_todo(repo: &Repository, script: &str) {
    let editor = repo.temp.path().join("sequence-editor");
    fs::write(&editor, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).unwrap();
    let edited = Command::new("git")
        .args(["rebase", "--edit-todo"])
        .current_dir(&repo.linked)
        .env("GIT_SEQUENCE_EDITOR", shell_quote(&editor))
        .output()
        .unwrap();
    assert!(edited.status.success(), "{edited:?}");
}

fn restack_git_path(repo: &Repository, name: &str) -> PathBuf {
    repo.linked
        .join(git_output(&repo.linked, ["rev-parse", "--git-path", name]))
}

#[test]
fn restack_conflict_retry_refuses_an_old_parent_added_to_the_todo() {
    let (repo, upstream, _) = restack_fixture(true);
    commit_merge_file(&repo.linked, "child.txt", "child\n", "second child");
    let input = serde_json::json!({"no_remove": true, "no_squash": true});
    let failed = restack_request(&repo, &input);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&failed)["error"]["code"],
        "merge.rebase_conflict"
    );
    // With this resolution, replaying the old parent after the child applies
    // cleanly. A second conflict would mask the wrong history landing.
    fs::write(repo.linked.join("README.md"), "initial\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    edit_restack_todo(
        &repo,
        &format!("printf '\\npick %s old parent\\n' '{upstream}' >> \"$1\""),
    );

    let refs = git_output(&repo.main, ["show-ref"]);
    let worktrees = git_output(&repo.main, ["worktree", "list", "--porcelain"]);
    let staged = git_output(&repo.linked, ["diff", "--cached", "--binary"]);
    let reflog = git_output(&repo.linked, ["reflog", "-1", "HEAD"]);
    let todo = restack_git_path(&repo, "rebase-merge/git-rebase-todo");
    let pending = fs::read(&todo).unwrap();

    assert_stale_restack_retry(&repo, &input);

    assert_eq!(git_output(&repo.main, ["show-ref"]), refs);
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        worktrees
    );
    assert_eq!(
        git_output(&repo.linked, ["diff", "--cached", "--binary"]),
        staged
    );
    assert_eq!(git_output(&repo.linked, ["reflog", "-1", "HEAD"]), reflog);
    assert_eq!(fs::read(todo).unwrap(), pending);
}

#[test]
fn restack_conflict_retry_refuses_other_changes_to_the_pending_picks() {
    for script in [
        // Reorder the picks, omit a pick, or change an operation without
        // changing the operands. None is part of resolving the conflict.
        r#"awk '$1 == "pick" { a[++n] = $0 } END { for (; n; n--) print a[n] }' "$1" > "$1.new""#,
        r#"awk '$1 == "pick" && ++n > 1' "$1" > "$1.new""#,
        r#"awk '$1 == "pick" { sub(/^pick/, "reword"); print }' "$1" > "$1.new""#,
    ] {
        let (repo, _, _) = restack_fixture(true);
        git(&repo.main, ["config", "rebase.abbreviateCommands", "false"]);
        git(
            &repo.main,
            ["config", "rebase.missingCommitsCheck", "ignore"],
        );
        commit_merge_file(&repo.linked, "second.txt", "second\n", "second child");
        commit_merge_file(&repo.linked, "third.txt", "third\n", "third child");
        let input = serde_json::json!({"no_remove": true, "no_squash": true});
        let failed = restack_request(&repo, &input);
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(
            assert_json_pure(&failed)["error"]["code"],
            "merge.rebase_conflict"
        );
        fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
        git(&repo.linked, ["add", "README.md"]);
        edit_restack_todo(&repo, &format!("{script} && mv \"$1.new\" \"$1\""));

        assert_stale_restack_retry(&repo, &input);
    }
}

#[test]
fn restack_retry_continues_at_a_later_conflict_with_abbreviated_picks() {
    let (repo, _, target) = restack_fixture(true);
    git(&repo.main, ["config", "rebase.abbreviateCommands", "true"]);
    commit_merge_file(&repo.linked, "README.md", "second child\n", "second child");
    commit_merge_file(&repo.linked, "third.txt", "third\n", "third child");
    let third = git_output(&repo.linked, ["rev-parse", "--short", "HEAD"]);
    let input = serde_json::json!({"no_remove": true, "no_squash": true});
    for resolution in ["resolved first\n", "resolved second\n"] {
        let failed = restack_request(&repo, &input);
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(
            assert_json_pure(&failed)["error"]["code"],
            "merge.rebase_conflict"
        );
        fs::write(repo.linked.join("README.md"), resolution).unwrap();
        git(&repo.linked, ["add", "README.md"]);
    }
    // Exercise the on-disk spelling too: --edit-todo on recent Git expands
    // abbreviated object IDs before writing the file back.
    fs::write(
        restack_git_path(&repo, "rebase-merge/git-rebase-todo"),
        format!("# unchanged replay\np {third} different display text\n"),
    )
    .unwrap();
    let retried = restack_request(&repo, &input);
    assert!(retried.status.success(), "{retried:?}");
    assert_eq!(
        merge_effect(&assert_json_pure(&retried), "rebase")["completed"],
        true
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["log", "--format=%s", &format!("{target}..HEAD")]
        ),
        "third child\nsecond child\nchild changes"
    );
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "resolved second\n"
    );
}

#[test]
fn restack_retry_after_a_pick_becomes_empty_preserves_the_pinned_replay() {
    for no_squash in [true, false] {
        let repo = Repository::new();
        commit_merge_file(&repo.main, "README.md", "old parent\n", "original parent");
        let upstream = git_output(&repo.main, ["rev-parse", "HEAD"]);
        git(&repo.linked, ["reset", "--hard", &upstream]);
        record_feature_parent(&repo, "main", &upstream);
        commit_merge_file(
            &repo.linked,
            "shared.txt",
            "already applied\n",
            "shared change",
        );
        let first = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        git(&repo.linked, ["branch", "unrelated", &first]);
        commit_merge_file(
            &repo.linked,
            "README.md",
            "child edit\n",
            "conflicting child",
        );
        fs::write(repo.main.join("README.md"), "rewritten parent\n").unwrap();
        fs::write(repo.main.join("shared.txt"), "already applied\n").unwrap();
        git(&repo.main, ["add", "README.md", "shared.txt"]);
        git(&repo.main, ["commit", "--amend", "-m", "rewritten parent"]);
        git(&repo.main, ["config", "rebase.updateRefs", "true"]);
        let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
        let prompt = repo.temp.path().join("squash-prompt.txt");
        squash_generator_config(repo.temp.path(), &prompt);

        let input = serde_json::json!({"no_remove": true, "no_squash": no_squash});
        let failed = restack_request(&repo, &input);
        assert_eq!(failed.status.code(), Some(1));
        let failure = assert_json_pure(&failed);
        assert_eq!(
            failure["error"]["code"], "merge.rebase_conflict",
            "{failure}"
        );
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);
        assert!(!prompt.exists());

        fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
        git(&repo.linked, ["add", "README.md"]);
        let recovery = &failure["next_steps"][0];
        assert_eq!(recovery["action"], "merge.retry");
        assert_eq!(recovery["invocation"]["stdin"]["input"]["no_remove"], true);
        assert_eq!(
            recovery["invocation"]["stdin"]["input"]["no_squash"],
            no_squash
        );
        let retried = restack_request(&repo, &recovery["invocation"]["stdin"]["input"]);
        let result = assert_json_pure(&retried);
        assert!(retried.status.success(), "{result}");
        assert_eq!(merge_effect(&result, "rebase")["completed"], true);
        assert_eq!(git_output(&repo.main, ["rev-parse", "unrelated"]), first);
        assert_eq!(
            fs::read_to_string(repo.main.join("README.md")).unwrap(),
            "resolved child\n"
        );
        assert_eq!(
            fs::read_to_string(repo.main.join("shared.txt")).unwrap(),
            "already applied\n"
        );
        if no_squash {
            assert!(!prompt.exists());
            assert_eq!(
                git_output(
                    &repo.main,
                    ["log", "--format=%s", &format!("{target}..HEAD")]
                ),
                "conflicting child\nshared change"
            );
            assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^^"]), target);
            assert_eq!(
                git_output(&repo.main, ["rev-parse", "HEAD~2^{tree}"]),
                git_output(&repo.main, ["rev-parse", "HEAD~1^{tree}"])
            );
        } else {
            assert_eq!(merge_effect(&result, "squash")["completed"], true);
            assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
            let prompt = fs::read_to_string(prompt).unwrap();
            assert!(prompt.contains("shared change") && prompt.contains("conflicting child"));
        }
    }
}

#[test]
fn restack_conflict_retry_refuses_a_pick_skipped_before_a_later_conflict() {
    let (repo, _, _) = restack_fixture(true);
    commit_merge_file(&repo.linked, "README.md", "second child\n", "second child");
    let input = serde_json::json!({"no_remove": true, "no_squash": true});
    let failed = restack_request(&repo, &input);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&failed)["error"]["code"],
        "merge.rebase_conflict"
    );

    // Native skip can advance the stop without moving HEAD or changing its
    // tagged reflog; the skipped pick continues to appear in Git's done list.
    let reflog = git_output(&repo.linked, ["reflog", "-1", "HEAD"]);
    let stopped = git_output(&repo.linked, ["rev-parse", "REBASE_HEAD"]);
    let skipped = Command::new("git")
        .args(["rebase", "--skip"])
        .current_dir(&repo.linked)
        .env("GIT_EDITOR", "true")
        .output()
        .unwrap();
    assert!(!skipped.status.success(), "{skipped:?}");
    assert_ne!(
        git_output(&repo.linked, ["rev-parse", "REBASE_HEAD"]),
        stopped
    );
    assert_eq!(git_output(&repo.linked, ["reflog", "-1", "HEAD"]), reflog);
    fs::write(repo.linked.join("README.md"), "resolved second\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_conflict_retry_refuses_an_in_flight_legacy_apply_replay() {
    let (repo, _, _) = restack_fixture(true);
    // Start a journaled restack with the previous Git invocation, which
    // honored rebase.backend=apply. Leave its genuine worktree state intact.
    git(&repo.main, ["config", "rebase.backend", "apply"]);
    let (_bin, path, real_git) = git_with_injection(
        "rebase",
        "--onto",
        r#"exec "$REAL_GIT" rebase --onto "$5" "$6""#,
    );
    let input = serde_json::json!({"no_remove": true});
    let failed = merge_request_with_git(&repo, &input, &path, &real_git);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&failed)["error"]["code"],
        "merge.rebase_conflict"
    );
    assert!(restack_git_path(&repo, "rebase-apply").is_dir());
    fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_conflict_retry_refuses_parent_drift_before_continuing() {
    let (repo, _, _) = restack_fixture(true);
    let input = serde_json::json!({"no_remove": true});
    let failed = restack_request(&repo, &input);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&failed)["error"]["code"],
        "merge.rebase_conflict"
    );
    fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    commit_merge_file(&repo.main, "new-target.txt", "new\n", "parent advanced");

    assert_stale_restack_retry(&repo, &input);
}

fn kill_during_rebase(
    repo: &Repository,
    input: &serde_json::Value,
    second_arg: &str,
    after_replay: bool,
) {
    let injection = if after_replay {
        "\"$REAL_GIT\" \"$@\" || exit $?; kill -KILL \"$PPID\"; exit 91"
    } else {
        "kill -KILL \"$PPID\"; exit 91"
    };
    let (_bin, path, real_git) = git_with_injection("rebase", second_arg, injection);
    let killed = merge_request_with_git(repo, input, &path, &real_git);
    assert_eq!(killed.status.signal(), Some(libc::SIGKILL), "{killed:?}");
    assert!(
        killed.stdout.is_empty() && killed.stderr.is_empty(),
        "{killed:?}"
    );
}

#[test]
fn restack_retry_after_kill_before_replay_refuses_an_advanced_target() {
    let (repo, _, _) = restack_fixture(false);
    let input = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &input, "--onto", false);
    commit_merge_file(&repo.main, "new-target.txt", "new\n", "parent advanced");

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_retry_does_not_adopt_a_manual_rebase_with_the_wrong_upstream() {
    let (repo, upstream, target) = restack_fixture(false);
    let input = serde_json::json!({"no_remove": true, "no_squash": true});
    kill_during_rebase(&repo, &input, "--onto", false);

    // Same original source and onto, but this replays the old parent's commit.
    let source = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let wrong_upstream = git_output(&repo.linked, ["rev-parse", &format!("{upstream}^")]);
    let manual = Command::new("git")
        .args(["rebase", "--onto", &target, &wrong_upstream])
        .current_dir(&repo.linked)
        .output()
        .unwrap();
    assert!(!manual.status.success(), "{manual:?}");
    assert_eq!(git_output(&repo.linked, ["rev-parse", "ORIG_HEAD"]), source);
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), target);
    fs::write(repo.linked.join("README.md"), "old parent replayed\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_retry_after_kill_before_replay_does_not_land_a_replacement_topic() {
    let (repo, _, target) = restack_fixture(false);
    let input = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &input, "--onto", false);

    git(&repo.linked, ["reset", "--hard", &target]);
    commit_merge_file(
        &repo.linked,
        "replacement.txt",
        "wrong\n",
        "unrelated replacement",
    );

    assert_stale_restack_retry(&repo, &input);
}

fn assert_stale_restack_retry(repo: &Repository, input: &serde_json::Value) {
    let journal = merge_journal_path(repo);
    let pinned = fs::read(&journal).unwrap();
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let head = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let source = git_output(&repo.linked, ["rev-parse", "refs/heads/feature"]);
    let status = git_output(&repo.linked, ["status", "--porcelain"]);

    let retried = restack_request(repo, input);
    assert_eq!(retried.status.code(), Some(1), "{retried:?}");
    let value = assert_json_pure(&retried);
    assert_eq!(value["error"]["code"], "merge.stale_plan", "{value}");
    assert_eq!(value["effects"], serde_json::json!([]));
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), head);
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "refs/heads/feature"]),
        source
    );
    assert_eq!(git_output(&repo.linked, ["status", "--porcelain"]), status);
    assert_eq!(fs::read(journal).unwrap(), pinned);
}

fn merge_request_with_git(
    repo: &Repository,
    input: &serde_json::Value,
    path: &str,
    real_git: &Path,
) -> std::process::Output {
    json_command_with_env(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&serde_json::json!({"schema_version": 1, "input": input})),
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
            ("PATH", Path::new(path)),
            ("REAL_GIT", real_git),
        ],
    )
}

#[test]
fn restack_retry_does_not_treat_an_amended_unrebased_topic_as_replayed() {
    let (repo, _, _) = restack_fixture(false);
    git(&repo.main, ["reset", "--hard", "HEAD^"]);
    let input = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &input, "--onto", false);
    git(
        &repo.linked,
        ["commit", "--amend", "-m", "new child subject"],
    );

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_retry_before_replay_uses_the_journaled_upstream() {
    let (repo, upstream, target) = restack_fixture(false);
    let request = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &request, "--onto", false);
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD^"]), upstream);

    // Replanning against this record would refuse the original child as diverged.
    record_feature_parent(&repo, "main", &target);
    let retried = restack_request(&repo, &request);
    assert!(retried.status.success(), "{retried:?}");
    let result = assert_json_pure(&retried);
    assert_eq!(result["context"]["initial"]["rebase_upstream"], upstream);
    assert_eq!(merge_effect(&result, "rebase")["completed"], true);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "child changes"
    );
}

#[test]
fn restack_retry_after_replay_does_not_restore_a_rewound_parents_commits() {
    let (repo, upstream, _) = restack_fixture(false);
    git(&repo.main, ["reset", "--hard", "HEAD^"]);
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let request = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &request, "--onto", true);
    let replayed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD^"]), target);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);

    let retried = restack_request(&repo, &request);
    assert!(retried.status.success(), "{retried:?}");
    let result = assert_json_pure(&retried);
    assert_eq!(result["context"]["initial"]["rebase_upstream"], upstream);
    assert_eq!(merge_effect(&result, "rebase")["attempted"], false);
    assert_eq!(
        merge_effect(&result, "fast_forward_merge")["completed"],
        true
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), replayed);
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "initial\n"
    );
}

#[test]
fn restack_does_not_land_a_changed_result_of_a_proven_replay() {
    let (repo, _, _) = restack_fixture(false);
    let input = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &input, "--onto", true);
    commit_merge_file(&repo.linked, "extra.txt", "extra\n", "post-replay edit");

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_retry_does_not_replay_again_after_a_completed_replay_is_reset() {
    let (repo, _, _) = restack_fixture(false);
    let input = serde_json::json!({"no_remove": true});
    let original = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    kill_during_rebase(&repo, &input, "--onto", true);
    git(&repo.linked, ["reset", "--hard", &original]);

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_retry_recovers_a_completed_continue_without_replaying_or_replacing_hooks() {
    for backend in ["merge", "apply"] {
        let (repo, upstream, target) = restack_fixture(true);
        git(&repo.main, ["config", "rebase.backend", backend]);
        let hooks = repo.main.join(".git/hooks");
        git(
            &repo.main,
            ["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        let hook = hooks.join("post-rewrite");
        let marker = repo.temp.path().join("rewrites");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$1\" >> {}\n",
                shell_quote(&marker)
            ),
        )
        .unwrap();
        fs::set_permissions(hook, fs::Permissions::from_mode(0o755)).unwrap();

        let input = serde_json::json!({"no_remove": true});
        let failed = restack_request(&repo, &input);
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(
            assert_json_pure(&failed)["error"]["code"],
            "merge.rebase_conflict"
        );
        assert!(
            restack_git_path(&repo, "rebase-merge").is_dir(),
            "{backend}"
        );
        record_feature_parent(&repo, "deleted-parent", &target);
        fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
        git(&repo.linked, ["add", "README.md"]);

        kill_during_rebase(&repo, &input, "--continue", false);
        assert!(!marker.exists());
        kill_during_rebase(&repo, &input, "--continue", true);
        let replayed = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);

        let retried = restack_request(&repo, &input);
        assert!(retried.status.success(), "{backend}: {retried:?}");
        let result = assert_json_pure(&retried);
        assert_eq!(result["context"]["initial"]["rebase_upstream"], upstream);
        assert_eq!(merge_effect(&result, "rebase")["attempted"], false);
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), replayed);
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
        assert_eq!(
            fs::read_to_string(repo.main.join("README.md")).unwrap(),
            "resolved child\n"
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "rebase\n");
    }
}

#[test]
fn restack_retry_does_not_infer_completion_from_a_manual_continue() {
    let (repo, _, _) = restack_fixture(true);
    let input = serde_json::json!({"no_remove": true});
    let failed = restack_request(&repo, &input);
    assert_eq!(failed.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&failed)["error"]["code"],
        "merge.rebase_conflict"
    );
    fs::write(repo.linked.join("README.md"), "resolved child\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    let continued = Command::new("git")
        .args(["rebase", "--continue"])
        .current_dir(&repo.linked)
        .env("GIT_EDITOR", "true")
        .output()
        .unwrap();
    assert!(continued.status.success(), "{continued:?}");

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_retry_refuses_an_older_v3_journal_without_a_pinned_target_commit() {
    let (repo, _, _) = restack_fixture(false);
    let input = serde_json::json!({"no_remove": true});
    kill_during_rebase(&repo, &input, "--onto", false);
    let path = merge_journal_path(&repo);
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(journal["version"], 3);
    journal.as_object_mut().unwrap().remove("restack").unwrap();
    fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();

    assert_stale_restack_retry(&repo, &input);
}

#[test]
fn restack_dry_run_previews_only_child_commits_without_mutating() {
    let (repo, upstream, target) = restack_fixture(false);
    commit_merge_file(
        &repo.linked,
        "more.txt",
        "another child change\n",
        "another child change",
    );
    let child = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let config = repo.main.join(".git/config");
    let before = fs::read(&config).unwrap();
    let worktrees = git_output(&repo.main, ["worktree", "list", "--porcelain"]);
    let prompt = repo.temp.path().join("squash-prompt.txt");
    squash_generator_config(repo.temp.path(), &prompt);

    let preview = restack_request(&repo, &serde_json::json!({"dry_run": true}));
    assert!(preview.status.success(), "{preview:?}");
    let value = assert_json_pure(&preview);
    assert_eq!(value["result"]["outcome"], "dry_run");
    assert_eq!(value["context"]["rebase_upstream"], upstream);
    assert_eq!(value["context"]["squash_commits"], 2);
    assert_eq!(merge_effect(&value, "squash")["details"]["commits"], 2);
    assert!(
        value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|effect| effect["attempted"] == false)
    );

    let mut human = Command::cargo_bin("pando").unwrap();
    human
        .args(["merge", "--dry-run"])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path());
    let human = run_pty_command(human, b"");
    assert!(human.status.success(), "{}", human.stderr);
    assert_eq!(human.stdout, "");
    assert!(
        human
            .stderr
            .contains(&format!("Restack upstream: {upstream}")),
        "{}",
        human.stderr
    );
    assert!(
        human.stderr.contains("Would squash 2 commits"),
        "{}",
        human.stderr
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), child);
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        worktrees
    );
    assert_eq!(fs::read(config).unwrap(), before);
    assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
    assert!(!prompt.exists());

    let merged = restack_request(&repo, &serde_json::json!({}));
    assert!(merged.status.success(), "{merged:?}");
    let value = assert_json_pure(&merged);
    assert_eq!(merge_effect(&value, "squash")["completed"], true);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
    let prompt = fs::read_to_string(prompt).unwrap();
    assert!(prompt.contains("child changes") && prompt.contains("another child change"));
    assert!(!prompt.contains("original parent") && !prompt.contains("amended parent"));
}

#[test]
fn restack_into_grandparent_keeps_the_unlanded_parents_commits() {
    let repo = Repository::new();
    let parent = repo.add_worktree("parent", "parent");
    commit_merge_file(
        &parent,
        "parent.txt",
        "unlanded\n",
        "unlanded parent change",
    );
    let tip = git_output(&parent, ["rev-parse", "HEAD"]);
    git(&repo.linked, ["reset", "--hard", &tip]);
    record_feature_parent(&repo, "parent", &tip);
    commit_merge_file(&repo.linked, "child.txt", "child\n", "child changes");
    commit_merge_file(
        &repo.main,
        "grandparent.txt",
        "grandparent\n",
        "advance grandparent",
    );
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let original_child = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    git(
        &repo.linked,
        ["branch", "ordinary-rebase-ref", &original_child],
    );
    git(&repo.linked, ["config", "rebase.updateRefs", "true"]);

    let merged = restack_request(
        &repo,
        &serde_json::json!({"into": "main", "no_squash": true}),
    );
    assert!(merged.status.success(), "{merged:?}");
    let value = assert_json_pure(&merged);
    assert_eq!(value["context"]["initial"]["parent_branch"], "parent");
    assert!(value["context"]["initial"].get("rebase_upstream").is_none());
    assert_eq!(merge_effect(&value, "rebase")["completed"], true);
    assert_eq!(
        git_output(&repo.main, ["log", "-2", "--format=%s"]),
        "child changes\nunlanded parent change"
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^^"]), target);
    assert_eq!(git_output(&parent, ["rev-parse", "HEAD"]), tip);
    assert_ne!(
        git_output(&repo.main, ["rev-parse", "HEAD"]),
        original_child
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "ordinary-rebase-ref"]),
        git_output(&repo.main, ["rev-parse", "HEAD"])
    );
}

#[test]
fn restack_legacy_journals_resume_with_an_ordinary_rebase() {
    for version in [1, 2, 3] {
        let repo = Repository::new();
        commit_merge_file(
            &repo.linked,
            "parent.txt",
            "old parent\n",
            "original parent",
        );
        let parent_tip = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        commit_merge_file(&repo.linked, "child.txt", "child\n", "child changes");
        commit_merge_file(&repo.main, "target.txt", "new parent\n", "amended parent");
        let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
        let input = serde_json::json!({"no_squash": true, "no_remove": true});
        let (_bin, path, real_git) = failing_git("rebase", "main");
        let initial = merge_request_with_git(&repo, &input, &path, &real_git);
        assert_eq!(initial.status.code(), Some(1));
        assert_eq!(
            assert_json_pure(&initial)["error"]["code"],
            "merge.rebase_conflict"
        );
        let journal_path = merge_journal_path(&repo);
        let mut journal: serde_json::Value =
            serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal["version"], 3);
        journal["version"] = serde_json::json!(version);
        if version < 3 {
            for field in [
                "into",
                "target_source",
                "rebase_upstream",
                "pre_rebase_source_tip",
            ] {
                journal.as_object_mut().unwrap().remove(field);
            }
        }
        if version == 1 {
            journal["topic_path"] = journal["topic_path"]["display"].clone();
            journal["topic_identity"] = journal["topic_identity"]["display"].clone();
            journal["squashed"] = serde_json::json!(false);
        }
        fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
        record_feature_parent(&repo, "main", &parent_tip);

        let merged = restack_request(&repo, &input);
        assert!(merged.status.success(), "V{version}: {merged:?}");
        let value = assert_json_pure(&merged);
        assert_eq!(value["context"]["initial"]["target_source"], "journal");
        assert!(value["context"]["initial"].get("rebase_upstream").is_none());
        assert_eq!(merge_effect(&value, "rebase")["completed"], true);
        assert_eq!(
            git_output(&repo.main, ["log", "-2", "--format=%s"]),
            "child changes\noriginal parent"
        );
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^^"]), target);
        assert!(!journal_path.exists());
    }
}

#[test]
fn restack_yolo_autostashes_and_includes_local_changes_in_the_squash() {
    let (repo, _, target) = restack_fixture(false);
    let prompt = repo.temp.path().join("squash-prompt.txt");
    squash_generator_config(repo.temp.path(), &prompt);
    fs::write(repo.linked.join("child.txt"), "child with local edit\n").unwrap();
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--yolo", "--no-remove"])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert!(String::from_utf8_lossy(&output.stderr).contains("autostash"));
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD^"]), target);
    assert_eq!(
        git_output(&repo.main, ["show", "HEAD:child.txt"]),
        "child with local edit"
    );
    assert_eq!(
        git_output(&repo.main, ["show", "HEAD:README.md"]),
        "amended parent"
    );
    let prompt = fs::read_to_string(prompt).unwrap();
    assert!(prompt.contains("child with local edit") && !prompt.contains("original parent"));
}

#[test]
fn incomplete_parent_does_not_fall_back_but_a_tip_without_a_parent_is_inert() {
    let repo = Repository::new();
    let xdg = config_home_with_root(&repo.temp.path().join("topics"));
    let tip = git_output(&repo.main, ["rev-parse", "main"]);
    git(&repo.main, ["branch", "alternate"]);
    git(
        &repo.main,
        ["config", "--local", "branch.feature.pando-parent", "main"],
    );
    commit_feature_change(&repo);
    let run = |args: &[&str]| {
        json_command_with_env(
            &repo.linked,
            args,
            None,
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        )
    };
    let merge_preview = ["merge", "--dry-run", "--output", "json"];
    for (args, code, flag) in [
        (&merge_preview[..], "merge.parent_unavailable", "--into"),
        (
            &["pr", "create", "--dry-run", "--output", "json"][..],
            "pr.parent_unavailable",
            "--base",
        ),
    ] {
        let failed = run(args);
        assert_eq!(failed.status.code(), Some(1));
        let value = assert_json_pure(&failed);
        assert_eq!(value["error"]["code"], code);
        let message = value["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("pinned tip") && message.contains(flag),
            "{message}"
        );
        assert!(message.contains("git config --local --unset-all 'branch.feature.pando-parent'"));
        assert_eq!(value["effects"], serde_json::json!([]));
    }
    let overridden = run(&["merge", "--into", "main", "--dry-run", "--output", "json"]);
    assert!(overridden.status.success(), "{overridden:?}");
    let value = assert_json_pure(&overridden);
    assert_eq!(value["context"]["target_branch"], "main");
    assert_eq!(value["context"]["target_source"], "argument");
    assert_eq!(value["context"]["parent_branch"], "main");
    let unavailable = run(&[
        "merge",
        "--into",
        "alternate",
        "--dry-run",
        "--output",
        "json",
    ]);
    assert_eq!(unavailable.status.code(), Some(1));
    let value = assert_json_pure(&unavailable);
    assert_eq!(value["error"]["code"], "merge.target_unavailable");
    assert_eq!(value["context"]["parent_branch"], "main");

    git(
        &repo.main,
        [
            "config",
            "--local",
            "branch.feature.pando-parent",
            "removed-parent",
        ],
    );
    git(
        &repo.main,
        ["config", "--local", "branch.feature.pando-parent-tip", &tip],
    );
    let missing = run(&merge_preview);
    assert_eq!(missing.status.code(), Some(1));
    let value = assert_json_pure(&missing);
    assert_eq!(value["error"]["code"], "merge.parent_unavailable");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("does not exist as a local branch") && message.contains("removed-parent")
    );
    git(
        &repo.main,
        [
            "config",
            "--local",
            "--unset-all",
            "branch.feature.pando-parent",
        ],
    );
    let tip_only = run(&merge_preview);
    assert!(tip_only.status.success(), "{tip_only:?}");
    let value = assert_json_pure(&tip_only);
    assert_eq!(value["context"]["target_source"], "fallback");
    assert!(value["context"].get("parent_branch").is_none());
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), tip);
    assert!(repo.linked.exists());
}

#[test]
fn merge_into_rejects_unknown_remote_only_and_self_targets() {
    let repo = Repository::new();
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
    );
    for target in ["missing", "remote-only", "feature"] {
        let request =
            serde_json::json!({"schema_version": 1, "input": {"into": target, "dry_run": true}});
        let output = json_command(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&request),
        );
        assert!(!output.status.success());
        let value = assert_json_pure(&output);
        assert_eq!(value["error"]["code"], "merge.invalid_target");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("git branch")
        );
    }
    write_ignored_local_config(&repo, "worktrees:\n  target-branch: missing\n");
    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );
    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "merge.invalid_target"
    );
}

#[test]
fn merge_into_refuses_a_recorded_descendant_without_changing_the_stack() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    commit_merge_file(&repo.linked, "first.txt", "first\n", "first parent change");
    let cut = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    for (branch, parent) in [("child", "feature"), ("grandchild", "child")] {
        let output = create_command(&repo, &xdg, &["create", branch, "--from", parent]);
        assert!(output.status.success(), "{output:?}");
    }
    commit_merge_file(
        &repo.linked,
        "second.txt",
        "second\n",
        "second parent change",
    );
    let source = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let run = |input| {
        json_command_with_env(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&serde_json::json!({"schema_version": 1, "input": input})),
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        )
    };
    for target in ["child", "grandchild"] {
        for dry_run in [true, false] {
            let output = run(serde_json::json!({
                "into": target, "no_squash": true, "dry_run": dry_run,
            }));
            let response = assert_json_pure(&output);
            assert_eq!(output.status.code(), Some(1), "{response}");
            assert_eq!(response["error"]["code"], "merge.target_descendant");
            assert_eq!(response["effects"], serde_json::json!([]));
            let step = &response["next_steps"][0];
            assert_eq!(step["action"], "git.inspect_branch_parent");
            assert_eq!(step["mutation"], "none");
            assert_eq!(
                step["invocation"]["argv"],
                serde_json::json!([
                    "git",
                    "config",
                    "--local",
                    "--get",
                    "branch.child.pando-parent"
                ])
            );
            assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), source);
            assert_eq!(git_output(&root.join(target), ["rev-parse", "HEAD"]), cut);
            assert_branch_parent(&repo, "child", "feature", &cut);
            assert_branch_parent(&repo, "grandchild", "child", &cut);
            assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
        }
    }
    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--into", "child", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert_eq!(human.status.code(), Some(1), "{human:?}");
    assert!(human.stdout.is_empty(), "{human:?}");
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains("cycle") && stderr.contains("--into <branch>"),
        "{stderr}"
    );

    let safe = run(serde_json::json!({"into": "main", "no_squash": true}));
    assert!(safe.status.success(), "{safe:?}");
    assert_eq!(assert_json_pure(&safe)["result"]["outcome"], "removed");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), source);
    assert_branch_parent(&repo, "child", "main", &cut);
    assert_branch_parent(&repo, "grandchild", "child", &cut);
}

#[test]
fn merge_into_from_primary_switches_to_target() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "integration"]);
    git(&repo.main, ["switch", "-c", "primary-topic"]);
    fs::write(repo.main.join("topic.txt"), "topic\n").unwrap();
    git(&repo.main, ["add", "topic.txt"]);
    git(&repo.main, ["commit", "-m", "primary topic"]);
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--into", "integration"])
        .current_dir(&repo.main)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert!(String::from_utf8_lossy(&output.stderr).contains("requested target branch"));
    assert_eq!(
        git_output(&repo.main, ["branch", "--show-current"]),
        "integration"
    );
}

#[test]
fn json_merge_help_derives_request_result_and_catalogs_from_lifecycle_types() {
    let repo = Repository::new();
    let output = json_command(&repo.linked, &["merge", "--help", "--output", "json"], None);
    assert!(output.status.success());
    let value = assert_json_pure(&output);
    let result = &value["result"];
    let request_schema = serde_json::to_string(&result["request_schema"]).unwrap();
    for field in ["into", "no_rebase", "no_remove", "no_squash", "dry_run"] {
        assert!(request_schema.contains(field), "{request_schema}");
    }
    let result_schema = serde_json::to_string(&result["result_schema"]).unwrap();
    for outcome in ["dry_run", "in_place", "removed", "retained"] {
        assert!(result_schema.contains(outcome), "{result_schema}");
    }
    for code in [
        "merge.validation_failed",
        "merge.invalid_target",
        "merge.target_descendant",
        "merge.parent_tip_diverged",
    ] {
        assert!(
            result["error_codes"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(code))
        );
    }
    for action in [
        "merge.retry",
        "reparent_children",
        "git.inspect_branch_parent",
    ] {
        assert!(
            result["actions"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(action))
        );
    }
}

#[test]
fn json_merge_executes_the_lifecycle_without_a_nested_pando_process() {
    let repo = Repository::new();
    commit_three_on_topic(&repo);
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "merge:\n  generation:\n    command: 'pid=$PPID; count=0; while [ \"$pid\" != \"$PANDO_TEST_CALLER_PID\" ] && [ \"$pid\" -gt 1 ]; do case \"$(ps -o comm= -p $pid)\" in *pando*) count=$((count + 1));; esac; pid=$(ps -o ppid= -p $pid | tr -d '' ''); done; [ \"$count\" -eq 1 ] || exit 97; printf \"feat: squash topic\\n\"'\n",
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("PANDO_TEST_CALLER_PID", std::process::id().to_string());
    let output = command.output().unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["outcome"], "removed");
    assert!(!repo.linked.exists());
}

#[test]
fn json_merge_reports_incomplete_rebase_effect_and_resumes_pinned_journal() {
    let repo = Repository::new();
    fs::write(repo.main.join("README.md"), "main version\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    git(&repo.main, ["commit", "-m", "main edits readme"]);
    fs::write(repo.linked.join("README.md"), "feature version\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    git(&repo.linked, ["commit", "-m", "feature edits readme"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"into": "main", "no_remove": true, "no_squash": true}
    });

    let conflicted = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(!conflicted.status.success());
    let value = assert_json_pure(&conflicted);
    assert_eq!(value["error"]["code"], "merge.rebase_conflict");
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "rebase")
        .unwrap();
    assert_eq!(effect["attempted"], true);
    assert_eq!(effect["completed"], false);
    assert_eq!(value["context"]["journaled"], true);
    assert_eq!(value["context"]["target_branch"], "main");
    assert_eq!(value["context"]["policy"]["no_remove"], true);
    assert_eq!(value["context"]["policy"]["no_squash"], true);
    let retry = &value["next_steps"][0]["invocation"];
    assert_eq!(retry["stdin"]["input"]["into"], "main");
    for into in [serde_json::Value::Null, serde_json::json!("other")] {
        let mut changed = request.clone();
        changed["input"]["into"] = into;
        let refused = json_command(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&changed),
        );
        assert!(!refused.status.success());
        assert_eq!(
            assert_json_pure(&refused)["error"]["code"],
            "merge.policy_conflict"
        );
    }
    assert_eq!(retry["stdin"]["input"]["no_rebase"], false);
    assert_eq!(retry["stdin"]["input"]["no_remove"], true);
    assert_eq!(retry["stdin"]["input"]["no_squash"], true);
    assert_eq!(retry["stdin"]["input"]["dry_run"], false);
    assert_eq!(
        retry["working_directory"]["value"],
        fs::canonicalize(&repo.linked).unwrap().to_str().unwrap()
    );

    fs::write(repo.linked.join("README.md"), "resolved\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    let resumed = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stdout)
    );
    let value = assert_json_pure(&resumed);
    assert_eq!(value["status"], "success");
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "rebase")
        .unwrap();
    assert_eq!(effect["attempted"], true);
    assert_eq!(effect["completed"], true);
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "resolved\n"
    );
}

#[test]
fn merge_retry_uses_its_journal_after_the_recorded_parent_changes() {
    let repo = Repository::new();
    let tip = git_output(&repo.main, ["rev-parse", "main"]);
    git(&repo.main, ["switch", "-c", "integration"]);
    git(
        &repo.main,
        ["config", "--local", "branch.feature.pando-parent-tip", &tip],
    );
    git(
        &repo.main,
        [
            "config",
            "--local",
            "branch.feature.pando-parent",
            "integration",
        ],
    );
    for (cwd, content) in [(&repo.main, "integration\n"), (&repo.linked, "topic\n")] {
        fs::write(cwd.join("README.md"), content).unwrap();
        git(cwd, ["add", "README.md"]);
        git(cwd, ["commit", "-m", content.trim()]);
    }
    let args = ["merge", "--no-remove", "--output", "json"];
    let failed = json_command(&repo.linked, &args, None);
    assert_eq!(failed.status.code(), Some(1));
    let value = assert_json_pure(&failed);
    assert_eq!(value["error"]["code"], "merge.rebase_conflict");
    assert_eq!(value["context"]["target_source"], "parent");
    assert_eq!(value["context"]["target_branch"], "integration");

    git(
        &repo.main,
        [
            "config",
            "--local",
            "branch.feature.pando-parent",
            "deleted",
        ],
    );
    git(
        &repo.main,
        [
            "config",
            "--local",
            "--unset-all",
            "branch.feature.pando-parent-tip",
        ],
    );
    fs::write(repo.linked.join("README.md"), "resolved\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    let retried = json_command(&repo.linked, &args, None);
    assert!(retried.status.success(), "{retried:?}");
    let value = assert_json_pure(&retried);
    let initial = &value["context"]["initial"];
    assert_eq!(initial["target_source"], "journal");
    assert!(initial.get("rebase_upstream").is_none());
    assert_eq!(initial["target_branch"], "integration");
    assert_eq!(initial["parent_branch"], "deleted");
    assert_eq!(git_output(&repo.main, ["rev-parse", "main"]), tip);
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "resolved\n"
    );
}

#[test]
fn merge_retry_rejects_adding_into_to_an_unqualified_journal() {
    let repo = Repository::new();
    fs::write(repo.main.join("README.md"), "main version\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    git(&repo.main, ["commit", "-m", "main edit"]);
    fs::write(repo.linked.join("README.md"), "topic version\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    git(&repo.linked, ["commit", "-m", "topic edit"]);
    let original = serde_json::json!({"schema_version": 1, "input": {"no_squash": true}});
    let output = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&original),
    );
    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "merge.rebase_conflict"
    );
    let changed =
        serde_json::json!({"schema_version": 1, "input": {"no_squash": true, "into": "main"}});
    let output = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&changed),
    );
    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "merge.policy_conflict"
    );
}

#[test]
fn json_merge_captures_bounded_validation_diagnostics_and_retries_the_journal() {
    let repo = Repository::new();
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "topic"]);
    write_ignored_local_config(
        &repo,
        "hooks:\n  pre-merge:\n    - name: captured validation\n      command: 'if read ignored; then exit 90; fi; printf validation-out; printf %020001d 0 >&2; exit 7'\n",
    );
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_remove": true, "no_squash": true}
    });
    let mut approve = Command::cargo_bin("pando").unwrap();
    approve
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked);
    let approved = run_pty_command(approve, b"y\r");
    assert!(!approved.status.success(), "{}", approved.stderr);

    let failed = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(!failed.status.success());
    let value = assert_json_pure(&failed);
    assert_eq!(value["error"]["code"], "merge.validation_failed");
    assert_eq!(value["context"]["phase"], "validation");
    let hook_effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "pre_merge_hooks")
        .unwrap();
    assert_eq!(hook_effect["attempted"], true);
    assert_eq!(hook_effect["completed"], false);
    let diagnostics = value["diagnostics"].as_array().unwrap();
    let stdout = diagnostics
        .iter()
        .find(|diagnostic| diagnostic["source"] == "validation" && diagnostic["stream"] == "stdout")
        .unwrap();
    assert_eq!(stdout["content"], "validation-out");
    assert_eq!(stdout["original_size"], 14);
    assert_eq!(stdout["truncated"], false);
    let stderr = diagnostics
        .iter()
        .find(|diagnostic| diagnostic["source"] == "validation" && diagnostic["stream"] == "stderr")
        .unwrap();
    assert_eq!(stderr["original_size"], 20_001);
    assert_eq!(stderr["truncated"], true);
    assert_eq!(stderr["content"].as_str().unwrap().len(), 16 * 1024);
    assert!(repo.linked.exists());

    write_ignored_local_config(&repo, "hooks:\n  pre-merge: []\n");
    let retried = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stdout)
    );
    let value = assert_json_pure(&retried);
    assert_eq!(value["result"]["outcome"], "retained");
}

#[test]
fn merge_retry_observes_a_completed_fast_forward_and_runs_only_cleanup() {
    for no_remove in [true, false] {
        let repo = Repository::new();
        let xdg = tempfile::tempdir().unwrap();
        let calls = repo.temp.path().join("pre-merge-calls");
        fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
        git(&repo.linked, ["add", "topic.txt"]);
        git(&repo.linked, ["commit", "-m", "topic"]);
        write_ignored_local_config(
            &repo,
            &format!(
                "hooks:\n  pre-merge:\n    - name: count validation\n      command: printf x >> {}\n",
                shell_quote(&calls)
            ),
        );
        let (_fake_bin, path, real_git) = succeeding_then_failing_git("merge", "--ff-only");
        let mut args = vec!["merge", "--no-squash"];
        if no_remove {
            args.push("--no-remove");
        }
        let mut first = Command::cargo_bin("pando").unwrap();
        first
            .args(&args)
            .current_dir(&repo.linked)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("PATH", &path)
            .env("REAL_GIT", &real_git);

        let interrupted = run_pty_command(first, b"y\r");

        assert!(!interrupted.status.success(), "{}", interrupted.stderr);
        assert_eq!(fs::read(&calls).unwrap(), b"x");
        assert_eq!(
            git_output(&repo.main, ["rev-parse", "main"]),
            git_output(&repo.main, ["rev-parse", "feature"])
        );
        let request = serde_json::json!({
            "schema_version": 1,
            "input": {"no_remove": no_remove, "no_squash": true}
        });
        let resumed = json_command_with_env(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&request),
            &[("XDG_CONFIG_HOME", xdg.path())],
        );

        assert!(
            resumed.status.success(),
            "{}",
            String::from_utf8_lossy(&resumed.stdout)
        );
        let response = assert_json_pure(&resumed);
        assert_eq!(
            response["result"]["outcome"],
            if no_remove { "retained" } else { "removed" }
        );
        assert_eq!(fs::read(&calls).unwrap(), b"x");
        assert_eq!(repo.linked.exists(), no_remove);
    }
}

#[test]
#[allow(clippy::too_many_lines)] // All attempts reuse one real checkpoint and count the same hook.
fn merge_in_place_retry_reuses_validation_after_switching_to_the_target() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let calls = repo.temp.path().join("pre-merge-calls");
    let ready = repo.temp.path().join("allow-validation");
    let target = git_output(&repo.main, ["rev-parse", "main"]);
    git(&repo.main, ["branch", "alternate"]);
    git(&repo.main, ["switch", "-c", "inline-topic"]);
    commit_merge_file(&repo.main, "inline.txt", "inline\n", "inline change");
    let candidate = git_output(&repo.main, ["rev-parse", "HEAD"]);
    fs::write(repo.main.join(".git/info/exclude"), "/.pando.local.yaml\n").unwrap();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - command: test -f {} && printf x >> {}\n",
            shell_quote(&ready),
            shell_quote(&calls),
        ),
    )
    .unwrap();
    // Approve the hook without allowing this invocation to validate and land.
    let mut approve = Command::cargo_bin("pando").unwrap();
    approve
        .args([
            "merge",
            "--into",
            "main",
            "--no-rebase",
            "--no-remove",
            "--no-squash",
        ])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path());
    let blocked = run_pty_command(approve, b"y\r");
    assert!(!blocked.status.success(), "{}", blocked.stderr);
    assert_eq!(blocked.stdout, "");
    assert!(!calls.exists());
    fs::write(ready, "ready").unwrap();

    let (_bin, path, real_git) = failing_git("merge", "--ff-only");
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"into": "main", "no_rebase": true, "no_remove": true, "no_squash": true}
    });
    let run = |request: &serde_json::Value, extra_env: &[(&str, &Path)]| {
        let mut env = vec![("XDG_CONFIG_HOME", xdg.path())];
        env.extend_from_slice(extra_env);
        json_command_with_env(
            &repo.main,
            &["merge", "--input-output", "json"],
            Some(request),
            &env,
        )
    };
    let output = run(
        &request,
        &[("PATH", Path::new(&path)), ("REAL_GIT", &real_git)],
    );
    let failed = assert_json_pure(&output);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        failed["error"]["code"], "merge.execution_failed",
        "{failed}"
    );
    assert_eq!(failed["context"]["phase"], "integration");
    assert_eq!(merge_effect(&failed, "pre_merge_hooks")["completed"], true);
    assert_eq!(
        merge_effect(&failed, "fast_forward_merge")["completed"],
        false
    );
    assert_eq!(git_output(&repo.main, ["branch", "--show-current"]), "main");
    assert_eq!(git_output(&repo.main, ["rev-parse", "main"]), target);
    assert_eq!(fs::read(&calls).unwrap(), b"x");
    let journal = merge_journal_path(&repo);
    let checkpoint = fs::read(&journal).unwrap();
    let recovery = &failed["next_steps"][0];
    assert_eq!(recovery["action"], "merge.retry");
    assert_eq!(
        recovery["invocation"]["working_directory"]["value"],
        repo.main.canonicalize().unwrap().to_str().unwrap()
    );
    let retry = &recovery["invocation"]["stdin"];
    for flag in ["into", "no_rebase", "no_remove", "no_squash"] {
        assert_eq!(retry["input"][flag], request["input"][flag]);
        let mut changed = retry.clone();
        changed["input"].as_object_mut().unwrap().remove(flag);
        let wrong = run(&changed, &[]);
        assert_eq!(wrong.status.code(), Some(1));
        assert_eq!(
            assert_json_pure(&wrong)["error"]["code"],
            "merge.policy_conflict"
        );
    }

    let check_stale = || {
        let stale = run(retry, &[]);
        assert_eq!(stale.status.code(), Some(1));
        assert_eq!(
            assert_json_pure(&stale)["error"]["code"],
            "merge.stale_plan"
        );
        assert_eq!(fs::read(&journal).unwrap(), checkpoint);
        assert_eq!(fs::read(&calls).unwrap(), b"x");
    };
    git(&repo.main, ["switch", "alternate"]);
    check_stale();
    git(&repo.main, ["switch", "--detach", "main"]);
    check_stale();
    git(&repo.main, ["switch", "main"]);
    git(
        &repo.main,
        ["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
    );
    git(&repo.main, ["symbolic-ref", "HEAD", "refs/heads/alias"]);
    check_stale();
    git(&repo.main, ["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(
        &repo.main,
        ["update-ref", "refs/heads/inline-topic", &target],
    );
    check_stale();
    git(
        &repo.main,
        ["update-ref", "refs/heads/inline-topic", &candidate],
    );
    commit_merge_file(
        &repo.main,
        "landed-elsewhere.txt",
        "target drift\n",
        "target drift",
    );
    check_stale();
    git(&repo.main, ["reset", "--hard", &target]);

    let (_bin, path, real_git) = failing_git("switch", "main");
    let output = run(
        retry,
        &[("PATH", Path::new(&path)), ("REAL_GIT", &real_git)],
    );
    let completed = assert_json_pure(&output);
    assert!(output.status.success(), "{completed}");
    assert_eq!(completed["result"]["outcome"], "in_place");
    assert!(completed["result"]["destination"].is_null());
    assert_eq!(completed["context"]["initial"]["source_commit"], candidate);
    assert_eq!(completed["context"]["initial"]["target_commit"], target);
    assert_eq!(
        merge_effect(&completed, "pre_merge_hooks")["attempted"],
        false
    );
    assert_eq!(
        merge_effect(&completed, "pre_merge_hooks")["completed"],
        true
    );
    assert_eq!(
        merge_effect(&completed, "fast_forward_merge")["completed"],
        true
    );
    assert_eq!(merge_effect(&completed, "destination")["attempted"], false);
    assert_eq!(git_output(&repo.main, ["branch", "--show-current"]), "main");
    assert_eq!(git_output(&repo.main, ["rev-parse", "main"]), candidate);
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "inline-topic"]),
        candidate
    );
    assert_eq!(fs::read(&calls).unwrap(), b"x");
    assert!(!journal.exists());
}

#[test]
fn cleanup_retry_rejects_pinned_source_or_target_drift() {
    for drift_target in [false, true] {
        let repo = Repository::new();
        let xdg = tempfile::tempdir().unwrap();
        fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
        git(&repo.linked, ["add", "topic.txt"]);
        git(&repo.linked, ["commit", "-m", "topic"]);
        write_ignored_local_config(
            &repo,
            "hooks:\n  pre-remove:\n    - name: block cleanup\n      command: exit 9\n",
        );
        let mut first = Command::cargo_bin("pando").unwrap();
        first
            .args(["merge", "--no-squash"])
            .current_dir(&repo.linked)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        let failed = run_pty_command(first, b"y\r");
        assert!(!failed.status.success(), "{}", failed.stderr);
        assert_eq!(
            git_output(&repo.main, ["rev-parse", "main"]),
            git_output(&repo.main, ["rev-parse", "feature"])
        );

        let changed = if drift_target {
            &repo.main
        } else {
            &repo.linked
        };
        fs::write(changed.join("drift.txt"), "drift\n").unwrap();
        git(changed, ["add", "drift.txt"]);
        git(changed, ["commit", "-m", "drift after integration"]);
        write_ignored_local_config(&repo, "hooks:\n  pre-remove: []\n");
        let request = serde_json::json!({
            "schema_version": 1,
            "input": {"no_squash": true}
        });
        let retried = json_command_with_env(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&request),
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        );

        assert!(!retried.status.success());
        let retried = assert_json_pure(&retried);
        assert_eq!(retried["error"]["code"], "merge.stale_plan");
        assert!(repo.linked.exists());
    }
}

#[test]
fn concurrent_merge_reports_a_typed_busy_outcome_before_running_hooks() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let arm = repo.temp.path().join("arm-hook");
    let ready = repo.temp.path().join("hook-ready");
    let release = repo.temp.path().join("release-hook");
    let calls = repo.temp.path().join("hook-calls");
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "topic"]);
    write_ignored_local_config(
        &repo,
        &format!(
            "hooks:\n  pre-merge:\n    - name: blocking validation\n      command: if test ! -f {arm}; then exit 7; fi; printf x >> {calls}; touch {ready}; while test ! -f {release}; do sleep 0.01; done\n",
            arm = shell_quote(&arm),
            calls = shell_quote(&calls),
            ready = shell_quote(&ready),
            release = shell_quote(&release),
        ),
    );
    let mut approve = Command::cargo_bin("pando").unwrap();
    approve
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path());
    let approved = run_pty_command(approve, b"y\r");
    assert!(!approved.status.success(), "{}", approved.stderr);
    fs::write(&arm, "armed\n").unwrap();
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_remove": true, "no_squash": true}
    });
    let mut first = Command::cargo_bin("pando").unwrap();
    first
        .args(["merge", "--input-output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut first = first.spawn().unwrap();
    serde_json::to_writer(first.stdin.as_mut().unwrap(), &request).unwrap();
    drop(first.stdin.take());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the first merge never entered the blocking hook"
        );
        thread::yield_now();
    }

    let second = json_command_with_env(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
        &[("XDG_CONFIG_HOME", xdg.path())],
    );

    assert!(!second.status.success());
    let second = assert_json_pure(&second);
    assert_eq!(second["error"]["code"], "merge.busy");
    assert_eq!(fs::read(&calls).unwrap(), b"x");
    fs::write(&release, "release\n").unwrap();
    let first = first.wait_with_output().unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stdout)
    );
    let first = assert_json_pure(&first);
    assert_eq!(first["result"]["outcome"], "retained");
    assert_eq!(fs::read(&calls).unwrap(), b"x");
}

#[test]
fn json_merge_cleanup_failure_preserves_topic_and_retries_captured_hooks() {
    let repo = Repository::new();
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "topic"]);
    write_ignored_local_config(
        &repo,
        "hooks:\n  pre-remove:\n    - name: captured cleanup\n      command: 'if read ignored; then exit 90; fi; printf cleanup-out; printf cleanup-err >&2; exit 9'\n",
    );
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_squash": true}
    });
    let mut approve = Command::cargo_bin("pando").unwrap();
    approve
        .args(["merge", "--no-squash"])
        .current_dir(&repo.linked);
    let approved = run_pty_command(approve, b"y\r");
    assert!(!approved.status.success(), "{}", approved.stderr);

    let failed = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(!failed.status.success());
    let value = assert_json_pure(&failed);
    assert_eq!(value["error"]["code"], "merge.cleanup_failed");
    assert_eq!(value["context"]["phase"], "cleanup");
    assert_eq!(value["context"]["cleanup_pending"], true);
    for stream in ["stdout", "stderr"] {
        assert!(
            value["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|diagnostic| {
                    diagnostic["source"] == "cleanup" && diagnostic["stream"] == stream
                })
        );
    }
    assert!(repo.linked.exists());
    assert_eq!(git_output(&repo.main, ["show", "HEAD:topic.txt"]), "topic");

    write_ignored_local_config(&repo, "hooks:\n  pre-remove: []\n");
    let retried = json_command(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
    );
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stdout)
    );
    let value = assert_json_pure(&retried);
    assert_eq!(value["result"]["outcome"], "removed");
    assert!(!repo.linked.exists());
}

#[test]
fn json_merge_reports_generation_failure_without_adapter_inference() {
    let repo = Repository::new();
    commit_three_on_topic(&repo);
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "merge:\n  generation:\n    command: 'cat >/dev/null; printf generation-failed >&2; exit 41'\n",
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = command.output().unwrap();

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "merge.execution_failed");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("generation-failed")
    );
    assert_eq!(value["context"]["phase"], "squash");
    assert_eq!(value["next_steps"][0]["action"], "merge.retry");
    assert!(repo.linked.exists());
}

#[test]
fn json_merge_reports_integration_failure_from_the_lifecycle_outcome() {
    let repo = Repository::new();
    let (fake_bin, path, real_git) = failing_git("merge", "--ff-only");
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_remove": true, "no_squash": true}
    });

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--input-output", "json"])
        .current_dir(&repo.linked)
        .env("PATH", path)
        .env("REAL_GIT", real_git)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&request).unwrap().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    drop(fake_bin);

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "merge.execution_failed");
    assert_eq!(value["context"]["phase"], "integration");
    assert_eq!(value["next_steps"][0]["action"], "merge.retry");
    assert!(repo.linked.exists());
}

#[test]
fn json_merge_reports_removal_failure_from_the_lifecycle_outcome() {
    let repo = Repository::new();
    let (fake_bin, path, real_git) = failing_git("worktree", "remove");
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_squash": true}
    });

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--input-output", "json"])
        .current_dir(&repo.linked)
        .env("PATH", path)
        .env("REAL_GIT", real_git)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(serde_json::to_string(&request).unwrap().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    drop(fake_bin);

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "merge.remove_failed");
    assert_eq!(value["context"]["phase"], "cleanup");
    assert!(
        value["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["stream"] == "stderr"
                    && entry["content"]
                        .as_str()
                        .unwrap()
                        .contains("injected git failure")
            })
    );
    assert_eq!(value["next_steps"][0]["action"], "merge.retry");
    assert!(repo.linked.exists());
}

#[test]
fn human_remove_renders_captured_git_failure_diagnostics() {
    let repo = Repository::new();
    let (fake_bin, path, real_git) = failing_git("worktree", "remove");

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["remove", "feature"])
        .current_dir(&repo.main)
        .env("PATH", path)
        .env("REAL_GIT", real_git)
        .output()
        .unwrap();
    drop(fake_bin);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("injected git failure"), "{stderr}");
    assert!(repo.linked.exists());
}

#[test]
fn nonanimated_human_merge_streams_git_output_while_git_is_running() {
    let repo = Repository::new();
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "advance topic"]);

    let real_git = PathBuf::from(
        String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
            .unwrap()
            .trim(),
    );
    let bin = tempfile::tempdir().unwrap();
    let release = repo.temp.path().join("release-streamed-merge");
    let wrapper = bin.path().join("git");
    fs::write(
        &wrapper,
        "#!/bin/sh\nif [ \"$1\" = merge ] && [ \"$2\" = --ff-only ]; then\n  printf 'streamed-git-marker\\n' >&2\n  while [ ! -e \"$PANDO_RELEASE\" ]; do sleep 0.01; done\nfi\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("PATH", path)
        .env("REAL_GIT", real_git)
        .env("PANDO_RELEASE", &release)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut all = Vec::new();
        let mut buffer = [0; 1024];
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let chunk = buffer[..count].to_vec();
                    all.extend_from_slice(&chunk);
                    let _ = sender.send(chunk);
                }
            }
        }
        all
    });

    let mut live = Vec::new();
    for _ in 0..50 {
        if live
            .windows(b"streamed-git-marker".len())
            .any(|window| window == b"streamed-git-marker")
        {
            break;
        }
        if let Ok(chunk) = receiver.recv_timeout(Duration::from_millis(100)) {
            live.extend_from_slice(&chunk);
        }
    }
    let streamed = live
        .windows(b"streamed-git-marker".len())
        .any(|window| window == b"streamed-git-marker");
    assert!(child.try_wait().unwrap().is_none());
    fs::write(&release, b"release\n").unwrap();
    let status = child.wait().unwrap();
    let stderr = String::from_utf8(reader.join().unwrap()).unwrap();

    assert!(
        streamed,
        "Git output was buffered until completion: {stderr}"
    );
    assert!(status.success(), "{stderr}");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "main"]),
        git_output(&repo.main, ["rev-parse", "feature"])
    );
}

fn failing_git(first: &str, second: &str) -> (TempDir, String, PathBuf) {
    injected_git(first, second, false)
}

fn succeeding_then_failing_git(first: &str, second: &str) -> (TempDir, String, PathBuf) {
    injected_git(first, second, true)
}

fn injected_git(first: &str, second: &str, run_before_failure: bool) -> (TempDir, String, PathBuf) {
    let injected = if run_before_failure {
        "\"$REAL_GIT\" \"$@\" || exit $?; printf 'injected post-success failure\\n' >&2; exit 91"
    } else {
        "printf 'injected git failure\\n' >&2; exit 91"
    };
    git_with_injection(first, second, injected)
}

fn git_with_injection(first: &str, second: &str, injected: &str) -> (TempDir, String, PathBuf) {
    let real_git = PathBuf::from(
        String::from_utf8(Command::new("which").arg("git").output().unwrap().stdout)
            .unwrap()
            .trim(),
    );
    let bin = tempfile::tempdir().unwrap();
    let wrapper = bin.path().join("git");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nfirst=$1 second=$2\nif [ \"$1\" = '-c' ] && [ \"$2\" = 'core.commentChar=#' ]; then\n  first=$3 second=$4\nfi\nif [ \"$first\" = {} ] && [ \"$second\" = {} ]; then {injected}; fi\nexec \"$REAL_GIT\" \"$@\"\n",
            shell_quote(Path::new(first)),
            shell_quote(Path::new(second)),
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    (bin, path, real_git)
}

#[test]
fn merge_rejects_an_unrelated_in_progress_rebase_without_journaling() {
    let repo = Repository::new();
    fs::write(repo.main.join("README.md"), "main version\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    git(&repo.main, ["commit", "-m", "main edits readme"]);
    fs::write(repo.linked.join("README.md"), "feature version\n").unwrap();
    git(&repo.linked, ["add", "README.md"]);
    git(&repo.linked, ["commit", "-m", "feature edits readme"]);
    let unrelated = Command::new("git")
        .args(["rebase", "main"])
        .current_dir(&repo.linked)
        .output()
        .unwrap();
    assert!(!unrelated.status.success());

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unrelated Git rebase"), "{stderr}");
    let common_dir = PathBuf::from(git_output(
        &repo.linked,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    assert!(!common_dir.join("pando-state/lifecycle").exists());
}

#[test]
fn merge_falls_back_to_main_without_target_configuration() {
    let repo = Repository::new();
    fs::write(repo.linked.join("feature.txt"), "feature\n").unwrap();
    git(&repo.linked, ["add", "feature.txt"]);
    git(&repo.linked, ["commit", "-m", "feature change"]);

    let mut merge = Command::cargo_bin("pando").unwrap();
    merge
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("CLICOLOR_FORCE", "1");
    let merged = run_pty_command(merge, b"");

    assert!(merged.status.success(), "{}", merged.stderr);
    assert!(merged.stderr.contains("into"), "{}", merged.stderr);
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feature change"
    );
}

#[test]
fn merge_from_the_primary_worktree_switches_it_back_to_the_target() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "inline-topic"]);
    fs::write(repo.main.join("inline.txt"), "inline\n").unwrap();
    git(&repo.main, ["add", "inline.txt"]);
    git(&repo.main, ["commit", "-m", "inline change"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Nothing was removed, so the zsh wrapper gets no destination to `cd` to.
    assert_eq!(output.stdout, b"");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s", "main"]),
        "inline change"
    );
    // The answered design keeps the topic branch after an in-place merge.
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "inline-topic"]),
        git_output(&repo.main, ["rev-parse", "main"])
    );
}

#[test]
fn json_merge_from_the_primary_worktree_switches_and_retains_the_topic() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "inline-topic"]);
    fs::write(repo.main.join("inline.txt"), "inline\n").unwrap();
    git(&repo.main, ["add", "inline.txt"]);
    git(&repo.main, ["commit", "-m", "inline change"]);

    let output = json_command(
        &repo.main,
        &["merge", "--no-squash", "--output", "json"],
        None,
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["outcome"], "in_place");
    assert_eq!(value["result"]["destination"], serde_json::Value::Null);
    for action in ["journal", "pre_merge_hooks", "fast_forward_merge"] {
        let effect = value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|effect| effect["action"] == action)
            .unwrap_or_else(|| panic!("missing {action} effect"));
        assert_eq!(effect["attempted"], true, "{action}");
        assert_eq!(effect["completed"], true, "{action}");
    }
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "inline-topic"]),
        git_output(&repo.main, ["rev-parse", "main"])
    );
    assert_eq!(
        fs::read_dir(repo.main.join(".git/pando-state/lifecycle"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn merge_from_the_primary_worktree_refuses_on_the_target_branch() {
    let repo = Repository::new();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already on"), "{stderr}");
}

/// Moves the primary worktree to `develop` and checks `main` out in a linked
/// worktree, so the merge target lives somewhere other than the primary.
fn check_out_main_in_a_linked_worktree(repo: &Repository) -> PathBuf {
    git(&repo.main, ["switch", "-c", "develop"]);
    let target = repo.temp.path().join("main worktree");
    git(
        &repo.main,
        ["worktree", "add", target.to_str().unwrap(), "main"],
    );
    target.canonicalize().unwrap()
}

fn commit_feature_change(repo: &Repository) {
    fs::write(repo.linked.join("feature.txt"), "feature\n").unwrap();
    git(&repo.linked, ["add", "feature.txt"]);
    git(&repo.linked, ["commit", "-m", "feature change"]);
}

fn target_error(output: &std::process::Output) -> serde_json::Value {
    assert!(!output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        value["error"]["code"], "merge.target_unavailable",
        "{value}"
    );
    value
}

fn next_step_actions(value: &serde_json::Value) -> Vec<String> {
    value["next_steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["action"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn merge_integrates_into_a_target_checked_out_in_a_linked_worktree() {
    let repo = Repository::new();
    let target = check_out_main_in_a_linked_worktree(&repo);
    commit_feature_change(&repo);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge"])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The shell lands in the worktree that received the fast-forward.
    let mut expected = target.as_os_str().as_bytes().to_vec();
    expected.push(b'\n');
    assert_eq!(output.stdout, expected);
    assert_eq!(
        git_output(&target, ["log", "-1", "--format=%s"]),
        "feature change"
    );
    assert_eq!(git_output(&target, ["status", "--porcelain"]), "");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "--abbrev-ref", "HEAD"]),
        "develop"
    );
    assert!(!repo.linked.exists());
}

#[test]
fn json_merge_dry_run_reports_the_linked_target_worktree() {
    let repo = Repository::new();
    let target = check_out_main_in_a_linked_worktree(&repo);
    commit_feature_change(&repo);
    let main_before = git_output(&target, ["rev-parse", "HEAD"]);

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--dry-run", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = assert_json_pure(&output);
    assert_eq!(
        value["context"]["target_worktree"]["value"],
        target.to_str().unwrap()
    );
    assert_eq!(
        value["context"]["primary_worktree"]["value"],
        repo.main.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(value["context"]["target_source"], "fallback");
    let destination = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "destination")
        .unwrap();
    assert_eq!(
        destination["details"]["path"]["value"],
        target.to_str().unwrap()
    );
    assert_eq!(git_output(&target, ["rev-parse", "HEAD"]), main_before);

    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--dry-run"])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(human.status.success());
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.contains(&format!("into main at {}", target.display())),
        "{stderr}"
    );
}

#[test]
fn json_merge_names_the_fallback_source_of_an_unchecked_out_target() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "develop"]);
    commit_feature_change(&repo);
    let worktrees_before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    let value = target_error(&output);
    let context = &value["context"];
    assert_eq!(context["problem"], "not_checked_out");
    assert_eq!(context["target_branch"], "main");
    assert_eq!(context["target_source"], "fallback");
    assert_eq!(context["primary_branch"], "develop");
    assert_eq!(context["target_worktrees"], serde_json::json!([]));
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("resolved target branch \"main\""),
        "{message}"
    );
    assert!(message.contains("worktrees.target-branch"), "{message}");
    assert_eq!(
        next_step_actions(&value),
        ["worktree.create_target", "worktree.switch_primary"]
    );
    // Recovery is only described; nothing is created or switched.
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        worktrees_before
    );
}

#[test]
fn json_merge_names_the_shared_source_of_an_unchecked_out_target() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "develop"]);
    fs::write(
        repo.linked.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure merge target"]);

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    let value = target_error(&output);
    assert_eq!(value["context"]["target_source"], "shared");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("configured target branch \"main\" (from .pando.yaml)"),
        "{message}"
    );
}

#[test]
fn merge_names_the_global_source_of_an_unchecked_out_target() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "develop"]);
    commit_feature_change(&repo);
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
    );
    let value = target_error(&output);
    assert_eq!(value["context"]["target_source"], "global");

    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(!human.status.success());
    assert_eq!(human.stdout, b"");
    let stderr = String::from_utf8_lossy(&human.stderr);
    for expected in [
        "configured target branch \"main\" (from the global config)",
        "the primary worktree is on \"develop\"",
        "pando switch main",
    ] {
        assert!(
            stderr.contains(expected),
            "missing {expected:?} in {stderr}"
        );
    }
}

#[test]
fn json_merge_names_the_local_source_of_an_unchecked_out_target() {
    let repo = Repository::new();
    git(&repo.main, ["switch", "-c", "develop"]);
    commit_feature_change(&repo);
    write_ignored_local_config(&repo, "worktrees:\n  target-branch: main\n");

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    let value = target_error(&output);
    assert_eq!(value["context"]["target_source"], "local");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("configured target branch \"main\" (from .pando.local.yaml)"),
        "{message}"
    );
}

#[test]
fn merge_refuses_a_target_worktree_with_tracked_changes() {
    let repo = Repository::new();
    let target = check_out_main_in_a_linked_worktree(&repo);
    commit_feature_change(&repo);
    fs::write(target.join("README.md"), "uncommitted\n").unwrap();
    let main_before = git_output(&target, ["rev-parse", "HEAD"]);

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    let value = target_error(&output);
    assert_eq!(value["context"]["problem"], "dirty");
    assert_eq!(
        value["context"]["target_worktrees"][0]["value"],
        target.to_str().unwrap()
    );
    assert_eq!(next_step_actions(&value), ["worktree.enter_target"]);
    assert_eq!(git_output(&target, ["rev-parse", "HEAD"]), main_before);
    assert!(repo.linked.exists());
}

#[test]
fn merge_refuses_a_locked_target_worktree() {
    let repo = Repository::new();
    let target = check_out_main_in_a_linked_worktree(&repo);
    commit_feature_change(&repo);
    git(&repo.main, ["worktree", "lock", target.to_str().unwrap()]);

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    let value = target_error(&output);
    assert_eq!(value["context"]["problem"], "locked");
}

#[test]
fn merge_in_place_refuses_a_target_checked_out_elsewhere() {
    let repo = Repository::new();
    let target = check_out_main_in_a_linked_worktree(&repo);
    fs::write(repo.main.join("inline.txt"), "inline\n").unwrap();
    git(&repo.main, ["add", "inline.txt"]);
    git(&repo.main, ["commit", "-m", "inline change"]);

    let output = json_command_with_env(
        &repo.main,
        &["merge", "--output", "json"],
        None,
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
        ],
    );

    let value = target_error(&output);
    assert_eq!(value["context"]["problem"], "checked_out_elsewhere");
    assert_eq!(
        value["context"]["target_worktrees"][0]["value"],
        target.to_str().unwrap()
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "--abbrev-ref", "HEAD"]),
        "develop"
    );
}

#[test]
fn merge_yolo_uses_only_the_squash_generator_for_all_changes() {
    let repo = Repository::new();
    fs::write(
        repo.linked.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure merge target"]);
    fs::write(repo.linked.join("yolo.txt"), "ship it\n").unwrap();
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let xdg = tempfile::tempdir().unwrap();
    let commit_generator_log = xdg.path().join("commit-generator-ran");
    let squash_prompt_log = xdg.path().join("squash-prompt.txt");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!(
            "commit:\n  generation:\n    command: 'touch {} && printf \"feat: intermediate commit\\n\"'\nmerge:\n  generation:\n    command: \"cat > {} && printf 'feat: yolo merge\\\\n'\"\n",
            commit_generator_log.display(),
            squash_prompt_log.display(),
        ),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--yolo", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feat: yolo merge"
    );
    assert_eq!(git_output(&repo.main, ["show", "HEAD:yolo.txt"]), "ship it");
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..main")],
        ),
        "1"
    );
    assert!(
        !commit_generator_log.exists(),
        "the intermediate commit generator ran"
    );
    let prompt = fs::read_to_string(&squash_prompt_log).unwrap();
    assert!(
        prompt.contains("diff --git a/yolo.txt b/yolo.txt"),
        "{prompt}"
    );
}

#[test]
fn merge_yolo_rebases_staged_changes_into_the_generated_squash() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    fs::write(
        repo.linked.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure merge target"]);
    fs::write(repo.main.join("target.txt"), "target only\n").unwrap();
    git(&repo.main, ["add", "target.txt"]);
    git(&repo.main, ["commit", "-m", "advance target"]);
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);
    fs::write(repo.linked.join("yolo.txt"), "ship it\n").unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--yolo", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(git_output(&repo.main, ["show", "HEAD:yolo.txt"]), "ship it");
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{target}..main")]
        ),
        "1"
    );
    let prompt = fs::read_to_string(&prompt_log).unwrap();
    assert!(
        prompt.contains("diff --git a/yolo.txt b/yolo.txt"),
        "{prompt}"
    );
    assert!(!prompt.contains("target only"), "{prompt}");
}

#[test]
fn merge_yolo_cleanup_retry_only_repeats_cleanup() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let generator_calls = xdg.path().join("generator-calls");
    let cleanup_calls = xdg.path().join("cleanup-calls");
    let allow_cleanup = xdg.path().join("allow-cleanup");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!(
            "merge:\n  generation:\n    command: \"printf x >> {} && cat >/dev/null && printf 'feat: durable yolo\\n'\"\n",
            generator_calls.display()
        ),
    )
    .unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "worktrees:\n  target-branch: main\nhooks:\n  pre-remove:\n    - name: cleanup gate\n      command: printf x >> {}; test -f {}\n",
            shell_quote(&cleanup_calls),
            shell_quote(&allow_cleanup),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure yolo lifecycle"]);
    fs::write(repo.linked.join("yolo.txt"), "ship it\n").unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--yolo"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let failed = run_pty_command(command, b"y\r");

    assert!(!failed.status.success(), "{}", failed.stderr);
    assert_eq!(failed.stdout, "");
    assert!(repo.linked.exists());
    assert!(generator_calls.exists(), "{}", failed.stderr);
    assert_eq!(fs::read(&generator_calls).unwrap(), b"x");
    assert_eq!(fs::read(&cleanup_calls).unwrap(), b"x");
    let integrated = git_output(&repo.main, ["rev-parse", "HEAD"]);

    fs::write(&allow_cleanup, "allow\n").unwrap();
    let retry = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--yolo"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), integrated);
    assert_eq!(fs::read(&generator_calls).unwrap(), b"x");
    assert_eq!(fs::read(&cleanup_calls).unwrap(), b"xx");
    assert!(!repo.linked.exists());
}

#[test]
fn merge_yolo_no_squash_uses_the_commit_generator() {
    let repo = Repository::new();
    fs::write(
        repo.linked.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure merge target"]);
    fs::write(repo.linked.join("yolo.txt"), "ship it\n").unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let generator_log = xdg.path().join("commit-generator-ran");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!(
            "commit:\n  generation:\n    command: 'touch {} && printf \"feat: yolo commit\\n\"'\n",
            generator_log.display(),
        ),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--yolo", "--no-squash", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(generator_log.exists(), "the commit generator did not run");
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feat: yolo commit"
    );
}

fn configure_pre_merge_hook(repo: &Repository, marker: &Path) {
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: validate\n      command: touch {}\n",
            shell_quote(marker)
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure pre-merge hook"]);
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "advance topic"]);
    fs::write(repo.main.join("target.txt"), "target\n").unwrap();
    git(&repo.main, ["add", "target.txt"]);
    git(&repo.main, ["commit", "-m", "advance target"]);
}

#[test]
fn merge_validation_hooks_stream_interactively_without_polluting_stdout() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        "hooks:\n  pre-merge:\n    - name: interactive validation\n      command: printf 'validation-ready\\n'; read leftover; read reply; printf 'validation:%s\\n' \"$reply\"\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(
        &repo.linked,
        ["commit", "-m", "configure interactive validation"],
    );

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let PtySession {
        child,
        mut master_writer,
        mut master_reader,
    } = start_pty_command(
        command,
        Winsize {
            ws_row: 24,
            ws_col: 600,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    );
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = master_reader.read_to_end(&mut bytes);
        bytes
    });
    master_writer.write_all(b"y\n").unwrap();
    master_writer.flush().unwrap();
    thread::sleep(Duration::from_millis(200));
    master_writer.write_all(b"accepted\n").unwrap();
    master_writer.flush().unwrap();
    drop(master_writer);
    let output = finish_pty_command(child, reader);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("validation-ready"), "{stderr}");
    assert!(stderr.contains("validation:accepted"), "{stderr}");
    assert_eq!(
        stderr
            .matches("Running pre-merge interactive validation:")
            .count(),
        1,
        "the hook command must be announced exactly once: {stderr}"
    );
}

#[test]
fn merge_validation_failure_preserves_order_worktree_and_recovery() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let order = repo.temp.path().join("merge-validation-order");
    let allow = repo.temp.path().join("allow-validation");
    fs::write(repo.main.join(".gitignore"), "/.pando.local.yaml\n").unwrap();
    git(&repo.main, ["add", ".gitignore"]);
    git(&repo.main, ["commit", "-m", "ignore local pando config"]);
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: shared first\n      command: printf 'shared:%s\\n' \"$PWD\" >> {}\n    - name: shared gate\n      command: printf 'gate:%s\\n' \"$PWD\" >> {}; test -f {}\n",
            shell_quote(&order),
            shell_quote(&order),
            shell_quote(&allow),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(
        &repo.linked,
        ["commit", "-m", "configure shared validation"],
    );
    fs::write(
        repo.main.join(".pando.local.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: local last\n      command: printf 'local:%s\\n' \"$PWD\" >> {}\n",
            shell_quote(&order)
        ),
    )
    .unwrap();
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let failed = run_pty_command(command, b"y\n");

    assert!(!failed.status.success());
    assert_eq!(failed.stdout, "");
    assert!(
        failed
            .stderr
            .contains("pre-merge hook failed with status 1")
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), main_before);
    assert!(repo.linked.exists());
    assert!(repo.main.join(".git/pando-state/lifecycle").exists());
    let topic = repo.linked.canonicalize().unwrap();
    let first_attempt = fs::read_to_string(&order).unwrap();
    assert_eq!(
        first_attempt,
        format!("shared:{}\ngate:{}\n", topic.display(), topic.display())
    );
    assert!(!first_attempt.contains("local:"));

    fs::write(&allow, "allow\n").unwrap();
    let retry = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(retry.stdout, b"");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "HEAD"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );
    assert_eq!(
        fs::read_dir(repo.main.join(".git/pando-state/lifecycle"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        fs::read_to_string(&order).unwrap(),
        format!(
            "shared:{}\ngate:{}\nshared:{}\ngate:{}\nlocal:{}\n",
            topic.display(),
            topic.display(),
            topic.display(),
            topic.display(),
            topic.display()
        )
    );
}

#[test]
fn merge_cleanup_hook_failure_retains_integrated_worktree_and_pending_recovery() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let allow = repo.temp.path().join("allow-cleanup");
    let hook_log = repo.temp.path().join("cleanup-hook-log");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-remove:\n    - name: cleanup gate\n      command: printf '%s\\n' \"$PWD\" >> {}; test -f {}\n    - name: cleanup later\n      command: printf later >> {}\n",
            shell_quote(&hook_log),
            shell_quote(&allow),
            shell_quote(&hook_log),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure cleanup hooks"]);
    let topic_head = git_output(&repo.linked, ["rev-parse", "HEAD"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let failed = run_pty_command(command, b"y\n");

    assert!(!failed.status.success());
    assert_eq!(failed.stdout, "");
    assert!(
        failed
            .stderr
            .contains("pre-remove hook failed with status 1")
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), topic_head);
    assert!(repo.linked.exists());
    let journal_dir = repo.main.join(".git/pando-state/lifecycle");
    let journal = fs::read_dir(&journal_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal: serde_json::Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
    assert_eq!(journal["cleanup_pending"], true);
    assert_eq!(
        fs::read_to_string(&hook_log).unwrap(),
        format!("{}\n", repo.linked.canonicalize().unwrap().display())
    );

    fs::write(&allow, "allow\n").unwrap();
    let retry = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(
        retry.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display()).as_bytes()
    );
    assert!(!repo.linked.exists());
    assert_eq!(fs::read_dir(journal_dir).unwrap().count(), 0);
}

#[test]
fn merge_decline_and_cancellation_leave_the_lifecycle_untouched() {
    for input in [b"n\n".as_slice(), b"\x1b".as_slice()] {
        let repo = Repository::new();
        let xdg = tempfile::tempdir().unwrap();
        let marker = xdg.path().join("hook-ran");
        configure_pre_merge_hook(&repo, &marker);
        let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);
        let target_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
        let worktrees_before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);

        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["merge", "--no-remove", "--no-squash"])
            .current_dir(&repo.linked)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        let output = run_pty_command(command, input);

        assert!(!output.status.success());
        assert_eq!(output.stdout, "");
        assert!(
            output.stderr.contains("pre-merge commands"),
            "{}",
            output.stderr
        );
        assert_eq!(
            git_output(&repo.linked, ["rev-parse", "HEAD"]),
            topic_before
        );
        assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target_before);
        assert_eq!(
            git_output(&repo.main, ["worktree", "list", "--porcelain"]),
            worktrees_before
        );
        assert!(!marker.exists());
        assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
        assert!(!xdg.path().join("pando/trust.json").exists());
        assert_eq!(
            git_output(&repo.linked, ["diff", "--cached", "--name-only"]),
            ""
        );
    }
}

#[test]
fn merge_approval_persists_before_the_lifecycle_runs() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let marker = xdg.path().join("hook-ran");
    configure_pre_merge_hook(&repo, &marker);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\n");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(marker.exists());
    assert!(xdg.path().join("pando/trust.json").exists());
    assert_eq!(git_output(&repo.main, ["show", "HEAD:topic.txt"]), "topic");
}

#[test]
fn merge_revalidates_a_hook_created_commit_without_replanning() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let marker = repo.temp.path().join("hook-created-commit");
    let runs = repo.temp.path().join("validation-runs");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: create generated commit once\n      command: printf 'run\\n' >> {}; test -f {} || (touch {}; touch generated.txt; git add generated.txt; git commit -m 'hook generated commit')\n",
            shell_quote(&runs),
            shell_quote(&marker),
            shell_quote(&marker),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(
        &repo.linked,
        ["commit", "-m", "configure generating validation"],
    );

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\n");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(fs::read_to_string(&runs).unwrap(), "run\nrun\n");
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "hook generated commit"
    );
    assert!(repo.main.join("generated.txt").exists());
}

#[test]
fn merge_rechecks_hook_trust_before_revalidating_a_new_commit() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let marker = repo.temp.path().join("hook-created-commit");
    let runs = repo.temp.path().join("validation-runs");
    let trust = xdg.path().join("pando/trust.json");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: revoke trust after generating\n      command: printf 'run\\n' >> {}; test -f {} || (touch {}; touch generated.txt; git add generated.txt; git commit -m 'hook generated commit'; rm {})\n",
            shell_quote(&runs),
            shell_quote(&marker),
            shell_quote(&marker),
            shell_quote(&trust),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure trust revocation"]);
    let target = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\n");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output
            .stderr
            .contains("hook trust changed before execution"),
        "{}",
        output.stderr
    );
    assert_eq!(fs::read_to_string(&runs).unwrap(), "run\n");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target);
}

#[test]
fn merge_invalidates_validation_when_the_target_advances() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let target = repo.main.canonicalize().unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: advance target\n      command: cd {} && git commit --allow-empty -m 'target advanced during validation'\n",
            shell_quote(&target),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(
        &repo.linked,
        ["commit", "-m", "configure target advancement"],
    );
    let topic = git_output(&repo.linked, ["rev-parse", "HEAD"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\n");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("target advanced during validation"),
        "{}",
        output.stderr
    );
    assert_ne!(git_output(&repo.main, ["rev-parse", "HEAD"]), topic);
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), topic);
}

#[test]
fn json_merge_reports_pre_merge_approval_before_mutation() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let marker = xdg.path().join("hook-ran");
    configure_pre_merge_hook(&repo, &marker);
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let target_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let worktrees_before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--no-squash", "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "merge.hook_approval_required");
    assert_eq!(value["context"]["approval"]["phase"], "pre-merge");
    assert_eq!(
        value["context"]["approval"]["commands"][0]["command"],
        format!("touch {}", shell_quote(&marker))
    );
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target_before);
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        worktrees_before
    );
    assert!(!marker.exists());
    assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
    assert!(!xdg.path().join("pando/trust.json").exists());
    assert_eq!(
        git_output(&repo.linked, ["diff", "--cached", "--name-only"]),
        ""
    );
}

#[test]
fn json_merge_reports_pre_remove_approval_before_mutation() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let marker = xdg.path().join("pre-remove-ran");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-remove:\n    - command: touch {}\n",
            shell_quote(&marker)
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure pre-remove hook"]);
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let target_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let worktrees_before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-squash", "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["error"]["code"], "merge.hook_approval_required");
    assert_eq!(value["context"]["approval"]["phase"], "pre-remove");
    assert_eq!(
        value["context"]["approval"]["commands"][0]["command"],
        format!("touch {}", shell_quote(&marker))
    );
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target_before);
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        worktrees_before
    );
    assert!(!marker.exists());
    assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
    assert!(!xdg.path().join("pando/trust.json").exists());
}

#[test]
fn merge_reprepares_before_requesting_ordered_pre_remove_approval() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let pre_merge_marker = xdg.path().join("pre-merge-ran");
    let pre_remove_marker = xdg.path().join("pre-remove-ran");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - command: touch {}\n  pre-remove:\n    - command: touch {}\n",
            shell_quote(&pre_merge_marker),
            shell_quote(&pre_remove_marker),
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(
        &repo.linked,
        ["commit", "-m", "configure ordered merge hooks"],
    );
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let target_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let worktrees_before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\nn\n");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let pre_merge = output.stderr.find("pre-merge commands").unwrap();
    let pre_remove = output.stderr.find("pre-remove commands").unwrap();
    assert!(pre_merge < pre_remove, "{}", output.stderr);
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target_before);
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        worktrees_before
    );
    assert!(!pre_merge_marker.exists());
    assert!(!pre_remove_marker.exists());
    assert!(!repo.main.join(".git/pando-state/lifecycle").exists());
    assert!(xdg.path().join("pando/trust.json").exists());
}

/// Writes a global config whose squash generator echoes a fixed message and
/// saves the prompt it received, so tests can assert on both.
fn squash_generator_config(xdg: &Path, prompt_log: &Path) {
    fs::create_dir_all(xdg.join("pando")).unwrap();
    fs::write(
        xdg.join("pando/config.yaml"),
        format!(
            "merge:\n  generation:\n    command: \"cat > {} && printf 'feat: squashed topic\\\\n\\\\n- collapsed the branch\\\\n'\"\n",
            prompt_log.display()
        ),
    )
    .unwrap();
}

/// Puts three commits on the topic worktree so a squash has something to collapse.
fn commit_three_on_topic(repo: &Repository) {
    for (index, name) in ["one.txt", "two.txt", "three.txt"].iter().enumerate() {
        fs::write(repo.linked.join(name), format!("{index}\n")).unwrap();
        git(&repo.linked, ["add", name]);
        git(&repo.linked, ["commit", "-m", &format!("change {index}")]);
    }
}

#[test]
fn merge_squashes_a_multi_commit_topic_into_one_generated_commit() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Squash"), "{stderr}");
    // Three commits collapsed into exactly one commit on top of the target.
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..HEAD")]
        ),
        "1"
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feat: squashed topic"
    );
    // Every file from every collapsed commit survived the squash.
    for name in ["one.txt", "two.txt", "three.txt"] {
        assert_eq!(
            git_output(&repo.main, ["show", &format!("HEAD:{name}")]).len(),
            1
        );
    }
    // The generator saw the branch context, not a staged-diff prompt.
    let prompt = fs::read_to_string(&prompt_log).unwrap();
    for expected in ["change 0", "change 2", "three.txt", "Merging into: main"] {
        assert!(
            prompt.contains(expected),
            "prompt missing {expected:?}:\n{prompt}"
        );
    }
}

/// The squash message must reach the rail the way `commit` shows its generated
/// message: a colon-suffixed completion followed by the bold-subject message.
#[test]
fn merge_prints_the_generated_squash_message_on_the_rail() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);

    let mut merge = Command::cargo_bin("pando").unwrap();
    merge
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("CLICOLOR_FORCE", "1");
    let output = run_terminal_command(merge);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = &output.stderr;
    for heading in [
        "Generating squash commit message...",
        "Generated squash commit message:",
    ] {
        assert!(stderr.contains(heading), "missing {heading:?}: {stderr}");
    }
    // The subject uses the same bold treatment `commit` gives a generated message.
    assert!(
        stderr.contains(&forced_style(
            pando::ui::worktree_data_style().bold(),
            "feat: squashed topic"
        )),
        "{stderr}"
    );
    let plain = console::strip_ansi_codes(stderr);
    // The body is shown too, not just the subject.
    assert!(plain.contains("- collapsed the branch"), "{plain}");
    // The message is rendered before the collapse it describes.
    let generated = plain.find("Generated squash commit message:").unwrap();
    let squashing = plain.find("Squashing 3 commits").unwrap();
    assert!(
        generated < squashing,
        "the message came after the collapse:\n{plain}"
    );
    assert_eq!(
        plain.matches("Generated squash commit message").count(),
        1,
        "generation completion printed more than once: {plain}"
    );
    // Like `commit`, the squash does not echo Git's own commit transcript; the
    // rendered message and the fast-forward's diffstat already cover it.
    assert!(
        !plain.contains("] feat: squashed topic"),
        "git's commit transcript duplicated the message:\n{plain}"
    );
}

/// Nothing is generated or printed when there is no squash to describe.
#[test]
fn merge_prints_no_squash_message_when_it_does_not_squash() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    fs::write(repo.linked.join("solo.txt"), "solo\n").unwrap();
    git(&repo.linked, ["add", "solo.txt"]);
    git(&repo.linked, ["commit", "-m", "hand written subject"]);

    let mut merge = Command::cargo_bin("pando").unwrap();
    merge
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("CLICOLOR_FORCE", "1");
    let output = run_terminal_command(merge);

    assert!(output.status.success(), "{}", output.stderr);
    let plain = console::strip_ansi_codes(&output.stderr);
    assert!(!plain.contains("squash commit message"), "{plain}");
}

#[test]
fn merge_no_squash_preserves_every_topic_commit() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--no-squash"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..HEAD")]
        ),
        "3"
    );
    assert!(
        !prompt_log.exists(),
        "the generator ran despite --no-squash"
    );
}

#[test]
fn merge_config_can_disable_squashing() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "merge:\n  squash: false\n",
    )
    .unwrap();
    commit_three_on_topic(&repo);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..HEAD")]
        ),
        "3"
    );
}

#[test]
fn merge_leaves_a_single_commit_topic_and_its_message_alone() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    fs::write(repo.linked.join("solo.txt"), "solo\n").unwrap();
    git(&repo.linked, ["add", "solo.txt"]);
    git(&repo.linked, ["commit", "-m", "hand written subject"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "hand written subject"
    );
    assert!(
        !prompt_log.exists(),
        "a single-commit topic invoked the generator"
    );
}

#[test]
fn merge_squash_generator_overflow_stops_before_history_or_validation() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "merge:\n  generation:\n    command: dd if=/dev/zero bs=1024 count=80 2>/dev/null; cat >/dev/null\n",
    )
    .unwrap();
    commit_three_on_topic(&repo);
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let target_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_remove": true}
    });

    let output = json_command_with_env(
        &repo.linked,
        &["merge", "--input-output", "json"],
        Some(&request),
        &[("XDG_CONFIG_HOME", xdg.path())],
    );

    assert!(!output.status.success());
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "merge.execution_failed");
    assert_eq!(response["context"]["phase"], "squash");
    for action in ["pre_merge_hooks", "fast_forward_merge", "remove_worktree"] {
        let effect = response["effects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|effect| effect["action"] == action)
            .unwrap_or_else(|| panic!("missing {action} effect"));
        assert_eq!(effect["attempted"], false, "{action}");
    }
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), target_before);
}

#[test]
fn merge_refuses_to_squash_without_a_configured_generator() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    commit_three_on_topic(&repo);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--no-squash"), "{stderr}");
    assert!(stderr.contains("generation.command"), "{stderr}");
    // The refusal is a preflight, so nothing moved.
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), main_before);
}

#[test]
fn merge_squash_falls_back_to_the_commit_generator() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: 'printf \"feat: reused generator\\n\"'\n",
    )
    .unwrap();
    commit_three_on_topic(&repo);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feat: reused generator"
    );
}

#[test]
fn merge_squashes_after_rebasing_onto_an_advanced_target() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);
    // Advance the target so the merge must rebase before it can squash.
    fs::write(repo.main.join("target.txt"), "target\n").unwrap();
    git(&repo.main, ["add", "target.txt"]);
    git(&repo.main, ["commit", "-m", "target moved"]);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // One squashed commit sits directly on the advanced target.
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..HEAD")]
        ),
        "1"
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feat: squashed topic"
    );
    // The squash ran against replayed history, so the target's own commit is
    // not part of what the generator was asked to summarize.
    let prompt = fs::read_to_string(&prompt_log).unwrap();
    assert!(!prompt.contains("target moved"), "{prompt}");
}

#[test]
fn json_merge_dry_run_reports_the_squash_effect_without_mutating() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--dry-run", "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["policy"]["no_squash"], false);
    assert_eq!(value["context"]["squashes"], true);
    assert_eq!(value["context"]["squash_commits"], 3);
    let squash = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "squash")
        .expect("the squash effect is reported");
    assert_eq!(squash["attempted"], false);
    assert_eq!(squash["details"]["applicable"], true);
    assert_eq!(squash["details"]["commits"], 3);
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert!(!prompt_log.exists());
}

/// Agents only ever see JSON, so pin down where the generated squash message
/// is reachable from: a bounded, squash-attributed diagnostic, not `result`.
#[test]
fn json_merge_exposes_the_squash_message_only_in_diagnostics() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    // The structured result stays a lifecycle outcome; it carries no message.
    assert!(value["result"].get("message").is_none());
    let diagnostics = value["diagnostics"].as_array().unwrap();
    let squash = diagnostics
        .iter()
        .filter(|d| d["source"] == "squash")
        .map(|d| d["content"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        squash.contains("feat: squashed topic"),
        "the generated message is not recoverable from diagnostics:\n{squash}"
    );
    assert!(squash.len() <= 16 * 1024, "squash diagnostic was unbounded");
}

#[test]
fn json_merge_resumes_every_interrupted_squash_boundary_without_regeneration() {
    for (first, second) in [
        ("reset", "--soft"),
        ("commit", "--cleanup=verbatim"),
        ("show", "--no-patch"),
    ] {
        let repo = Repository::new();
        let xdg = tempfile::tempdir().unwrap();
        let calls = xdg.path().join("generator-calls");
        fs::create_dir_all(xdg.path().join("pando")).unwrap();
        fs::write(
            xdg.path().join("pando/config.yaml"),
            format!(
                "merge:\n  generation:\n    command: \"printf x >> {} && cat >/dev/null && printf 'feat: recovered squash\\n\\n- reused the checkpoint\\n'\"\n",
                calls.display()
            ),
        )
        .unwrap();
        commit_three_on_topic(&repo);
        let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
        let (_fake_bin, path, real_git) = failing_git(first, second);
        let request = serde_json::json!({
            "schema_version": 1,
            "input": {"no_remove": true}
        });

        let interrupted = json_command_with_env(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&request),
            &[
                ("XDG_CONFIG_HOME", xdg.path()),
                ("PATH", Path::new(&path)),
                ("REAL_GIT", &real_git),
            ],
        );
        assert!(!interrupted.status.success(), "{first} {second}");
        assert_eq!(fs::read(&calls).unwrap(), b"x", "{first} {second}");

        let resumed = json_command_with_env(
            &repo.linked,
            &["merge", "--input-output", "json"],
            Some(&request),
            &[("XDG_CONFIG_HOME", xdg.path())],
        );
        assert!(
            resumed.status.success(),
            "{first} {second}: stdout={} stderr={}",
            String::from_utf8_lossy(&resumed.stdout),
            String::from_utf8_lossy(&resumed.stderr)
        );
        let value = assert_json_pure(&resumed);
        assert_eq!(value["status"], "success");
        assert_eq!(fs::read(&calls).unwrap(), b"x", "{first} {second}");
        assert_eq!(
            git_output(
                &repo.main,
                ["rev-list", "--count", &format!("{main_before}..HEAD")]
            ),
            "1",
            "{first} {second}"
        );
        assert_eq!(
            git_output(&repo.main, ["log", "-1", "--format=%s"]),
            "feat: recovered squash",
            "{first} {second}"
        );
    }
}

#[test]
fn merge_retry_after_completed_squash_does_not_collapse_twice() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let calls = xdg.path().join("generator-calls");
    let allow = repo.temp.path().join("allow-validation");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!(
            "merge:\n  generation:\n    command: \"printf x >> {} && cat >/dev/null && printf 'feat: durable squash\\n\\n- persisted completion\\n'\"\n",
            calls.display()
        ),
    )
    .unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-merge:\n    - name: validation gate\n      command: test -f {}\n",
            allow.display()
        ),
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure validation gate"]);
    commit_three_on_topic(&repo);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let failed = run_pty_command(command, b"y\r");
    assert!(!failed.status.success());
    assert_eq!(fs::read(&calls).unwrap(), b"x");
    let collapsed = git_output(&repo.linked, ["rev-parse", "HEAD"]);

    fs::write(&allow, "allow\n").unwrap();
    let retry = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(fs::read(&calls).unwrap(), b"x");
    assert_eq!(git_output(&repo.linked, ["rev-parse", "HEAD"]), collapsed);
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..HEAD")]
        ),
        "1"
    );
}

#[test]
fn json_merge_squashes_by_default_like_the_human_path() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let prompt_log = xdg.path().join("prompt.txt");
    squash_generator_config(xdg.path(), &prompt_log);
    commit_three_on_topic(&repo);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["merge", "--input-output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_json_command(
        command,
        Some(&serde_json::json!({"schema_version":1,"input":{"no_remove":true}})),
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["status"], "success");
    let squash = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "squash")
        .expect("the squash effect is reported");
    assert_eq!(squash["attempted"], true);
    assert_eq!(squash["completed"], true);
    assert_eq!(
        git_output(
            &repo.main,
            ["rev-list", "--count", &format!("{main_before}..HEAD")]
        ),
        "1"
    );
    assert_eq!(
        git_output(&repo.main, ["log", "-1", "--format=%s"]),
        "feat: squashed topic"
    );
}

/// The squash inherits `commit.generation.command`, but not its approval. A
/// shared commit generator must still clear `trust merge-approve` before the
/// merge lifecycle will execute it.
#[test]
fn merge_does_not_inherit_commit_generator_approval_for_the_squash() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        "commit:\n  generation:\n    command: 'printf \"feat: shared commit generator\\n\"'\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure shared generator"]);
    commit_three_on_topic(&repo);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("trust merge-approve"), "{stderr}");
}

/// A shared (committed) generator is untrusted until approved. The refusal must
/// come before the rebase, not after it has already rewritten the topic.
#[test]
fn merge_refuses_an_untrusted_shared_squash_generator_before_rebasing() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::write(
        repo.linked.join(".pando.yaml"),
        "merge:\n  generation:\n    command: 'printf \"feat: shared\\n\"'\n",
    )
    .unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure shared generator"]);
    commit_three_on_topic(&repo);
    // Advance the target so a rebase would be required if preflight let it through.
    fs::write(repo.main.join("target.txt"), "target\n").unwrap();
    git(&repo.main, ["add", "target.txt"]);
    git(&repo.main, ["commit", "-m", "target moved"]);
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("trust merge-approve"), "{stderr}");
    // The topic is untouched: no rebase happened before the refusal.
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
}

#[test]
fn json_trust_merge_leaves_answer_structurally_instead_of_panicking() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "merge:\n  generation:\n    command: my-generator\n",
    )
    .unwrap();

    let status = trust_json(&repo, &xdg, "merge-status");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value = assert_json_pure(&status);
    assert_eq!(value["command"], "trust.merge_status");
    // A global generator is user-controlled, so no approval identity applies.
    assert_eq!(value["result"]["state"], "user_controlled");
    assert_eq!(value["result"]["source"], "global");

    let reset = trust_json(&repo, &xdg, "merge-reset");
    let value = assert_json_pure(&reset);
    assert_eq!(value["result"]["outcome"], "already_reset");

    // JSON never grants approval; it hands back a human-only next step.
    let approve = trust_json(&repo, &xdg, "merge-approve");
    assert!(!approve.status.success());
    let value = assert_json_pure(&approve);
    assert_eq!(value["error"]["code"], "trust.approval_required");
    assert_eq!(
        value["next_steps"][0]["action"],
        "trust.approve_merge_generator"
    );
    assert_eq!(
        value["next_steps"][0]["invocation"]["argv"][2],
        "merge-approve"
    );
    assert!(
        !xdg.path().join("pando/trust.json").exists(),
        "structured approval must not persist trust"
    );
}

#[test]
fn concurrent_trust_approvals_preserve_both_repository_identities() {
    let first = Repository::new();
    let second = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        first.linked.join(".pando.yaml"),
        "commit:\n  generation:\n    command: 'printf first'\n",
    )
    .unwrap();
    fs::write(
        second.linked.join(".pando.yaml"),
        "commit:\n  generation:\n    command: 'printf second'\n",
    )
    .unwrap();
    let padding = (0..20_000)
        .map(|index| {
            (
                format!("padding-{index:05}"),
                serde_json::Value::String(format!("hash-{index:05}")),
            )
        })
        .collect::<serde_json::Map<_, _>>();
    fs::write(
        xdg.path().join("pando/trust.json"),
        serde_json::to_vec(&serde_json::json!({
            "repositories": padding,
            "commit_generators": {},
            "pr_generators": {},
            "merge_generators": {}
        }))
        .unwrap(),
    )
    .unwrap();

    let approval = |repo: &Repository| {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["trust", "commit-approve"])
            .current_dir(&repo.linked)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        command
    };
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let first_barrier = std::sync::Arc::clone(&barrier);
    let first_command = approval(&first);
    let first_run = thread::spawn(move || {
        first_barrier.wait();
        run_pty_command(first_command, b"y\r")
    });
    let second_barrier = std::sync::Arc::clone(&barrier);
    let second_command = approval(&second);
    let second_run = thread::spawn(move || {
        second_barrier.wait();
        run_pty_command(second_command, b"y\r")
    });
    barrier.wait();
    let first_output = first_run.join().unwrap();
    let second_output = second_run.join().unwrap();
    assert!(first_output.status.success(), "{}", first_output.stderr);
    assert!(second_output.status.success(), "{}", second_output.stderr);

    let trust: serde_json::Value =
        serde_json::from_slice(&fs::read(xdg.path().join("pando/trust.json")).unwrap()).unwrap();
    assert_eq!(trust["commit_generators"].as_object().unwrap().len(), 2);
}

/// `pr-*` has no JSON implementation. It must refuse structurally rather than
/// panicking on an unmatched trust leaf.
#[test]
fn json_trust_rejects_an_unimplemented_leaf_without_panicking() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let output = trust_json(&repo, &xdg, "pr-status");

    assert!(!output.status.success());
    assert_ne!(
        output.status.code(),
        Some(101),
        "the leaf panicked instead of answering"
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "trust.json_unsupported");
}

fn trust_json(repo: &Repository, xdg: &TempDir, subcommand: &str) -> std::process::Output {
    Command::cargo_bin("pando")
        .unwrap()
        .args(["trust", subcommand, "--output", "json"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap()
}

#[test]
fn pr_request_mode_preserves_request_id_on_version_failure() {
    let repo = Repository::new();
    let mut child = Command::cargo_bin("pando")
        .unwrap()
        .args(["pr", "create", "--input-output", "json"])
        .current_dir(&repo.linked)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"schema_version":2,"request_id":"pr-40","input":{"title":"T","description":"B"}}"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stderr, b"");
    let response = assert_json_pure(&output);
    assert_eq!(response["command"], "pr.create");
    assert_eq!(response["request_id"], "pr-40");
    assert_eq!(response["error"]["code"], "json.unsupported_schema_version");
}

#[test]
fn pr_request_mode_rejects_invalid_documents_with_one_failed_response() {
    let repo = Repository::new();
    for input in [
        br"{".as_slice(),
        br#"{"schema_version":1,"input":{"title":"T","description":"B","unknown":true}}"#,
        br#"{"schema_version":1,"input":{"title":"T","description":"B"}} trailing"#,
    ] {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["pr", "create", "--input-output", "json"])
            .current_dir(&repo.linked)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = run_raw_json_command(command, input);

        assert!(
            !output.status.success(),
            "input={}",
            String::from_utf8_lossy(input)
        );
        assert_eq!(output.stderr, b"");
        let response = assert_json_pure(&output);
        assert_eq!(response["command"], "pr.create");
        assert_eq!(response["error"]["code"], "json.invalid_request");
    }
}

#[test]
fn pr_request_mode_rejects_an_argv_base() {
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "pr",
            "create",
            "--input-output",
            "json",
            "--base",
            "feature-a",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "json.invalid_request");
    assert!(
        response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("input.base")
    );
}

#[test]
fn pr_exact_leaf_help_describes_the_pr_contract() {
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["pr", "create", "--help", "--output", "json"])
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(output.stderr, b"");
    let response = assert_json_pure(&output);
    assert_eq!(response["command"], "pr.create");
    let result = &response["result"];
    assert!(
        result["request_schema"]
            .to_string()
            .contains("description_file")
    );
    assert!(
        result["request_schema"]["$defs"]["Request"]["properties"]
            .get("base")
            .is_some()
    );
    assert!(result["result_schema"].to_string().contains("head_branch"));
    assert!(result["result_schema"].to_string().contains("base_source"));
    assert!(
        result["result_schema"]
            .to_string()
            .contains("base_publication_checked")
    );
    let error_codes = result["error_codes"].as_array().unwrap();
    for code in [
        "provider.creation_failed",
        "pr.invalid_base",
        "pr.base_unpublished",
        "pr.base_verification_failed",
    ] {
        assert!(
            error_codes.iter().any(|entry| entry == code),
            "missing {code}"
        );
    }
    assert!(
        result["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action == "retry")
    );
}

#[test]
fn pr_missing_metadata_generator_fails_before_dirty_worktree_handling() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::write(repo.linked.join("dirty.txt"), "dirty\n").unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["pr", "create"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert!(!output.status.success());
    assert!(stderr.contains("pr.generator_unavailable"), "{stderr}");
    assert!(
        stderr.contains("provide both --title and --description"),
        "{stderr}"
    );
    assert!(!stderr.contains("uncommitted changes"), "{stderr}");
    assert!(!stderr.contains("Commit all changes"), "{stderr}");
    assert!(repo.linked.join("dirty.txt").is_file());
    assert_eq!(
        git_output(&repo.linked, ["status", "--porcelain"]),
        "?? dirty.txt"
    );
}

#[test]
fn pr_generator_overflow_is_bounded_and_stops_before_publication() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main:main"]);
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "pr:\n  generation:\n    command: dd if=/dev/zero bs=1024 count=80 2>/dev/null | cat >&2; cat >/dev/null; printf '# Unreachable\\n\\nBody\\n'\n",
    )
    .unwrap();
    let request = serde_json::json!({"schema_version": 1, "input": {}});

    let output = json_command_with_env(
        &repo.linked,
        &["pr", "create", "--input-output", "json"],
        Some(&request),
        &[
            ("XDG_CONFIG_HOME", xdg.path()),
            ("PATH", Path::new(&path)),
            ("TEA_CAPTURE", &capture),
            ("TEA_CREATED", &created),
        ],
    );

    assert!(!output.status.success());
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "pr.generator_failed");
    assert!(
        response["diagnostics"][0]["content"]
            .as_str()
            .unwrap()
            .len()
            < 1024
    );
    assert_eq!(response["effects"], serde_json::json!([]));
    assert!(!created.exists());
    assert_eq!(
        git_output(&bare, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/main"
    );
    let invocations = fs::read_to_string(capture).unwrap();
    assert!(!invocations.contains("pulls create"), "{invocations}");
}

fn configure_test_forge_remote(repo: &Repository) -> PathBuf {
    git(
        &repo.main,
        [
            "remote",
            "add",
            "origin",
            "ssh://git@forge.example/alice/project.git",
        ],
    );
    let main_head = git_output(&repo.main, ["rev-parse", "main"]);
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/main", &main_head],
    );
    git(
        &repo.main,
        ["branch", "--set-upstream-to=origin/main", "main"],
    );
    let bare = repo.temp.path().join("forge.git");
    fs::create_dir(&bare).unwrap();
    git(&bare, ["init", "--bare"]);
    // Keep the forge URL visible to Pando, and route both Git transports to
    // local bare fixtures without making a network connection.
    let ssh = repo.temp.path().join("fixture-ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
for arg do command=$arg; done
case "$command" in
  "git-upload-pack "*)
    case "$FIXTURE_LOOKUP" in
      fail) printf 'fixture transport unavailable\n' >&2; exit 1 ;;
      overflow) dd if=/dev/zero bs=1024 count=80 >&2 2>/dev/null; exit 1 ;;
      stall) exec sleep 60 ;;
    esac
    service=git-upload-pack ;;
  "git-receive-pack "*) service=git-receive-pack ;;
  *) exit 1 ;;
esac
case "$command" in
  *alice/project.git\') target=forge.git ;;
  *bob/fork.git\') target=fork.git ;;
  *) exit 1 ;;
esac
exec "$service" "$(dirname "$0")/$target"
"#,
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &repo.main,
        ["config", "core.sshCommand", &format!("'{}'", ssh.display())],
    );
    bare
}

fn fake_tea_without_created_url(repo: &Repository) -> (PathBuf, PathBuf, PathBuf) {
    let fake_bin = repo.temp.path().join("tea-bin");
    fs::create_dir(&fake_bin).unwrap();
    let capture = repo.temp.path().join("tea-args");
    let created = repo.temp.path().join("tea-created");
    let tea = fake_bin.join("tea");
    fs::write(
        &tea,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEA_CAPTURE"
case "$1" in
  --version) printf 'Version: 0.15.0\n' ;;
  login) printf '[{"name":"forge","url":"https://forge.example","ssh_host":"forge.example","user":"alice","default":"true"}]\n' ;;
  pulls)
    case "$2" in
      list)
        if test -f "$TEA_CREATED"; then
          printf '[{"url":"https://forge.example/alice/project/pulls/42","base":"%s","head":"%s"}]\n' "${TEA_BASE:-main}" "${TEA_HEAD:-feature}"
        else
          printf '[]\n'
        fi
        ;;
      create)
        if test -n "$TEA_FAIL_CREATE"; then
          printf '%s\n' "$TEA_FAIL_CREATE" >&2
          exit 1
        fi
        touch "$TEA_CREATED"
        printf '# #42 Add tea provider (open)\n'
        ;;
      *) exit 2 ;;
    esac
    ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&tea, fs::Permissions::from_mode(0o755)).unwrap();
    (fake_bin, capture, created)
}

#[test]
fn pr_recovers_created_url_when_tea_does_not_print_it() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main"]);
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let xdg = tempfile::tempdir().unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "--output",
            "json",
            "pr",
            "create",
            "--title",
            "Add tea provider",
            "--description",
            "Support Gitea and Forgejo.",
        ])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("PATH", path)
        .env("TEA_CAPTURE", &capture)
        .env("TEA_CREATED", &created)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = assert_json_pure(&output);
    assert_eq!(response["status"], "success");
    assert_eq!(response["result"]["outcome"], "created");
    assert_eq!(
        response["result"]["url"],
        "https://forge.example/alice/project/pulls/42"
    );
    assert_eq!(response["result"]["provider"], "tea");
    assert_eq!(response["result"]["draft"], true);
    assert_eq!(response["effects"][0]["action"], "git.push");
    assert_eq!(response["effects"][0]["completed"], true);
    assert_eq!(response["effects"][1]["action"], "provider.create");
    assert_eq!(response["effects"][1]["completed"], true);
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/feature"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );

    let invocations = fs::read_to_string(capture).unwrap();
    assert!(invocations.contains("--version"), "{invocations}");
    assert!(
        invocations.contains("login list --output json"),
        "{invocations}"
    );
    let list_command = "pulls list --login forge --repo alice/project --state open --fields url,base,head --output json --page 1 --limit 100";
    assert_eq!(
        invocations.matches(list_command).count(),
        2,
        "tea should be queried before creation and again to recover the missing URL: {invocations}"
    );
    assert!(
        invocations.contains(
            "pulls create --login forge --remote origin --base main --head feature --title WIP: Add tea provider --description Support Gitea and Forgejo."
        ),
        "{invocations}"
    );
}

fn fake_gh(repo: &Repository) -> (PathBuf, PathBuf) {
    let fake_bin = repo.temp.path().join("gh-bin");
    fs::create_dir(&fake_bin).unwrap();
    let capture = repo.temp.path().join("gh-args");
    let gh = fake_bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$GH_CAPTURE"
case "$1 $2" in
  '--version ') printf 'gh version 2.0.0\n' ;;
  'auth status') exit 0 ;;
  'pr list') printf '[]\n' ;;
  'pr create') printf 'https://github.com/alice/project/pull/42\n' ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
    (fake_bin, capture)
}

#[test]
fn pr_explicit_base_is_previewed_and_created_by_both_providers() {
    for provider in ["github", "tea"] {
        let repo = Repository::new();
        let bare = configure_test_forge_remote(&repo);
        let (fake_bin, capture, url, create_args, created) = if provider == "github" {
            git(
                &repo.main,
                [
                    "remote",
                    "set-url",
                    "origin",
                    "git@github.com:alice/project.git",
                ],
            );
            let (bin, capture) = fake_gh(&repo);
            (
                bin,
                capture,
                "https://github.com/alice/project/pull/42",
                "pr create --repo alice/project --base feature-a --head feature-b",
                None,
            )
        } else {
            let (bin, capture, created) = fake_tea_without_created_url(&repo);
            (
                bin,
                capture,
                "https://forge.example/alice/project/pulls/42",
                "pulls create --login forge --remote origin --base feature-a --head feature-b",
                Some(created),
            )
        };
        git(&repo.main, ["branch", "feature-a"]);
        git(&repo.main, ["push", "-u", "origin", "feature-a"]);
        git(&repo.linked, ["branch", "-m", "feature-b"]);
        let base_before = git_output(&bare, ["rev-parse", "refs/heads/feature-a"]);
        let xdg = tempfile::tempdir().unwrap();
        let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
        let command = || {
            let mut cmd = Command::cargo_bin("pando").unwrap();
            cmd.args([
                "pr",
                "create",
                "--base",
                "feature-a",
                "--force",
                "--title",
                "Stacked change",
                "--description",
                "Build on feature-a.",
            ])
            .current_dir(&repo.linked)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("PATH", &path)
            .env("GH_CAPTURE", &capture)
            .env("TEA_CAPTURE", &capture)
            .env("TEA_BASE", "feature-a")
            .env("TEA_HEAD", "feature-b");
            if let Some(created) = &created {
                cmd.env("TEA_CREATED", created);
            }
            cmd
        };
        let output = command().arg("--dry-run").output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{provider}: {stderr}");
        assert_eq!(output.stdout, b"");
        assert!(
            stderr.contains("feature-a") && stderr.contains("argument"),
            "{stderr}"
        );
        assert_eq!(
            git_output(&bare, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
            "refs/heads/feature-a"
        );
        assert!(stderr.contains("Base publication not checked"), "{stderr}");
        assert!(!capture.exists(), "preview must not call the provider");

        let output = command().output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{provider}: {stderr}");
        assert_eq!(output.stdout, b"");
        assert!(stderr.contains(url), "{stderr}");
        let invocations = fs::read_to_string(&capture).unwrap();
        assert_eq!(invocations.matches(create_args).count(), 1, "{invocations}");
        if provider == "github" {
            assert!(
                invocations
                    .contains("pr list --repo alice/project --head feature-b --base feature-a"),
                "{invocations}"
            );
        }
        assert_eq!(
            git_output(&bare, ["rev-parse", "refs/heads/feature-a"]),
            base_before
        );
        assert_eq!(
            git_output(&bare, ["rev-parse", "refs/heads/feature-b"]),
            git_output(&repo.linked, ["rev-parse", "HEAD"])
        );
    }
}

#[test]
fn pr_uses_the_recorded_parent_and_reports_it_even_when_overridden() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(
        &repo.main,
        [
            "remote",
            "set-url",
            "origin",
            "git@github.com:alice/project.git",
        ],
    );
    git(&repo.main, ["branch", "stack/parent"]);
    git(&repo.main, ["push", "origin", "stack/parent"]);
    let xdg = config_home_with(&repo.temp.path().join("topics"), "  target-branch: main\n");
    let child = &repo.linked;
    let tip = git_output(&repo.main, ["rev-parse", "stack/parent"]);
    git(
        &repo.main,
        ["config", "--local", "branch.feature.pando-parent-tip", &tip],
    );
    git(
        &repo.main,
        [
            "config",
            "--local",
            "branch.feature.pando-parent",
            "stack/parent",
        ],
    );
    commit_feature_change(&repo);
    let (fake_bin, capture) = fake_gh(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let run = |args: &[&str]| {
        Command::cargo_bin("pando")
            .unwrap()
            .args([
                "pr",
                "create",
                "--title",
                "Child",
                "--description",
                "Stacked",
            ])
            .args(args)
            .current_dir(child)
            .env("PATH", &path)
            .env("GH_CAPTURE", &capture)
            .env("HOME", repo.temp.path())
            .env("XDG_CONFIG_HOME", xdg.path())
            .output()
            .unwrap()
    };
    let preview = run(&["--dry-run", "--output", "json"]);
    assert!(preview.status.success(), "{preview:?}");
    let value = assert_json_pure(&preview);
    assert_eq!(value["result"]["base_source"], "parent");
    assert_eq!(value["result"]["base_branch"], "stack/parent");
    assert_eq!(value["result"]["parent_branch"], "stack/parent");
    assert_eq!(
        git_output(&bare, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/stack/parent"
    );

    let published = run(&["--output", "json"]);
    assert!(published.status.success(), "{published:?}");
    let value = assert_json_pure(&published);
    assert_eq!(value["result"]["base_source"], "parent");
    assert_eq!(value["result"]["base_branch"], "stack/parent");
    assert!(
        fs::read_to_string(&capture)
            .unwrap()
            .contains("pr create --repo alice/project --base stack/parent --head feature")
    );
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/feature"]),
        git_output(child, ["rev-parse", "HEAD"])
    );
    assert_eq!(
        git_output(child, ["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/feature"
    );
    assert_eq!(
        git_output(child, ["config", "--local", "branch.feature.pando-parent"]),
        "stack/parent"
    );

    git(&repo.main, ["branch", "-D", "stack/parent"]);
    let broken = run(&["--dry-run", "--output", "json"]);
    assert_eq!(broken.status.code(), Some(1));
    let value = assert_json_pure(&broken);
    assert_eq!(value["error"]["code"], "pr.parent_unavailable");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("--base")
            && message.contains("git config --local --unset-all 'branch.feature.pando-parent'")
    );
    let override_preview = run(&["--dry-run", "--base", "main", "--output", "json"]);
    assert!(override_preview.status.success(), "{override_preview:?}");
    let value = assert_json_pure(&override_preview);
    assert_eq!(value["result"]["base_source"], "argument");
    assert_eq!(value["result"]["base_branch"], "main");
    assert_eq!(value["result"]["parent_branch"], "stack/parent");
}

#[test]
fn pr_rejects_a_deleted_remote_base_even_with_a_stale_tracking_ref() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["branch", "stack/base"]);
    git(&repo.main, ["push", "origin", "stack/base"]);
    let tracking = git_output(&repo.main, ["rev-parse", "refs/remotes/origin/stack/base"]);
    git(
        &bare,
        ["update-ref", "refs/tags/refs/heads/stack/base", &tracking],
    );
    git(
        &bare,
        [
            "update-ref",
            "refs/heads/nested/refs/heads/stack/base",
            &tracking,
        ],
    );
    git(&bare, ["update-ref", "-d", "refs/heads/stack/base"]);
    let before = git_output(&bare, ["for-each-ref", "--format=%(refname) %(objectname)"]);
    let (bin, capture, created) = fake_tea_without_created_url(&repo);
    let trace = repo.temp.path().join("git-trace");

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "pr",
            "create",
            "--output",
            "json",
            "--base",
            "stack/base",
            "--title",
            "Stacked PR",
            "--description",
            "Use the exact branch.",
        ])
        .current_dir(&repo.linked)
        .env("HOME", repo.temp.path())
        .env("XDG_CONFIG_HOME", repo.temp.path())
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("TEA_CAPTURE", &capture)
        .env("TEA_CREATED", &created)
        .env("TEA_BASE", "stack/base")
        .env("GIT_TRACE", &trace)
        .output()
        .unwrap();

    let response = assert_json_pure(&output);
    assert_eq!(output.status.code(), Some(1), "{response}");
    assert_eq!(
        response["error"]["code"], "pr.base_unpublished",
        "{response}"
    );
    assert_eq!(response["effects"], serde_json::json!([]));
    assert!(!capture.exists());
    let commands = fs::read_to_string(trace).unwrap();
    assert_eq!(
        commands.matches("built-in: git ls-remote").count(),
        1,
        "{commands}"
    );
    assert!(
        !commands.contains("built-in: git push") && !commands.contains("built-in: git fetch"),
        "{commands}"
    );
    assert_eq!(
        git_output(&bare, ["for-each-ref", "--format=%(refname) %(objectname)"]),
        before
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "refs/remotes/origin/stack/base"]),
        tracking
    );
}

#[test]
fn pr_base_lookup_failures_are_typed_bounded_and_prevent_publication() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main"]);
    let (bin, capture, created) = fake_tea_without_created_url(&repo);
    let trace = repo.temp.path().join("git-trace");

    for (mode, detail) in [
        ("fail", "fixture transport unavailable"),
        ("overflow", "stderr exceeded the 65536-byte limit"),
        ("stall", "did not finish within"),
    ] {
        let output = assert_cmd::Command::from_std(Command::cargo_bin("pando").unwrap())
            .args([
                "pr",
                "create",
                "--output",
                "json",
                "--title",
                "Topic",
                "--description",
                "Body",
            ])
            .current_dir(&repo.linked)
            .env("HOME", repo.temp.path())
            .env("XDG_CONFIG_HOME", repo.temp.path())
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("TEA_CAPTURE", &capture)
            .env("TEA_CREATED", &created)
            .env("GIT_TRACE", &trace)
            .env("FIXTURE_LOOKUP", mode)
            .timeout(Duration::from_secs(25))
            .output()
            .unwrap();
        let response = assert_json_pure(&output);
        assert_eq!(output.status.code(), Some(1), "{mode}: {response}");
        assert_eq!(
            response["error"]["code"], "pr.base_verification_failed",
            "{response}"
        );
        assert_eq!(response["effects"], serde_json::json!([]));
        assert_eq!(response["diagnostics"][0]["source"], "git.ls_remote");
        let message = response["diagnostics"][0]["content"].as_str().unwrap();
        assert!(
            message.contains(detail) && message.len() < 1024,
            "{mode}: {message}"
        );
    }
    assert!(!capture.exists());
    let commands = fs::read_to_string(trace).unwrap();
    assert_eq!(
        commands.matches("built-in: git ls-remote").count(),
        3,
        "{commands}"
    );
    assert!(
        !commands.contains("built-in: git push") && !commands.contains("built-in: git fetch"),
        "{commands}"
    );
    assert_eq!(
        git_output(&bare, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/main"
    );
    assert!(!git_output(&repo.main, ["config", "--list"]).contains("branch.feature.remote="));
}

#[test]
fn pr_checks_the_base_fetch_repository_and_publishes_the_head_to_its_push_repository() {
    let repo = Repository::new();
    let base = configure_test_forge_remote(&repo);
    let fork = repo.temp.path().join("fork.git");
    git(repo.temp.path(), ["init", "--bare", "fork.git"]);
    let base_url = "git@github.com:alice/project.git";
    let fork_url = "git@github.com:bob/fork.git";
    git(&repo.main, ["remote", "set-url", "origin", base_url]);
    git(&repo.main, ["config", "remote.origin.pushurl", fork_url]);
    git(&repo.main, ["push", "origin", "main"]);
    git(&repo.main, ["remote", "add", "fork", fork_url]);
    let fork_main = git_output(&fork, ["rev-parse", "refs/heads/main"]);
    let (bin, capture) = fake_gh(&repo);
    let trace = repo.temp.path().join("git-trace");
    let run = |remote: Option<&str>| {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        json_command_with_env(
            &repo.linked,
            &["pr", "create", "--input-output", "json"],
            Some(
                &serde_json::json!({"schema_version": 1, "input": {"title": "Topic", "description": "Body", "remote": remote}}),
            ),
            &[
                ("HOME", repo.temp.path()),
                ("XDG_CONFIG_HOME", repo.temp.path()),
                ("PATH", Path::new(&path)),
                ("GH_CAPTURE", &capture),
                ("GIT_TRACE", &trace),
            ],
        )
    };

    // The base exists at origin's push URL and the explicitly selected fork,
    // but neither can substitute for the base's upstream fetch repository.
    for remote in [None, Some("fork")] {
        let output = run(remote);
        let response = assert_json_pure(&output);
        assert_eq!(output.status.code(), Some(1), "{response}");
        assert_eq!(
            response["error"]["code"], "pr.base_unpublished",
            "{response}"
        );
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("push URL differs")
        );
        assert_eq!(response["effects"], serde_json::json!([]));
    }
    assert!(!capture.exists());
    assert_eq!(git_output(&base, ["for-each-ref", "refs/heads"]), "");
    assert_eq!(
        git_output(&fork, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/main"
    );

    git(&repo.main, ["push", base_url, "main"]);
    let output = run(None);
    let response = assert_json_pure(&output);
    assert!(output.status.success(), "{response}");
    assert_eq!(response["result"]["base_repository"], "alice/project");
    assert_eq!(response["result"]["base_branch"], "main");
    assert_eq!(response["result"]["base_source"], "fallback");
    assert_eq!(response["result"]["head_repository"], "bob");
    assert!(
        fs::read_to_string(capture)
            .unwrap()
            .contains("pr create --repo alice/project --base main --head bob:feature")
    );
    let commands = fs::read_to_string(trace).unwrap();
    assert_eq!(
        commands.matches("built-in: git ls-remote").count(),
        3,
        "{commands}"
    );
    assert_eq!(
        commands.matches("built-in: git push").count(),
        1,
        "{commands}"
    );
    assert!(
        commands.rfind("built-in: git ls-remote") < commands.find("built-in: git push"),
        "{commands}"
    );
    assert!(!commands.contains("built-in: git fetch"), "{commands}");
    assert_eq!(
        git_output(&base, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/main"
    );
    assert_eq!(
        git_output(&fork, ["rev-parse", "refs/heads/main"]),
        fork_main
    );
    assert_eq!(
        git_output(&fork, ["rev-parse", "refs/heads/feature"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );
}

#[test]
fn pr_rejects_unpublished_unknown_and_same_as_head_bases_before_publication() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["branch", "local-only"]);
    git(
        &repo.main,
        [
            "remote",
            "add",
            "other",
            "ssh://git@forge.example/alice/other.git",
        ],
    );
    let main_head = git_output(&repo.main, ["rev-parse", "main"]);
    git(
        &repo.main,
        ["update-ref", "refs/remotes/other/other-only", &main_head],
    );
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let trace = repo.temp.path().join("git-trace");
    let xdg = tempfile::tempdir().unwrap();

    for (base, code, guidance) in [
        (
            "local-only",
            "pr.base_unpublished",
            "git push -- 'origin' 'refs/heads/local-only:refs/heads/local-only'",
        ),
        ("other-only", "pr.base_unpublished", "origin"),
        ("unknown", "pr.invalid_base", "unknown"),
        ("feature", "pr.invalid_source", "pull request base"),
    ] {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args([
                "pr",
                "create",
                "--output",
                "json",
                "--base",
                base,
                "--title",
                "Do not publish",
                "--description",
                "Invalid base.",
            ])
            .current_dir(&repo.linked)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env(
                "PATH",
                format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("TEA_CAPTURE", &capture)
            .env("TEA_CREATED", &created)
            .env("GIT_TRACE", &trace)
            .env("GIT_ALLOW_PROTOCOL", "ssh")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{base}");
        let response = assert_json_pure(&output);
        assert_eq!(response["error"]["code"], code, "{response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains(guidance),
            "{response}"
        );
        assert_eq!(response["effects"], serde_json::json!([]));
    }
    assert!(!capture.exists());
    let commands = fs::read_to_string(trace).unwrap();
    assert!(
        !commands.contains("built-in: git push") && !commands.contains("built-in: git fetch"),
        "{commands}"
    );
    assert_eq!(git_output(&bare, ["for-each-ref", "refs/heads"]), "");
}

#[test]
fn pr_requires_the_requested_base_on_its_upstream_remote_before_publishing_head() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main"]);
    git(
        &repo.main,
        ["branch", "--track", "stack/base", "origin/main"],
    );
    git(
        &repo.linked,
        ["branch", "--set-upstream-to=main", "feature"],
    );
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let trace = repo.temp.path().join("git-trace");
    let request = serde_json::json!({
        "schema_version": 1, "request_id": "mismatched-upstream",
        "input": {"base": "stack/base", "title": "Stacked", "description": "Stacked PR"}
    });
    let run = || {
        json_command_with_env(
            &repo.linked,
            &["pr", "create", "--input-output", "json"],
            Some(&request),
            &[
                ("HOME", repo.temp.path()),
                ("XDG_CONFIG_HOME", repo.temp.path()),
                ("PATH", Path::new(&path)),
                ("TEA_CAPTURE", &capture),
                ("TEA_CREATED", &created),
                ("TEA_BASE", Path::new("stack/base")),
                ("GIT_TRACE", &trace),
                ("GIT_ALLOW_PROTOCOL", Path::new("ssh")),
            ],
        )
    };
    let check_unpublished = || {
        let rejected = run();
        let value = assert_json_pure(&rejected);
        assert_eq!(rejected.status.code(), Some(1), "{value}");
        assert_eq!(value["request_id"], "mismatched-upstream");
        assert_eq!(value["error"]["code"], "pr.base_unpublished", "{value}");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains("git push -- 'origin' 'refs/heads/stack/base:refs/heads/stack/base'")
        );
        assert_eq!(value["effects"], serde_json::json!([]));
        assert!(!capture.exists());
    };
    check_unpublished();

    // Even a same-shaped tracking name can explicitly map to the wrong branch.
    git(
        &repo.main,
        [
            "config",
            "remote.origin.fetch",
            "+refs/heads/main:refs/remotes/origin/stack/base",
        ],
    );
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/stack/base", "main"],
    );
    check_unpublished();
    git(
        &repo.main,
        [
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    git(
        &repo.main,
        ["update-ref", "-d", "refs/remotes/origin/stack/base"],
    );
    let commands = fs::read_to_string(&trace).unwrap();
    assert!(
        !commands.contains("built-in: git push") && !commands.contains("built-in: git fetch"),
        "{commands}"
    );
    assert_eq!(
        git_output(&bare, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/main"
    );

    // The mismatched upstream still selects origin, but never substitutes main for stack/base.
    git(&repo.main, ["push", "origin", "stack/base"]);
    let published = run();
    let value = assert_json_pure(&published);
    assert!(published.status.success(), "{value}");
    assert_eq!(value["result"]["base_branch"], "stack/base");
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "main"
    );
    assert!(
        fs::read_to_string(capture)
            .unwrap()
            .contains("--base stack/base --head feature")
    );
}

#[test]
fn pr_accepts_a_published_base_excluded_by_the_fetch_refspec() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main"]);
    git(&repo.main, ["branch", "stack/base"]);
    git(&repo.main, ["push", "origin", "stack/base"]);
    git(
        &repo.main,
        [
            "config",
            "--add",
            "remote.origin.fetch",
            "^refs/heads/stack/*",
        ],
    );
    git(
        &repo.main,
        ["update-ref", "-d", "refs/remotes/origin/stack/base"],
    );
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let trace = repo.temp.path().join("git-trace");
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"base": "stack/base", "title": "Stacked", "description": "Stacked PR"}
    });
    let output = {
        json_command_with_env(
            &repo.linked,
            &["pr", "create", "--input-output", "json"],
            Some(&request),
            &[
                ("HOME", repo.temp.path()),
                ("XDG_CONFIG_HOME", repo.temp.path()),
                ("PATH", Path::new(&path)),
                ("TEA_CAPTURE", &capture),
                ("TEA_CREATED", &created),
                ("TEA_BASE", Path::new("stack/base")),
                ("GIT_TRACE", &trace),
                ("GIT_ALLOW_PROTOCOL", Path::new("ssh")),
            ],
        )
    };
    let response = assert_json_pure(&output);
    assert!(output.status.success(), "{response}");
    assert_eq!(response["result"]["base_branch"], "stack/base");
    let commands = fs::read_to_string(trace).unwrap();
    assert_eq!(
        commands.matches("built-in: git ls-remote").count(),
        1,
        "{commands}"
    );
    assert!(!commands.contains("built-in: git fetch"), "{commands}");
    assert_eq!(
        git_output(&bare, ["for-each-ref", "--format=%(refname)", "refs/heads"]),
        "refs/heads/feature\nrefs/heads/main\nrefs/heads/stack/base"
    );
    assert!(
        fs::read_to_string(capture)
            .unwrap()
            .contains("--base stack/base --head feature")
    );
}

#[test]
fn pr_uses_the_full_upstream_remote_name_for_both_base_and_head() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["remote", "rename", "origin", "team/fork"]);
    git(
        &repo.main,
        [
            "remote",
            "add",
            "origin",
            "ssh://git@forge.example/other/project.git",
        ],
    );
    git(&repo.main, ["branch", "stack/base"]);
    git(&repo.main, ["push", "-u", "team/fork", "stack/base"]);
    git(
        &repo.linked,
        ["branch", "--set-upstream-to=team/fork/main", "feature"],
    );
    commit_feature_change(&repo);
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let request = serde_json::json!({
        "schema_version": 1, "request_id": "slash-remote",
        "input": {"base": "stack/base", "title": "Stacked", "description": "Stacked PR"}
    });
    let output = json_command_with_env(
        &repo.linked,
        &["pr", "create", "--input-output", "json"],
        Some(&request),
        &[
            ("HOME", repo.temp.path()),
            ("XDG_CONFIG_HOME", repo.temp.path()),
            ("PATH", Path::new(&path)),
            ("TEA_CAPTURE", &capture),
            ("TEA_CREATED", &created),
            ("TEA_BASE", Path::new("stack/base")),
            ("GIT_ALLOW_PROTOCOL", Path::new("ssh")),
        ],
    );
    let value = assert_json_pure(&output);
    assert!(output.status.success(), "{value}");
    assert_eq!(value["request_id"], "slash-remote");
    assert_eq!(value["result"]["base_branch"], "stack/base");
    assert_eq!(value["result"]["base_repository"], "alice/project");
    assert_eq!(value["result"]["remote"], "team/fork");
    assert!(
        !value["effects"][0]["details"]["set_upstream"]
            .as_bool()
            .unwrap()
    );
    assert!(
        fs::read_to_string(capture)
            .unwrap()
            .contains("--base stack/base --head feature")
    );
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/feature"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "team/fork/main"
    );
}

#[test]
fn pr_json_preview_reports_base_source_and_uses_head_remote_for_untracked_base() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    let fork = repo.temp.path().join("fork.git");
    git(repo.temp.path(), ["init", "--bare", "fork.git"]);
    git(
        &repo.main,
        [
            "remote",
            "add",
            "fork",
            "ssh://git@forge.example/bob/fork.git",
        ],
    );
    git(&repo.main, ["branch", "feature-a"]);
    // Neither repository has the base: dry runs are offline, not a promise
    // of successful publication. A dirty topic must not prompt or mutate.
    fs::write(repo.linked.join("dirty.txt"), "dirty\n").unwrap();
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let xdg = tempfile::tempdir().unwrap();
    let global = xdg.path().join("pando/config.yaml");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    let config = "worktrees:\n  target-branch: main\n";
    fs::write(&global, config).unwrap();
    fs::write(repo.linked.join(".pando.yaml"), config).unwrap();
    git(&repo.linked, ["add", ".pando.yaml"]);
    git(&repo.linked, ["commit", "-m", "configure shared target"]);
    write_ignored_local_config(&repo, config);
    let trace = repo.temp.path().join("git-trace");

    for source in ["argument", "local", "shared", "global", "fallback"] {
        let mut input = serde_json::json!({
            "title": "Stacked PR", "description": "Preview", "dry_run": true, "remote": "fork"
        });
        let (expected_branch, base_repository) = if source == "argument" {
            input["base"] = "feature-a".into();
            ("feature-a", "bob/fork")
        } else {
            ("main", "alice/project")
        };
        let request =
            serde_json::json!({"schema_version": 1, "request_id": source, "input": input});
        let output = json_command_with_env(
            &repo.linked,
            &["pr", "create", "--input-output", "json"],
            Some(&request),
            &[
                ("XDG_CONFIG_HOME", xdg.path()),
                ("PATH", Path::new(&path)),
                ("TEA_CAPTURE", &capture),
                ("TEA_CREATED", &created),
                ("GIT_TRACE", &trace),
                ("GIT_ALLOW_PROTOCOL", Path::new("")),
            ],
        );
        let response = assert_json_pure(&output);
        assert!(output.status.success(), "{response}");
        assert_eq!(response["request_id"], source);
        assert_eq!(response["result"]["base_publication_checked"], false);
        assert_eq!(response["result"]["base_source"], source);
        assert_eq!(response["result"]["base_branch"], expected_branch);
        assert_eq!(response["result"]["base_repository"], base_repository);
        assert_eq!(response["result"]["remote"], "fork");
        assert_eq!(response["effects"][0]["attempted"], false);
        assert_eq!(response["effects"][1]["attempted"], false);
        match source {
            "local" => fs::remove_file(repo.main.join(".pando.local.yaml")).unwrap(),
            "shared" => {
                git(&repo.linked, ["rm", ".pando.yaml"]);
                git(&repo.linked, ["commit", "-m", "remove shared target"]);
            }
            "global" => fs::remove_file(&global).unwrap(),
            _ => {}
        }
    }
    assert!(!capture.exists() && !created.exists());
    let commands = fs::read_to_string(trace).unwrap();
    for command in ["ls-remote", "push", "fetch"] {
        assert!(
            !commands.contains(&format!("built-in: git {command}")),
            "{commands}"
        );
    }
    assert!(repo.linked.join("dirty.txt").is_file());
    for remote in [&bare, &fork] {
        assert_eq!(git_output(remote, ["for-each-ref", "refs/heads"]), "");
    }
}

#[test]
fn pr_remote_only_base_supports_generated_metadata() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(
        &repo.main,
        [
            "config",
            "remote.origin.fetch",
            "+refs/heads/feature-a:refs/remotes/origin/custom/base",
        ],
    );
    git(&repo.main, ["branch", "feature-a"]);
    git(&repo.main, ["push", "origin", "feature-a"]);
    git(&repo.main, ["branch", "-D", "feature-a"]);
    git(
        &repo.linked,
        ["commit", "--allow-empty", "-m", "feature-only commit"],
    );
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let xdg = tempfile::tempdir().unwrap();
    let global = xdg.path().join("pando/config.yaml");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::write(
        global,
        r#"pr:
  generation:
    command: |
      title=$(cat)
      printf '# %s\n\nGenerated body.\n' "$title"
    template: '{{ base }} / {{ git_commit_subjects | trim }}'
"#,
    )
    .unwrap();
    let request = serde_json::json!({"schema_version": 1, "input": {"base": "feature-a"}});
    let env = [
        ("XDG_CONFIG_HOME", xdg.path()),
        ("PATH", Path::new(&path)),
        ("TEA_CAPTURE", capture.as_path()),
        ("TEA_CREATED", created.as_path()),
        ("TEA_BASE", Path::new("feature-a")),
    ];
    let args = ["pr", "create", "--input-output", "json"];
    let mut failing_env = env.to_vec();
    failing_env.push(("TEA_FAIL_CREATE", Path::new("rejected")));
    let output = json_command_with_env(&repo.linked, &args, Some(&request), &failing_env);
    assert_eq!(output.status.code(), Some(1));
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "provider.creation_failed");
    assert_eq!(
        response["next_steps"][0]["invocation"]["argv"],
        serde_json::json!(["pando", "pr", "create", "--base", "feature-a"])
    );

    let output = json_command_with_env(&repo.linked, &args, Some(&request), &env);
    let response = assert_json_pure(&output);
    assert!(output.status.success(), "{response}");
    assert_eq!(response["result"]["outcome"], "created");
    assert_eq!(response["result"]["base_branch"], "feature-a");
    assert!(created.exists());
    let invocations = fs::read_to_string(&capture).unwrap();
    assert!(
        invocations.contains("--base feature-a --head feature --title WIP: feature-a / feature-only commit --description Generated body."),
        "{invocations}"
    );
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/feature"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );
}

#[test]
fn pr_provider_failure_reports_completed_push_and_bounded_diagnostic() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main"]);
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let xdg = tempfile::tempdir().unwrap();
    let failure = "provider refused creation ".repeat(5_000);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "--output",
            "json",
            "pr",
            "create",
            "--title",
            "Typed outcome",
            "--description",
            "Exercise provider failure diagnostics.",
        ])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("PATH", path)
        .env("TEA_CAPTURE", &capture)
        .env("TEA_CREATED", &created)
        .env("TEA_FAIL_CREATE", failure)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stderr, b"");
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "provider.creation_failed");
    assert_eq!(response["effects"][0]["action"], "git.push");
    assert_eq!(response["effects"][0]["completed"], true);
    assert_eq!(response["effects"][1]["action"], "provider.create");
    assert_eq!(response["effects"][1]["attempted"], true);
    assert_eq!(response["effects"][1]["completed"], false);
    assert_eq!(response["diagnostics"][0]["source"], "provider.create");
    assert!(
        response["diagnostics"][0]["original_size"]
            .as_u64()
            .unwrap()
            > 64 * 1024
    );
    assert_eq!(response["diagnostics"][0]["truncated"], true);
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/feature"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );
}

#[test]
fn pr_publication_uses_the_topic_name_when_its_upstream_names_the_target() {
    let repo = Repository::new();
    let bare = configure_test_forge_remote(&repo);
    git(&repo.main, ["push", "origin", "main:main"]);
    let target_before = git_output(&bare, ["rev-parse", "refs/heads/main"]);
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "topic change"]);
    git(
        &repo.linked,
        ["branch", "--set-upstream-to=origin/main", "feature"],
    );
    let (fake_bin, capture, created) = fake_tea_without_created_url(&repo);
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let xdg = tempfile::tempdir().unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "--output",
            "json",
            "pr",
            "create",
            "--title",
            "Publish topic",
            "--description",
            "Keep the local topic identity.",
        ])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("PATH", path)
        .env("TEA_CAPTURE", &capture)
        .env("TEA_CREATED", &created)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = assert_json_pure(&output);
    assert_eq!(response["result"]["head_branch"], "feature");
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/feature"]),
        git_output(&repo.linked, ["rev-parse", "HEAD"])
    );
    assert_eq!(
        git_output(&bare, ["rev-parse", "refs/heads/main"]),
        target_before
    );
    assert_eq!(
        git_output(
            &repo.linked,
            ["rev-parse", "--abbrev-ref", "feature@{upstream}"]
        ),
        "origin/main"
    );
}

#[test]
fn install_decline_makes_no_filesystem_changes() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let zshrc = zdot.path().join(".zshrc");
    fs::write(&zshrc, b"export KEEP=yes\n").unwrap();

    let output = run_install(home.path(), xdg.path(), Some(zdot.path()), b"n\r");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.contains("declined"), "{}", output.stderr);
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::warning_style(),
            "Installation declined; no files were changed."
        )),
        "{}",
        output.stderr
    );

    assert_eq!(fs::read(&zshrc).unwrap(), b"export KEEP=yes\n");
    assert!(!xdg.path().join("pando/pando.zsh").exists());
}

#[test]
fn install_escape_reports_cancellation_without_filesystem_changes() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();

    let output = run_install(home.path(), xdg.path(), Some(zdot.path()), b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("installation cancelled"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("error:"), "{}", output.stderr);
    assert!(!xdg.path().join("pando/pando.zsh").exists());
    assert!(!zdot.path().join(".zshrc").exists());
}

#[test]
fn install_rejects_a_noninteractive_confirmation_before_rendering_a_prompt() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();

    let output = install_command(home.path(), xdg.path(), Some(zdot.path()))
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert!(stderr.contains("no interactive terminal"), "{stderr}");
    assert!(
        !stderr.contains("Planned zsh integration changes"),
        "{stderr}"
    );
    assert!(!xdg.path().join("pando/pando.zsh").exists());
    assert!(!zdot.path().join(".zshrc").exists());
}

#[test]
fn install_guided_prompts_can_be_cancelled_after_shell_installation() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let empty_path = tempfile::tempdir().unwrap();
    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command.env("PATH", empty_path.path());
    let output = run_pty_command(command, b"y\r\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("agent command entry cancelled"),
        "{}",
        output.stderr
    );
    assert!(xdg.path().join("pando/pando.zsh").is_file());
    let config = fs::read_to_string(xdg.path().join("pando/config.yaml")).unwrap();
    assert!(!config.contains("# >>> pando guided installer >>>"));
}

#[test]
fn install_guidance_decline_is_a_successful_final_outcome() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let empty_path = tempfile::tempdir().unwrap();
    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command.env("PATH", empty_path.path());

    let output = run_pty_command(command, b"y\rtrue\rn\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output
            .stderr
            .contains("Guided configuration declined; the agent command was not saved."),
        "{}",
        output.stderr
    );
    assert!(
        output
            .stderr
            .contains("Zsh integration installed without guided configuration."),
        "{}",
        output.stderr
    );
    assert!(xdg.path().join("pando/pando.zsh").is_file());
    let config = fs::read_to_string(xdg.path().join("pando/config.yaml")).unwrap();
    assert!(!config.contains("# >>> pando guided installer >>>"));
}

#[test]
fn install_guides_configuration_with_a_detected_agent_and_persists_its_command() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let captured_prompt = home.path().join("guided-prompt");
    let agent = bin.path().join("pi");
    fs::write(
        &agent,
        "#!/bin/sh\nprintf 'agent stdout\\n'\nprintf '%s' \"$1\" > \"$PANDO_CAPTURED_PROMPT\"\n",
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();

    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command
        .env("PATH", bin.path())
        .env("PANDO_CAPTURED_PROMPT", &captured_prompt)
        .env("CLICOLOR_FORCE", "1");
    let installed = run_pty_command(command, b"y\r\r\r\r");

    assert!(installed.status.success(), "{}", installed.stderr);
    assert_eq!(installed.stdout, "", "{}", installed.stdout);
    let stderr = console::strip_ansi_codes(&installed.stderr);
    assert!(
        stderr.contains("Choose your connected LLM agent"),
        "{stderr}"
    );
    assert!(stderr.contains("Command to launch the agent"), "{stderr}");
    assert!(stderr.contains("agent stdout"), "{stderr}");
    assert!(
        stderr.contains("Pando installation and configuration complete."),
        "{stderr}"
    );

    let config = fs::read_to_string(xdg.path().join("pando/config.yaml")).unwrap();
    assert!(config.contains("# >>> pando guided installer >>>"));
    assert!(config.contains("install:\n  command: pi"));
    let prompt = fs::read_to_string(&captured_prompt).unwrap();
    assert!(prompt.contains("complete Pando installation and configuration"));
    assert!(prompt.contains("install.command, which must remain \"pi\""));
    assert!(prompt.contains(&xdg.path().join("pando/config.yaml").display().to_string()));
}

#[test]
fn install_keeps_the_persisted_command_when_the_agent_fails() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let agent = bin.path().join("pi");
    fs::write(&agent, "#!/bin/sh\nexit 7\n").unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();

    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command.env("PATH", bin.path());
    let output = run_pty_command(command, b"y\r\r\r\r");

    assert!(!output.status.success());
    assert!(
        output.stderr.contains("guided configuration agent failed"),
        "{}",
        output.stderr
    );
    assert!(xdg.path().join("pando/pando.zsh").is_file());
    let config = fs::read_to_string(xdg.path().join("pando/config.yaml")).unwrap();
    assert!(config.contains("install:\n  command: pi"), "{config}");
}

#[test]
fn install_preserves_an_existing_unmarked_agent_command_without_duplicate_yaml() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "install:\n  command: pi\n",
    )
    .unwrap();
    let agent = bin.path().join("pi");
    fs::write(&agent, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();

    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command.env("PATH", bin.path());
    let output = run_pty_command(command, b"y\r\r\r\r");

    assert!(output.status.success(), "{}", output.stderr);
    let config = fs::read_to_string(xdg.path().join("pando/config.yaml")).unwrap();
    assert_eq!(config.matches("install:").count(), 1, "{config}");
    assert!(config.contains("install:\n  command: pi"), "{config}");
    assert!(!config.contains("# >>> pando guided installer >>>"));
}

#[test]
fn install_json_dry_run_and_approval_share_one_plan_without_writes() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let launched = home.path().join("agent-launched");
    fs::write(
        bin.path().join("pi"),
        format!("#!/bin/sh\ntouch '{}'\n", launched.display()),
    )
    .unwrap();
    fs::set_permissions(bin.path().join("pi"), fs::Permissions::from_mode(0o755)).unwrap();

    let invoke = |dry_run| {
        let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
        command
            .args(["--input-output", "json"])
            .env("PATH", bin.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run_json_command(
            command,
            Some(&serde_json::json!({"schema_version":1,"input":{"dry_run":dry_run}})),
        )
    };

    let preview = invoke(true);
    assert!(preview.status.success());
    let preview = assert_json_pure(&preview);
    assert_eq!(preview["result"]["outcome"], "dry_run");
    assert_eq!(preview["effects"].as_array().unwrap().len(), 3);
    assert!(
        preview["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|effect| effect["attempted"] == false && effect["completed"] == false)
    );

    let blocked = invoke(false);
    assert!(!blocked.status.success());
    let blocked = assert_json_pure(&blocked);
    assert_eq!(blocked["error"]["code"], "install.approval_required");
    assert_eq!(blocked["effects"], preview["effects"]);
    assert_eq!(blocked["next_steps"][0]["action"], "install.approve");
    assert!(!xdg.path().join("pando/config.yaml").exists());
    assert!(!xdg.path().join("pando/pando.zsh").exists());
    assert!(!zdot.path().join(".zshrc").exists());
    assert!(!launched.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn install_json_plan_encodes_non_utf8_startup_paths() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let zdot = parent.path().join(OsString::from_vec(b"zsh-\xff".to_vec()));
    fs::create_dir(&zdot).unwrap();
    let mut command = guided_install_command(home.path(), xdg.path(), Some(&zdot));
    command
        .args(["--input-output", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_json_command(
        command,
        Some(&serde_json::json!({"schema_version":1,"input":{"dry_run":true}})),
    );

    assert!(output.status.success());
    let response = assert_json_pure(&output);
    assert_eq!(
        response["result"]["plan"]["startup"]["path"]["encoding"],
        "base64"
    );
    assert!(!zdot.join(".zshrc").exists());
}

#[test]
fn install_json_reports_the_approved_files_as_already_current() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);

    let config_before = fs::read(xdg.path().join("pando/config.yaml")).unwrap();
    let integration_before = fs::read(xdg.path().join("pando/pando.zsh")).unwrap();
    let startup_before = fs::read(zdot.path().join(".zshrc")).unwrap();
    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command
        .args(["--input-output", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_json_command(
        command,
        Some(&serde_json::json!({"schema_version":1,"input":{"dry_run":false}})),
    );

    assert!(output.status.success());
    let response = assert_json_pure(&output);
    assert_eq!(response["result"]["outcome"], "already_current");
    assert_eq!(response["effects"], serde_json::json!([]));
    assert_eq!(
        fs::read(xdg.path().join("pando/config.yaml")).unwrap(),
        config_before
    );
    assert_eq!(
        fs::read(xdg.path().join("pando/pando.zsh")).unwrap(),
        integration_before
    );
    assert_eq!(
        fs::read(zdot.path().join(".zshrc")).unwrap(),
        startup_before
    );
}

#[test]
fn install_request_mode_rejects_the_human_no_guide_flag() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let mut command = guided_install_command(home.path(), xdg.path(), Some(zdot.path()));
    command
        .args(["--input-output", "json", "--no-guide"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let request = serde_json::json!({"schema_version":1,"input":{"dry_run":true}});
    let output = run_json_command(command, Some(&request));

    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "json.invalid_request"
    );
}

#[test]
fn install_preserves_zshrc_and_is_idempotent() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let zshrc = zdot.path().join(".zshrc");
    let original = b"export KEEP='exactly this'\n# unrelated\n";
    fs::write(&zshrc, original).unwrap();

    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    assert_eq!(installed.stdout, "");
    assert!(
        installed.stderr.contains(&forced_style(
            pando::ui::success_style(),
            "Installed zsh integration."
        )),
        "{}",
        installed.stderr
    );
    assert!(
        installed.stderr.contains(&forced_style(
            pando::ui::success_style(),
            "Zsh integration installed."
        )),
        "{}",
        installed.stderr
    );

    let config = xdg.path().join("pando/config.yaml");
    let generated_config = fs::read_to_string(&config).unwrap();
    assert!(generated_config.contains("#   root: ../worktrees"));
    assert!(generated_config.contains("#   target-branch: main"));
    assert!(generated_config.contains("#   provider: auto"));
    assert!(generated_config.contains("#     command: pi --no-session --no-tools"));
    let integration = xdg.path().join("pando/pando.zsh");
    let generated = fs::read_to_string(&integration).unwrap();
    assert!(generated.contains("pando() { pando_dispatch pando \"$@\"; }"));
    assert!(generated.contains("pd() { pando_dispatch pd \"$@\"; }"));
    assert!(
        !generated.contains("\n_"),
        "no integration function may use the zsh completion `_name` prefix, which \
         function-table snapshots drop: {generated}"
    );
    assert!(generated.contains("builtin cd -- \"$destination\""));
    assert!(generated.contains("command \"$executable\" \"$@\""));

    let first_zshrc = fs::read(&zshrc).unwrap();
    assert!(first_zshrc.starts_with(original));
    let first_config = fs::read(&config).unwrap();
    assert_eq!(first_config, generated_config.as_bytes());
    let first_text = String::from_utf8(first_zshrc.clone()).unwrap();
    assert_eq!(
        first_text
            .matches("# >>> pando shell integration >>>")
            .count(),
        1
    );

    let current = install_command(home.path(), xdg.path(), Some(zdot.path()))
        .output()
        .unwrap();
    assert!(current.status.success());
    assert_eq!(current.stdout, b"");
    assert!(
        String::from_utf8(current.stderr)
            .unwrap()
            .contains("already current")
    );
    assert_eq!(fs::read(&zshrc).unwrap(), first_zshrc);
    assert_eq!(fs::read(&config).unwrap(), first_config);
    assert_eq!(fs::read_to_string(&integration).unwrap(), generated);
}

#[test]
fn installed_integration_registers_completion_for_both_names() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();

    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);

    let generated = fs::read_to_string(xdg.path().join("pando/pando.zsh")).unwrap();
    assert!(generated.contains("_PANDO_COMPLETE=zsh command pando"));
    assert!(generated.contains("compdef _clap_dynamic_completer_pando pd"));
    assert!(
        generated.contains("$+functions[compdef]"),
        "registration must be guarded so it is skipped when compinit has not run"
    );
    assert!(
        !generated.lines().any(|line| line.starts_with('_')),
        "no integration function may use the zsh completion `_name` prefix, \
         which function-table snapshots drop: {generated}"
    );
}

#[test]
fn installed_integration_registers_compdef_under_real_zsh() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();

    // Generate the integration by running a real install, so the test asserts
    // against the shipped bytes rather than a copy that could drift.
    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");

    // Put the built binary on PATH so `command pando` resolves during the eval.
    let binary = assert_cmd::cargo::cargo_bin("pando");
    let bin_dir = binary.parent().unwrap();
    let path = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap());

    let script = format!(
        "autoload -Uz compinit && compinit -u -d {dump}\n\
         source {integration}\n\
         print -r -- \"registered=${{_comps[pando]}} pd=${{_comps[pd]}}\"\n",
        dump = shell_quote(&xdg.path().join("zcompdump")),
        integration = shell_quote(&integration),
    );
    // Machine startup files may initialize completion before the fixture does.
    let output = Command::new("zsh")
        .args(["-f", "-i", "-c", &script])
        .env("PATH", path)
        .env("HOME", home.path())
        .env("ZDOTDIR", zdot.path())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("registered=_clap_dynamic_completer_pando"),
        "pando was not registered: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("pd=_clap_dynamic_completer_pando"),
        "pd was not registered: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `eval "$(... command pando ...)"` alone would `eval ""` when the binary
/// is missing from PATH, which exits 0 and reports registration as successful
/// while leaving `_clap_dynamic_completer_pando` undefined. Guards against
/// that: with the binary excluded from PATH, neither `pando` nor `pd` may
/// end up registered to a completion function that was never defined.
#[test]
fn pando_register_completion_does_not_register_when_binary_is_missing_from_path() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();

    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");

    // Point PATH at an empty directory, simulating `.zshrc` sourcing the
    // integration before the binary's install location joins PATH. Filtering
    // the cargo build directory out of the real PATH is not enough: a
    // developer who has run `just install` also has the binary in
    // `~/.cargo/bin`, so the test would find it anyway and pass vacuously.
    // zsh is resolved to an absolute path first, because the empty PATH hides
    // the shell itself too.
    let zsh = which_zsh();
    let empty_path = tempfile::tempdir().unwrap();
    let path = empty_path.path().to_str().unwrap().to_owned();

    let script = format!(
        "autoload -Uz compinit && compinit -u -d {dump}\n\
         source {integration}\n\
         print -r -- \"registered=${{_comps[pando]}} pd=${{_comps[pd]}}\"\n",
        dump = shell_quote(&xdg.path().join("zcompdump")),
        integration = shell_quote(&integration),
    );
    let output = Command::new(&zsh)
        .args(["-f", "-i", "-c", &script])
        .env("PATH", path)
        .env("HOME", home.path())
        .env("ZDOTDIR", zdot.path())
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("_clap_dynamic_completer_pando"),
        "neither name may be registered to a function that was never defined: \
         {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Resolves zsh to an absolute path so a test can override PATH without
/// losing the shell binary itself.
fn which_zsh() -> PathBuf {
    let output = Command::new("sh")
        .args(["-c", "command -v zsh"])
        .output()
        .unwrap();
    assert!(output.status.success(), "zsh is not on PATH");
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
}

#[test]
fn install_preserves_existing_global_config() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let config_dir = xdg.path().join("pando");
    fs::create_dir_all(&config_dir).unwrap();
    let config = config_dir.join("config.yaml");
    let original = b"worktrees:\n  root: /custom/worktrees\ncommit:\n  generation:\n    command: custom-generator\n";
    fs::write(&config, original).unwrap();

    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let content = fs::read(&config).unwrap();
    assert!(content.starts_with(original));
    assert_eq!(
        content
            .windows(b"# >>> pando configuration scaffold >>>".len())
            .filter(|window| *window == b"# >>> pando configuration scaffold >>>")
            .count(),
        1
    );
    assert_eq!(
        content
            .windows(b"# <<< pando configuration scaffold <<<".len())
            .filter(|window| *window == b"# <<< pando configuration scaffold <<<")
            .count(),
        1
    );
    assert!(
        String::from_utf8(content)
            .unwrap()
            .contains("command: custom-generator")
    );
}

#[test]
fn install_preserves_a_symlinked_zshrc() {
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let zdot = tempfile::tempdir().unwrap();
    let target_dir = tempfile::tempdir().unwrap();
    let target = target_dir.path().join("real-zshrc");
    fs::write(&target, b"export PRESERVED=yes\n").unwrap();
    let zshrc = zdot.path().join(".zshrc");
    symlink(&target, &zshrc).unwrap();

    let installed = run_install(home.path(), xdg.path(), Some(zdot.path()), b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    assert!(
        fs::symlink_metadata(&zshrc)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let target_content = fs::read(&target).unwrap();
    assert!(target_content.starts_with(b"export PRESERVED=yes\n"));
    assert!(
        String::from_utf8(target_content)
            .unwrap()
            .contains("# >>> pando shell integration >>>")
    );
}

#[test]
fn install_falls_back_to_home_configuration_paths() {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["install", "--no-guide"])
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("ZDOTDIR");

    let output = run_pty_command(command, b"y\r");
    assert!(output.status.success(), "{}", output.stderr);
    assert!(home.path().join(".config/pando/pando.zsh").is_file());
    assert!(home.path().join(".zshrc").is_file());
}

#[test]
fn installed_zsh_wt_function_changes_the_invoking_shell_directory() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }
    let repo = Repository::new();
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), None, b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");
    let binary = PathBuf::from(
        Command::cargo_bin("pando")
            .unwrap()
            .get_program()
            .to_owned(),
    );
    let bin = tempfile::tempdir().unwrap();
    symlink(&binary, bin.path().join("pd")).unwrap();
    let script = format!(
        "source {}; pd switch || exit $?; builtin pwd -P",
        shell_quote(&integration)
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );

    let output = run_pty_command(
        {
            let mut command = Command::new("zsh");
            command
                .args(["-f", "-c", &script])
                .current_dir(&repo.main)
                .env("PATH", path);
            command
        },
        b"feature\x1b[B\r",
    );
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "{}\n{}\n",
            repo.linked.canonicalize().unwrap().display(),
            repo.main.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn installed_zsh_wt_function_enters_a_created_worktree() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }
    let repo = Repository::new();
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), None, b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");
    let root = repo.temp.path().join("created");
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    let binary = PathBuf::from(
        Command::cargo_bin("pando")
            .unwrap()
            .get_program()
            .to_owned(),
    );
    let bin = tempfile::tempdir().unwrap();
    symlink(&binary, bin.path().join("pd")).unwrap();
    let script = format!(
        "source {}; pd create zsh-topic || exit $?; builtin pwd -P",
        shell_quote(&integration)
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap()
    );

    let output = run_pty_command(
        {
            let mut command = Command::new("zsh");
            command
                .args(["-f", "-i", "-c", &script])
                .current_dir(&repo.main)
                .env("PATH", path)
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", xdg.path());
            command
        },
        b"",
    );

    assert!(output.status.success(), "{}", output.stderr);
    let destination = root.join("zsh-topic").canonicalize().unwrap();
    assert!(
        output
            .stdout
            .contains(&format!("{}\n", destination.display())),
        "the shell should end up inside the created worktree: {}",
        output.stdout
    );
}

#[test]
fn installed_zsh_function_passes_merge_help_through_without_changing_directory() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }
    let repo = Repository::new();
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), None, b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");
    let binary = PathBuf::from(
        Command::cargo_bin("pando")
            .unwrap()
            .get_program()
            .to_owned(),
    );
    let script = format!(
        "source {}; before=$PWD; pando merge --help; rc=$?; [[ $PWD == $before ]] || exit 99; exit $rc",
        shell_quote(&integration)
    );
    let path = format!(
        "{}:{}",
        binary.parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );

    let output = run_pty_command(
        {
            let mut command = Command::new("zsh");
            command
                .args(["-f", "-i", "-c", &script])
                .current_dir(&repo.main)
                .env("PATH", path);
            command
        },
        b"",
    );

    assert!(output.status.success(), "{}", output.stderr);
    assert!(output.stdout.contains("Usage: pando merge [OPTIONS]"));
    assert!(
        !output.stderr.contains("file name too long"),
        "{}",
        output.stderr
    );
}

#[test]
fn installed_zsh_function_preserves_directory_and_status_on_cancellation() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }
    let repo = Repository::new();
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), None, b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");
    let binary = PathBuf::from(
        Command::cargo_bin("pando")
            .unwrap()
            .get_program()
            .to_owned(),
    );
    let script = format!(
        "source {}; before=$PWD; pando switch; rc=$?; [[ $PWD == $before ]] || exit 99; builtin pwd -P; exit $rc",
        shell_quote(&integration)
    );
    let path = format!(
        "{}:{}",
        binary.parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );
    let output = run_pty_command(
        {
            let mut command = Command::new("zsh");
            command
                .args(["-f", "-c", &script])
                .current_dir(&repo.main)
                .env("PATH", path);
            command
        },
        b"\x1b",
    );
    assert!(!output.status.success());
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    assert!(
        output.stderr.contains("selection cancelled"),
        "{}",
        output.stderr
    );
}

#[test]
fn installed_zsh_function_delegates_other_commands_unchanged() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), None, b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let integration = xdg.path().join("pando/pando.zsh");
    let fake_bin = tempfile::tempdir().unwrap();
    let fake = fake_bin.path().join("pando");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        fake_bin.path().display(),
        std::env::var("PATH").unwrap()
    );
    let output = Command::new(find_executable("zsh"))
        .args([
            "-f",
            "-c",
            &format!("source {}; pando list --future", shell_quote(&integration)),
        ])
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "list\n--future\n"
    );
}

#[test]
fn switch_explicitly_enters_an_existing_worktree() {
    let repo = Repository::new();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "feature"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.linked.canonicalize().unwrap().display()).as_bytes()
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stderr, "",
        "entering an existing worktree reports nothing, so no outro closes an unopened sequence"
    );
}

#[test]
fn verbose_switch_reports_timings_without_polluting_stdout() {
    let repo = Repository::new();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "feature", "--verbose"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.linked.canonicalize().unwrap().display()).as_bytes()
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("[verbose"), "{stderr}");
    assert!(stderr.contains("switch"), "{stderr}");
    assert!(stderr.contains("git worktree list"), "{stderr}");
    assert!(stderr.contains("resolve switch"), "{stderr}");
    assert!(stderr.contains("enter existing worktree"), "{stderr}");
}

#[test]
fn registered_switch_skips_unrelated_branch_observation() {
    let repo = Repository::new();
    let fake_bin = repo.temp.path().join("registered-switch-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CALL_LOG\"\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let call_log = repo.temp.path().join("registered-switch-calls");

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "feature"])
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("CALL_LOG", &call_log)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(call_log).unwrap();
    assert!(calls.contains("worktree list --porcelain -z"), "{calls}");
    assert!(!calls.contains("status --porcelain"), "{calls}");
    assert!(!calls.contains("for-each-ref"), "{calls}");
    assert!(!calls.contains("rev-parse --abbrev-ref"), "{calls}");
    assert!(!calls.contains("rev-parse --verify"), "{calls}");
}

/// Counts the whole-repository condition probes a `--verbose` run started.
fn condition_probes(stderr: &str) -> usize {
    stderr
        .lines()
        .filter(|line| line.ends_with("git status --porcelain started"))
        .count()
}

#[test]
fn lifecycle_commands_observe_only_the_worktrees_they_touch() {
    let repo = Repository::new();
    let unrelated = repo.add_worktree("unrelated", "unrelated");
    let doomed = repo.add_worktree("doomed", "doomed");
    fs::write(unrelated.join("README.md"), "dirty\n").unwrap();
    fs::write(repo.linked.join("README.md"), "changed\n").unwrap();

    let remove = Command::cargo_bin("pando")
        .unwrap()
        .args(["remove", "doomed", "--dry-run", "--verbose"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        remove.status.success(),
        "{}",
        String::from_utf8_lossy(&remove.stderr)
    );
    let stderr = String::from_utf8(remove.stderr).unwrap();
    assert_eq!(
        condition_probes(&stderr),
        1,
        "only the target is probed: {stderr}"
    );
    assert!(doomed.exists());

    let commit = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "commit",
            "--stage-all",
            "-m",
            "change",
            "--dry-run",
            "--verbose",
        ])
        .current_dir(&repo.linked)
        .output()
        .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let stderr = String::from_utf8(commit.stderr).unwrap();
    assert_eq!(
        condition_probes(&stderr),
        0,
        "no other worktree is probed: {stderr}"
    );
}

#[test]
fn list_probes_every_worktree_and_keeps_discovery_order() {
    let repo = Repository::new();
    let names: Vec<_> = (0..12).map(|index| format!("topic-{index:02}")).collect();
    for (index, name) in names.iter().enumerate() {
        let path = repo.add_worktree(name, name);
        if index % 3 == 0 {
            fs::write(path.join("README.md"), "dirty\n").unwrap();
        }
    }

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["--output", "json", "list", "--verbose"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(condition_probes(&stderr), 14, "{stderr}");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = json["result"]["worktrees"].as_array().unwrap();
    let observed: Vec<_> = rows
        .iter()
        .skip(2)
        .map(|row| {
            (
                row["branch"].as_str().unwrap(),
                row["condition"].as_str().unwrap(),
            )
        })
        .collect();
    let expected: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            (
                name.as_str(),
                if index % 3 == 0 { "dirty" } else { "clean" },
            )
        })
        .collect();
    assert_eq!(observed, expected);
}

#[test]
fn new_branch_planning_uses_a_bounded_number_of_git_processes() {
    let repo = Repository::new();
    for index in 0..12 {
        let branch = format!("local-{index}");
        git(&repo.main, ["branch", branch.as_str()]);
    }
    for index in 0..4 {
        let reference = format!("refs/remotes/remote-{index}/topic");
        git(&repo.main, ["update-ref", reference.as_str(), "HEAD"]);
    }
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let fake_bin = repo.temp.path().join("bounded-planning-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CALL_LOG\"\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let call_log = repo.temp.path().join("bounded-planning-calls");

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["create", "new-topic", "--dry-run"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("CALL_LOG", &call_log)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = fs::read_to_string(call_log).unwrap();
    assert!(!calls.contains("rev-parse --abbrev-ref"), "{calls}");
    assert!(!calls.contains("rev-parse --verify"), "{calls}");
    assert!(calls.lines().count() <= 20, "{calls}");
}

#[test]
fn get_and_completion_keep_navigation_observation_lightweight() {
    let repo = Repository::new();
    let fake_bin = repo.temp.path().join("lightweight-observation-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CALL_LOG\"\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let call_log = repo.temp.path().join("lightweight-observation-calls");

    let get = Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "branch"])
        .current_dir(&repo.main)
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("CALL_LOG", &call_log)
        .output()
        .unwrap();
    assert!(
        get.status.success(),
        "{}",
        String::from_utf8_lossy(&get.stderr)
    );
    let calls = fs::read_to_string(&call_log).unwrap();
    assert!(!calls.contains("status --porcelain"), "{calls}");
    assert!(!calls.contains("for-each-ref"), "{calls}");

    fs::write(&call_log, "").unwrap();
    let completion = Command::cargo_bin("pando")
        .unwrap()
        .env("_PANDO_COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("CALL_LOG", &call_log)
        .arg("--")
        .args(["pando", "switch", ""])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(completion.status.success());
    let calls = fs::read_to_string(call_log).unwrap();
    assert!(!calls.contains("status --porcelain"), "{calls}");
    assert!(!calls.contains("%(objectname)"), "{calls}");
    assert!(!calls.contains("%(upstream"), "{calls}");
    assert_eq!(
        calls
            .lines()
            .filter(|call| call.contains("for-each-ref"))
            .count(),
        1,
        "{calls}"
    );
    assert!(
        calls.contains("--format=%(refname)%00%(symref)%00 refs/heads refs/remotes"),
        "{calls}"
    );
}

#[test]
fn machine_readable_commands_keep_themed_feedback_off_stdout() {
    let repo = Repository::new();
    let mut get = Command::cargo_bin("pando").unwrap();
    get.args(["get", "branch"])
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");

    let queried = run_pty_command(get, b"");

    assert!(queried.status.success(), "{}", queried.stderr);
    assert_eq!(queried.stdout, "main\n");
    assert!(!queried.stdout.contains('\u{1b}'));
    assert_eq!(
        queried.stderr, "",
        "get answers with the requested value alone, so nothing reaches stderr"
    );

    let xdg = tempfile::tempdir().unwrap();
    let mut trust = Command::cargo_bin("pando").unwrap();
    trust
        .args(["trust", "status"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("CLICOLOR_FORCE", "1");

    let inspected = run_pty_command(trust, b"");

    assert!(inspected.status.success(), "{}", inspected.stderr);
    assert_eq!(inspected.stdout, "");
    assert!(
        inspected.stderr.contains(&forced_style(
            pando::ui::muted_style(),
            "Hook trust status checked."
        )),
        "{}",
        inspected.stderr
    );
}

#[test]
fn get_prints_exact_current_context_values_and_stable_ports() {
    let repo = Repository::new();
    let nested = repo.linked.join("nested");
    fs::create_dir(&nested).unwrap();

    for (property, expected) in [
        ("branch", "feature".to_owned()),
        ("slug", "feature".to_owned()),
        (
            "worktree-path",
            repo.linked.canonicalize().unwrap().display().to_string(),
        ),
        (
            "primary-worktree-path",
            repo.main.canonicalize().unwrap().display().to_string(),
        ),
        ("port", "13054".to_owned()),
    ] {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args(["get", property])
            .current_dir(&nested)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{property}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            output.stdout,
            format!("{expected}\n").as_bytes(),
            "{property}"
        );
        assert_eq!(
            output.stderr, b"",
            "{property}: get writes only the requested value"
        );
    }
}

#[test]
fn get_slug_normalizes_the_current_branch_name() {
    let repo = Repository::new();
    let worktree = repo.add_worktree("slug", "Feature_Some.Branch");

    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "slug"])
        .current_dir(&worktree)
        .output()
        .unwrap();
    assert!(human.status.success());
    assert_eq!(human.stdout, b"feature-some-branch\n");
    assert_eq!(human.stderr, b"");

    let json = json_command(&worktree, &["get", "slug", "--output", "json"], None);
    assert!(json.status.success());
    let json = assert_json_pure(&json);
    assert_eq!(json["result"]["property"], "slug");
    assert_eq!(json["result"]["value"], "feature-some-branch");
}

#[cfg(target_os = "linux")]
#[test]
fn primary_repository_identity_preserves_non_utf8_unix_path_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let primary = temp
        .path()
        .join(OsString::from_vec(b"primary-\xff".to_vec()));
    fs::create_dir(&primary).unwrap();
    git(&primary, ["init", "-b", "main"]);
    git(&primary, ["config", "user.email", "test@example.com"]);
    git(&primary, ["config", "user.name", "Test User"]);
    git(&primary, ["config", "commit.gpgsign", "false"]);
    git(&primary, ["commit", "--allow-empty", "-m", "initial"]);

    let queried = Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "primary-worktree-path"])
        .current_dir(&primary)
        .output()
        .unwrap();
    let mut expected = primary
        .canonicalize()
        .unwrap()
        .as_os_str()
        .as_bytes()
        .to_vec();
    expected.push(b'\n');
    assert!(
        queried.status.success(),
        "{}",
        String::from_utf8_lossy(&queried.stderr)
    );
    assert_eq!(queried.stdout, expected);

    let switched = json_command(&primary, &["switch", "main", "--output", "json"], None);
    assert!(
        switched.status.success(),
        "{}",
        String::from_utf8_lossy(&switched.stderr)
    );
    let switched = assert_json_pure(&switched);
    assert_eq!(switched["result"]["destination"]["encoding"], "base64");

    let trust = json_command(
        &primary,
        &["trust", "status", "--input-output", "json"],
        None,
    );
    assert!(
        trust.status.success(),
        "{}",
        String::from_utf8_lossy(&trust.stderr)
    );
    assert_eq!(assert_json_pure(&trust)["status"], "success");
}

#[cfg(target_os = "linux")]
#[test]
fn path_queries_preserve_non_utf8_unix_path_bytes() {
    let repo = Repository::new();
    let non_utf8_parent = repo
        .temp
        .path()
        .join(OsString::from_vec(b"non-utf8-\xff".to_vec()));
    fs::create_dir(&non_utf8_parent).unwrap();
    let path = non_utf8_parent.join("linked");
    let output = Command::new("git")
        .args(["worktree", "add", "-b", "non-utf8-path"])
        .arg(&path)
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let queried = Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "worktree-path"])
        .current_dir(&path)
        .output()
        .unwrap();
    let mut expected = path.canonicalize().unwrap().as_os_str().as_bytes().to_vec();
    expected.push(b'\n');

    assert!(
        queried.status.success(),
        "{}",
        String::from_utf8_lossy(&queried.stderr)
    );
    assert_eq!(queried.stdout, expected);
}

#[test]
fn switch_creates_an_existing_branch_at_the_configured_root() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "topic/nested"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "topic/nested"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    let destination = root.join("topic/nested");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display()).as_bytes()
    );
    assert!(destination.join(".git").exists());
}

/// Points global configuration at `root` and returns the configuration home to pass through.
fn config_home_with_root(root: &Path) -> TempDir {
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    xdg
}

fn create_command(repo: &Repository, xdg: &TempDir, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("pando")
        .unwrap()
        .args(args)
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap()
}

#[test]
fn create_makes_a_new_branch_without_confirmation() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    // No PTY: a confirmation prompt here would fail the interactivity preflight.
    let output = create_command(&repo, &xdg, &["create", "topic/fresh"]);
    let destination = root.join("topic/fresh");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display()).as_bytes()
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("Creating branch \"topic/fresh\""),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Create this branch and worktree?"),
        "{stderr}"
    );
    assert!(destination.join(".git").exists());
    assert!(
        git_output(&repo.main, ["branch", "--list", "topic/fresh"]).contains("topic/fresh"),
        "create should leave the branch behind"
    );
}

#[test]
fn create_checks_out_an_existing_local_branch_without_announcing_a_new_one() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "existing"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(&repo, &xdg, &["create", "existing"]);
    let destination = root.join("existing");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display()).as_bytes()
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("Creating branch"), "{stderr}");
}

#[test]
fn create_refuses_a_branch_that_already_has_a_worktree() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(&repo, &xdg, &["create", "feature"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"", "a refusal must not print a destination");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("already registered"), "{stderr}");
    assert!(stderr.contains("pando switch feature"), "{stderr}");
}

#[test]
fn create_dry_run_previews_a_new_branch_and_refuses_a_registered_one() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let preview = create_command(&repo, &xdg, &["create", "topic/preview", "--dry-run"]);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(preview.stdout, b"");
    assert!(
        String::from_utf8(preview.stderr)
            .unwrap()
            .contains("Would create a worktree for topic/preview")
    );
    assert!(!root.exists(), "a preview must not create the root");
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/preview"]),
        ""
    );

    let registered = create_command(&repo, &xdg, &["create", "feature", "--dry-run"]);
    assert!(!registered.status.success());
    assert_eq!(registered.stdout, b"");
    assert!(
        String::from_utf8(registered.stderr)
            .unwrap()
            .contains("already registered")
    );
}

#[test]
fn create_requires_a_branch() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(&repo, &xdg, &["create"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("create requires a branch")
    );
}

#[test]
fn create_runs_post_create_hooks_like_switch() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: prepare\n      command: printf hook-ran > hook.txt\n",
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "hooked"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    // Hook approval is a separate trust boundary that `create` still prompts for.
    let output = run_pty_command(command, b"y\r");
    let destination = root.join("hooked");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display())
    );
    assert_eq!(
        fs::read_to_string(destination.join("hook.txt")).unwrap(),
        "hook-ran"
    );
}

#[test]
fn human_post_create_hooks_stream_live_and_keep_stdin_interactive() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: interactive\n      command: 'printf hook-ready; while IFS= read -r value && [ -z \"$value\" ]; do :; done; printf %s \"$value\" > hook-input; pwd -P > hook-cwd'\n",
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "interactive"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let window = Winsize {
        ws_row: 24,
        ws_col: 600,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let PtySession {
        mut child,
        mut master_writer,
        mut master_reader,
    } = start_pty_command(command, window);
    let (chunks_sender, chunks_receiver) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        loop {
            match master_reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let chunk = buffer[..read].to_vec();
                    bytes.extend_from_slice(&chunk);
                    let _ = chunks_sender.send(chunk);
                }
            }
        }
        bytes
    });

    master_writer.write_all(b"y\r").unwrap();
    master_writer.flush().unwrap();
    let mut live_stderr = Vec::new();
    while !live_stderr
        .windows(b"hook-ready".len())
        .any(|bytes| bytes == b"hook-ready")
    {
        live_stderr.extend(
            chunks_receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("hook output was not streamed before it requested input"),
        );
    }
    assert!(child.try_wait().unwrap().is_none());
    master_writer.write_all(b"typed-value\r").unwrap();
    master_writer.flush().unwrap();
    drop(master_writer);

    let output = finish_pty_command(child, reader);
    let destination = root.join("interactive").canonicalize().unwrap();
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, format!("{}\n", destination.display()));
    assert_eq!(
        fs::read_to_string(destination.join("hook-input")).unwrap(),
        "typed-value"
    );
    assert_eq!(
        fs::read_to_string(destination.join("hook-cwd")).unwrap(),
        format!("{}\n", destination.display())
    );
    assert_eq!(
        output
            .stderr
            .matches("Running post-create interactive:")
            .count(),
        1,
        "{}",
        output.stderr
    );
    let approval = output
        .stderr
        .find("Trust and run these commands for this repository?")
        .unwrap();
    let execution = output
        .stderr
        .find("Running post-create interactive:")
        .unwrap();
    assert!(approval < execution, "{}", output.stderr);
}

#[test]
fn create_refuses_post_create_hooks_without_a_terminal() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: prepare\n      command: true\n",
    )
    .unwrap();

    let output = create_command(&repo, &xdg, &["create", "hooked"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert!(!root.join("hooked").exists());
}

#[test]
fn failed_post_create_hook_preserves_destination_and_nonzero_status() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "hooked"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: prepare\n      command: printf hook-output; exit 23\n",
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "hooked"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\r");
    let destination = root.join("hooked");

    assert!(!output.status.success());
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display())
    );
    assert!(output.stderr.contains("prepare"), "{}", output.stderr);
    assert!(
        output.stderr.contains("printf hook-output; exit 23"),
        "{}",
        output.stderr
    );
    assert!(output.stderr.contains("hook-output"), "{}", output.stderr);
    assert!(destination.exists());
}

#[test]
fn detached_branch_queries_fail_without_stdout() {
    let repo = Repository::new();
    git(&repo.linked, ["checkout", "--detach"]);

    for property in ["branch", "port"] {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args(["get", property])
            .current_dir(&repo.linked)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stdout, b"");
        assert!(String::from_utf8_lossy(&output.stderr).contains("detached"));
    }
}

#[test]
fn ignored_local_configuration_overrides_the_global_root() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let global_root = repo.temp.path().join("global");
    let local_root = repo.temp.path().join("local");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", global_root.display()),
    )
    .unwrap();
    fs::write(repo.main.join(".gitignore"), "/.pando.local.yaml\n").unwrap();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        format!("worktrees:\n  root: {}\n", local_root.display()),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "worktree-root"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!(
            "{}\n",
            repo.temp
                .path()
                .canonicalize()
                .unwrap()
                .join("local")
                .display()
        )
        .as_bytes()
    );
}

#[test]
fn nonignored_local_configuration_is_rejected() {
    let repo = Repository::new();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        "worktrees:\n  root: local\n",
    )
    .unwrap();

    Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "worktree-root"])
        .current_dir(&repo.main)
        .env("HOME", repo.temp.path())
        .env_remove("XDG_CONFIG_HOME")
        .assert()
        .failure()
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("must be Git-ignored"));
}

#[test]
fn tracked_local_configuration_is_rejected_even_with_an_ignore_rule() {
    let repo = Repository::new();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        "worktrees:\n  root: local\n",
    )
    .unwrap();
    git(&repo.main, ["add", ".pando.local.yaml"]);
    git(&repo.main, ["commit", "-m", "track unsafe local config"]);
    fs::write(repo.main.join(".gitignore"), "/.pando.local.yaml\n").unwrap();

    Command::cargo_bin("pando")
        .unwrap()
        .args(["get", "worktree-root"])
        .current_dir(&repo.main)
        .env("HOME", repo.temp.path())
        .env_remove("XDG_CONFIG_HOME")
        .assert()
        .failure()
        .stderr(predicate::str::contains("must be Git-ignored"));
}

#[test]
fn switch_creates_a_tracking_worktree_from_fetched_remote_state() {
    let repo = Repository::new();
    let remote = repo.temp.path().join("origin.git");
    git(
        repo.temp.path(),
        ["init", "--bare", remote.to_str().unwrap()],
    );
    git(
        &repo.main,
        ["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo.main, ["branch", "collab"]);
    git(&repo.main, ["push", "origin", "collab"]);
    git(&repo.main, ["branch", "-D", "collab"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "collab"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let destination = root.join("collab");
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display()).as_bytes()
    );
    let upstream = Command::new("git")
        .args([
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ])
        .current_dir(&destination)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(upstream.stdout).unwrap().trim(),
        "origin/collab"
    );
}

#[test]
fn ambiguous_remote_branches_fail_noninteractively_before_mutation() {
    let repo = Repository::new();
    let origin = repo.temp.path().join("origin.git");
    let upstream = repo.temp.path().join("upstream.git");
    git(
        repo.temp.path(),
        ["init", "--bare", origin.to_str().unwrap()],
    );
    git(
        repo.temp.path(),
        ["init", "--bare", upstream.to_str().unwrap()],
    );
    git(
        &repo.main,
        ["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(
        &repo.main,
        ["remote", "add", "upstream", upstream.to_str().unwrap()],
    );
    git(&repo.main, ["branch", "ambiguous"]);
    git(&repo.main, ["push", "origin", "ambiguous"]);
    git(&repo.main, ["push", "upstream", "ambiguous"]);
    git(&repo.main, ["branch", "-D", "ambiguous"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "ambiguous"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert!(stderr.contains("origin/ambiguous"), "{stderr}");
    assert!(stderr.contains("upstream/ambiguous"), "{stderr}");
    assert!(!root.join("ambiguous").exists());

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "ambiguous"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let selected = run_pty_command(command, b"\x1b[B\r");
    assert!(selected.status.success(), "{}", selected.stderr);
    assert_eq!(
        git_output(
            &root.join("ambiguous"),
            [
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}"
            ],
        ),
        "upstream/ambiguous"
    );
}

#[test]
fn remote_selection_caps_long_lists_to_a_scrollable_viewport() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!(
            "worktrees:\n  root: {}\n",
            repo.temp.path().join("worktrees").display()
        ),
    )
    .unwrap();
    for index in 0..12 {
        let remote = format!("remote-{index:02}");
        git(
            &repo.main,
            [
                "remote",
                "add",
                remote.as_str(),
                repo.main.to_str().unwrap(),
            ],
        );
        let reference = format!("refs/remotes/{remote}/many");
        git(&repo.main, ["update-ref", reference.as_str(), "HEAD"]);
    }

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "many"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command_with_rows(command, b"\x1b", 8);

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("remote-04/many"),
        "{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("remote-05/many"),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("remote selection cancelled"),
        "{}",
        output.stderr
    );
}

#[test]
fn remote_matching_requires_the_complete_branch_name() {
    let repo = Repository::new();
    let remote = repo.temp.path().join("origin.git");
    git(
        repo.temp.path(),
        ["init", "--bare", remote.to_str().unwrap()],
    );
    git(
        &repo.main,
        ["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo.main, ["branch", "team/foo"]);
    git(&repo.main, ["push", "origin", "team/foo"]);
    git(&repo.main, ["branch", "-D", "team/foo"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "foo"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert!(!root.join("foo").exists());
    let local = Command::new("git")
        .args(["show-ref", "--verify", "--quiet", "refs/heads/foo"])
        .current_dir(&repo.main)
        .status()
        .unwrap();
    assert!(!local.success());
}

#[test]
fn new_branch_is_confirmed_and_created_from_invoking_head() {
    let repo = Repository::new();
    fs::write(repo.linked.join("feature.txt"), "feature\n").unwrap();
    git(&repo.linked, ["add", "feature.txt"]);
    git(&repo.linked, ["commit", "-m", "feature head"]);
    fs::write(repo.linked.join("dirty.txt"), "left behind\n").unwrap();
    let source_head = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "stacked/new"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());

    let output = run_pty_command(command, b"y\r");
    let destination = root.join("stacked/new");

    assert!(output.status.success(), "{}", output.stderr);
    assert!(
        output.stderr.contains("remain in the source worktree"),
        "{}",
        output.stderr
    );
    assert_eq!(git_output(&destination, ["rev-parse", "HEAD"]), source_head);
    assert!(!destination.join("dirty.txt").exists());
}

#[test]
fn new_branch_confirmation_escape_is_reported_as_cancellation() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "cancelled-branch"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());

    let output = run_pty_command(command, b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("branch creation cancelled"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("error:"), "{}", output.stderr);
    assert!(!root.join("cancelled-branch").exists());
}

#[test]
fn shared_and_local_hooks_run_in_order_and_unchanged_commands_reuse_trust() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "hook-one"]);
    git(&repo.main, ["branch", "hook-two"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: shared\n      command: printf shared >> setup-order\n",
    )
    .unwrap();
    fs::write(repo.main.join(".gitignore"), "/.pando.local.yaml\n").unwrap();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        "hooks:\n  post-create:\n    - name: local\n      command: printf local >> setup-order\n",
    )
    .unwrap();

    let mut first = Command::cargo_bin("pando").unwrap();
    first
        .args(["switch", "hook-one"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let approved = run_pty_command(first, b"y\r");
    assert!(approved.status.success(), "{}", approved.stderr);
    assert_eq!(
        fs::read_to_string(root.join("hook-one/setup-order")).unwrap(),
        "sharedlocal"
    );

    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: renamed only\n      command: printf shared >> setup-order\n",
    )
    .unwrap();
    let reused = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "hook-two"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        reused.status.success(),
        "{}",
        String::from_utf8_lossy(&reused.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("hook-two/setup-order")).unwrap(),
        "sharedlocal"
    );
}

#[test]
fn declining_hook_approval_is_a_warning_without_mutation() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "declined-hook"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: touch should-not-exist\n",
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "declined-hook"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("CLICOLOR_FORCE", "1");

    let output = run_pty_command(command, b"n\r");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::warning_style(),
            "post-create commands approval declined; no commands were run"
        )),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("error:"), "{}", output.stderr);
    assert!(!root.join("declined-hook").exists());
}

#[test]
fn hook_approval_escape_reports_cancellation_without_mutation() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "cancelled-hook"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: touch should-not-exist\n",
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "cancelled-hook"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());

    let output = run_pty_command(command, b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output
            .stderr
            .contains("post-create commands approval cancelled"),
        "{}",
        output.stderr
    );
    assert!(!output.stderr.contains("error:"), "{}", output.stderr);
    assert!(!root.join("cancelled-hook").exists());
}

#[test]
fn incomplete_setup_retry_uses_the_registered_command_operation() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "retry-setup"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: test -f setup-ready\n",
    )
    .unwrap();

    let run = |input: &[u8]| {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["switch", "retry-setup"])
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        run_pty_command(command, input)
    };
    let failed = run(b"y\r");
    assert!(!failed.status.success());
    fs::write(root.join("retry-setup/setup-ready"), "ready\n").unwrap();

    let retried = run(b"\r");

    assert!(retried.status.success(), "{}", retried.stderr);
    assert_eq!(
        retried.stdout,
        format!(
            "{}\n",
            root.join("retry-setup").canonicalize().unwrap().display()
        )
    );
    assert!(
        retried.stderr.contains("Post-create setup complete"),
        "{}",
        retried.stderr
    );
}

#[test]
fn incomplete_setup_supports_enter_once_then_mark_complete() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "recover"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: exit 9\n",
    )
    .unwrap();

    let run = |input: &[u8]| {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["switch", "recover"])
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        run_pty_command(command, input)
    };
    let failed = run(b"y\r");
    assert!(!failed.status.success());
    let cancelled = run(b"\x1b");
    assert!(!cancelled.status.success());
    assert_eq!(cancelled.stdout, "");
    assert!(
        cancelled.stderr.contains("setup recovery cancelled"),
        "{}",
        cancelled.stderr
    );
    assert!(!cancelled.stderr.contains("error:"), "{}", cancelled.stderr);
    let moved = repo.temp.path().join("moved-recover");
    git(
        &repo.main,
        [
            "worktree",
            "move",
            root.join("recover").to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );
    let once = run(b"\x1b[B\r");
    assert!(!once.status.success());
    assert_eq!(
        once.stdout,
        format!("{}\n", moved.canonicalize().unwrap().display())
    );
    assert!(
        once.stderr.contains("remains incomplete"),
        "{}",
        once.stderr
    );
    let accepted = run(b"\x1b[B\x1b[B\r");
    assert!(accepted.status.success(), "{}", accepted.stderr);
    let final_switch = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "recover"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(final_switch.status.success());
}

#[test]
fn picker_branch_action_uses_the_shared_resolver_and_branch_entry_cancels() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "picker-existing"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    let run = |input: &[u8]| {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .arg("switch")
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        run_pty_command(command, input)
    };

    let created = run(b"Create\rpicker-existing\r");
    assert!(created.status.success(), "{}", created.stderr);
    assert!(
        created.stderr.contains(
            &pando::ui::interactive(pando::ui::heading_style())
                .apply_to("Branch name:")
                .to_string()
        ),
        "{}",
        created.stderr
    );
    assert!(root.join("picker-existing").exists(), "{}", created.stderr);

    let cancelled = run(b"\x1b[Z\x1b");
    assert!(!cancelled.status.success());
    assert_eq!(cancelled.stdout, "");
    assert!(
        cancelled.stderr.contains("branch entry cancelled"),
        "{}",
        cancelled.stderr
    );
    assert!(!cancelled.stderr.contains("error:"), "{}", cancelled.stderr);
}

#[test]
fn malformed_incomplete_state_is_a_contextual_error() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "malformed-state"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: exit 7\n",
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "malformed-state"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    assert!(!run_pty_command(command, b"y\r").status.success());
    let common = PathBuf::from(git_output(
        &repo.main,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let marker_dir = common.join("pando-state/incomplete");
    let marker = fs::read_dir(marker_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(marker, "truncated").unwrap();

    let retried = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "malformed-state"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(!retried.status.success());
    assert_eq!(retried.stdout, b"");
    assert!(
        String::from_utf8(retried.stderr)
            .unwrap()
            .contains("failed to parse incomplete setup record")
    );
}

#[test]
fn detached_incomplete_worktree_can_retry_setup_from_the_picker() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "detached-retry"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: exit 8\n",
    )
    .unwrap();
    let mut create = Command::cargo_bin("pando").unwrap();
    create
        .args(["switch", "detached-retry"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    assert!(!run_pty_command(create, b"y\r").status.success());
    let destination = root.join("detached-retry");
    git(&destination, ["checkout", "--detach"]);
    let mut retry = Command::cargo_bin("pando").unwrap();
    retry
        .arg("switch")
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());

    let retried = run_pty_command(retry, b"detached-retry\x1b[B\r\r");

    assert!(
        !retried.status.success(),
        "stdout={} stderr={}",
        retried.stdout,
        retried.stderr
    );
    assert_eq!(
        retried.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display())
    );
    assert!(
        retried.stderr.contains("post-create setup failed"),
        "{}",
        retried.stderr
    );
}

#[test]
fn recovery_retry_uses_current_commands_and_rechecks_trust() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "retry"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: exit 9\n",
    )
    .unwrap();
    let run = |input: &[u8]| {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["switch", "retry"])
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        run_pty_command(command, input)
    };
    assert!(!run(b"y\r").status.success());
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: printf repaired > repaired.txt\n",
    )
    .unwrap();

    let retried = run(b"\ry\r");

    assert!(retried.status.success(), "{}", retried.stderr);
    assert!(
        retried.stderr.contains("repaired.txt"),
        "{}",
        retried.stderr
    );
    assert_eq!(
        fs::read_to_string(root.join("retry/repaired.txt")).unwrap(),
        "repaired"
    );
}

#[test]
fn interrupted_setup_emits_no_destination_and_empty_hooks_clear_its_record() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "interrupted"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: kill -INT $$\n",
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "interrupted"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());

    let interrupted = run_pty_command(command, b"y\r");

    assert!(!interrupted.status.success());
    assert_eq!(interrupted.stdout, "");
    assert!(root.join("interrupted").exists());
    fs::remove_file(repo.main.join(".pando.yaml")).unwrap();
    let cleared = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "interrupted"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        cleared.status.success(),
        "{}",
        String::from_utf8_lossy(&cleared.stderr)
    );
    assert_ne!(cleared.stdout, b"");
}

#[test]
fn installed_zsh_enters_destination_but_preserves_hook_failure_status() {
    if Command::new("zsh").arg("--version").output().is_err() {
        eprintln!("skipping: zsh is not installed");
        return;
    }
    let repo = Repository::new();
    git(&repo.main, ["branch", "zsh-hook"]);
    let home = tempfile::tempdir().unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let installed = run_install(home.path(), xdg.path(), None, b"y\r");
    assert!(installed.status.success(), "{}", installed.stderr);
    let root = repo.temp.path().join("created");
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: exit 17\n",
    )
    .unwrap();
    let integration = xdg.path().join("pando/pando.zsh");
    let binary = PathBuf::from(
        Command::cargo_bin("pando")
            .unwrap()
            .get_program()
            .to_owned(),
    );
    let script = format!(
        "source {}; pando switch zsh-hook; rc=$?; builtin pwd -P; exit $rc",
        shell_quote(&integration)
    );
    let path = format!(
        "{}:{}",
        binary.parent().unwrap().display(),
        std::env::var("PATH").unwrap()
    );
    let output = run_pty_command(
        {
            let mut command = Command::new("zsh");
            command
                .args(["-f", "-c", &script])
                .current_dir(&repo.main)
                .env("PATH", path)
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", xdg.path());
            command
        },
        b"y\r",
    );

    assert!(!output.status.success());
    assert_eq!(
        output.stdout,
        format!(
            "{}\n{}\n",
            root.join("zsh-hook").canonicalize().unwrap().display(),
            repo.main.canonicalize().unwrap().display()
        )
    );
}

#[test]
fn trust_status_reset_and_reapproval_follow_the_current_command_hash() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "trusted-one"]);
    git(&repo.main, ["branch", "trusted-two"]);
    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: 'true'\n",
    )
    .unwrap();
    let command = |args: &[&str]| {
        Command::cargo_bin("pando")
            .unwrap()
            .args(args)
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path())
            .output()
            .unwrap()
    };
    let untrusted = command(&["trust", "status"]);
    assert_eq!(untrusted.stdout, b"");
    assert!(
        String::from_utf8(untrusted.stderr)
            .unwrap()
            .contains("not trusted")
    );

    let mut approve = Command::cargo_bin("pando").unwrap();
    approve
        .args(["switch", "trusted-one"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    assert!(run_pty_command(approve, b"y\r").status.success());
    let trusted = command(&["trust", "status"]);
    assert_eq!(trusted.stdout, b"");
    assert!(
        String::from_utf8(trusted.stderr)
            .unwrap()
            .contains("are trusted")
    );

    let reset = command(&["trust", "reset"]);
    assert_eq!(reset.stdout, b"");
    assert!(String::from_utf8(reset.stderr).unwrap().contains("Reset"));
    let reset_again = command(&["trust", "reset"]);
    assert_eq!(reset_again.stdout, b"");
    assert!(
        String::from_utf8(reset_again.stderr)
            .unwrap()
            .contains("No saved")
    );
    let trust_json = fs::read(xdg.path().join("pando/trust.json")).unwrap();
    serde_json::from_slice::<serde_json::Value>(&trust_json).unwrap();

    let refused = command(&["switch", "trusted-two"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8(refused.stderr)
            .unwrap()
            .contains("no interactive terminal")
    );
    assert!(!root.join("trusted-two").exists());
}

#[test]
fn empty_hook_phases_do_not_read_malformed_trust_storage() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(xdg.path().join("pando/trust.json"), "not-json").unwrap();

    Command::cargo_bin("pando")
        .unwrap()
        .args(["trust", "status"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .assert()
        .success()
        .stderr(predicate::str::contains("No post-create are configured"));
}

#[test]
fn configured_hook_phase_rejects_malformed_trust_storage() {
    let repo = Repository::new();
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: true\n",
    )
    .unwrap();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(xdg.path().join("pando/trust.json"), "not-json").unwrap();

    Command::cargo_bin("pando")
        .unwrap()
        .args(["trust", "status"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains("failed to parse trust storage"));

    Command::cargo_bin("pando")
        .unwrap()
        .args(["--output", "json", "trust", "status"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .assert()
        .failure()
        .stdout(predicate::str::contains("failed to parse trust storage"))
        .stderr(predicate::str::is_empty());
}

fn git_output<const N: usize>(dir: &Path, args: [&str; N]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn branch_description(dir: &Path, branch: &str) -> Option<String> {
    let key = format!("branch.{branch}.description");
    let mut output = Command::new("git")
        .args(["config", "--null", "--get", &key])
        .current_dir(dir)
        .output()
        .unwrap();
    match output.status.code() {
        Some(0) => {
            assert_eq!(output.stdout.last(), Some(&0));
            output.stdout.pop();
            Some(String::from_utf8(output.stdout).unwrap())
        }
        Some(1) => None,
        _ => panic!("{}", String::from_utf8_lossy(&output.stderr)),
    }
}

fn run_install(home: &Path, xdg: &Path, zdotdir: Option<&Path>, input: &[u8]) -> PtyOutput {
    let mut command = install_command(home, xdg, zdotdir);
    command.env("CLICOLOR_FORCE", "1");
    run_pty_command(command, input)
}

fn install_command(home: &Path, xdg: &Path, zdotdir: Option<&Path>) -> Command {
    let mut command = guided_install_command(home, xdg, zdotdir);
    command.arg("--no-guide");
    command
}

fn guided_install_command(home: &Path, xdg: &Path, zdotdir: Option<&Path>) -> Command {
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("install")
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", xdg);
    if let Some(zdotdir) = zdotdir {
        command.env("ZDOTDIR", zdotdir);
    } else {
        command.env_remove("ZDOTDIR");
    }
    command
}

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

struct PtyOutput {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

fn forced_style(style: console::Style, value: impl std::fmt::Display) -> String {
    style.force_styling(true).apply_to(value).to_string()
}

fn elapsed_seconds_after(stderr: &str, label: &str) -> Option<u64> {
    let plain = console::strip_ansi_codes(stderr);
    plain.lines().find_map(|line| {
        let start = line.find(label)?;
        line[start + label.len()..]
            .split_whitespace()
            .next()?
            .strip_suffix('s')?
            .parse()
            .ok()
    })
}

fn contains_sgr(value: &str) -> bool {
    let bytes = value.as_bytes();
    (0..bytes.len().saturating_sub(2)).any(|start| {
        bytes[start..].starts_with(b"\x1b[")
            && bytes[start + 2..]
                .iter()
                .find(|byte| byte.is_ascii_alphabetic())
                .is_some_and(|terminator| *terminator == b'm')
    })
}

fn run_switch(cwd: &Path, input: &[u8]) -> PtyOutput {
    let mut command = Command::cargo_bin("pando").unwrap();
    command.arg("switch").current_dir(cwd);
    run_pty_command(command, input)
}

fn run_terminal_command(mut command: Command) -> PtyOutput {
    let stdout_pty = openpty(None, None).unwrap();
    let stderr_pty = openpty(None, None).unwrap();
    let mut stdout_reader = fs::File::from(stdout_pty.master);
    let mut stderr_reader = fs::File::from(stderr_pty.master);
    let mut child = command
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_pty.slave))
        .stderr(Stdio::from(stderr_pty.slave))
        .spawn()
        .unwrap();
    drop(command);

    let stdout = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout_reader.read_to_end(&mut bytes);
        bytes
    });
    let stderr = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr_reader.read_to_end(&mut bytes);
        bytes
    });
    let status = child.wait().unwrap();
    PtyOutput {
        status,
        stdout: String::from_utf8_lossy(&stdout.join().unwrap()).into_owned(),
        stderr: String::from_utf8_lossy(&stderr.join().unwrap()).into_owned(),
    }
}

fn run_pty_command(command: Command, input: &[u8]) -> PtyOutput {
    run_pty_command_with_rows(command, input, 24)
}

fn run_pty_command_with_rows(command: Command, input: &[u8], rows: u16) -> PtyOutput {
    run_pty_command_with_size(command, input, rows, 600)
}

struct PtySession {
    child: std::process::Child,
    master_writer: fs::File,
    master_reader: fs::File,
}

fn start_pty_command(mut command: Command, window: Winsize) -> PtySession {
    let pty = openpty(Some(&window), None).unwrap();
    // A fresh PTY enables IXON, so the line discipline treats Ctrl-S (`\x13`,
    // XOFF) as flow control and suspends output until it sees XON. Tests that
    // drive Ctrl-S never send XON, so any byte landing while the child is in
    // cooked mode wedges it forever in `write`. `console` only clears IXON for
    // the duration of a single `read_key` and restores cooked mode in between,
    // so that window reopens after every keystroke. Disable flow control up
    // front and Ctrl-S is delivered to the picker as an ordinary byte.
    let mut termios = tcgetattr(&pty.slave).unwrap();
    termios
        .input_flags
        .remove(InputFlags::IXON | InputFlags::IXOFF | InputFlags::IXANY);
    tcsetattr(&pty.slave, SetArg::TCSANOW, &termios).unwrap();
    let stdin_fd = dup(&pty.slave).unwrap();
    let stderr_fd = dup(&pty.slave).unwrap();
    let master_writer = fs::File::from(dup(&pty.master).unwrap());
    let master_reader = fs::File::from(pty.master);
    let child = command
        .env("TERM", "xterm-256color")
        .stdin(Stdio::from(stdin_fd))
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_fd))
        .spawn()
        .unwrap();
    drop(command);
    drop(pty.slave);
    PtySession {
        child,
        master_writer,
        master_reader,
    }
}

fn finish_pty_command(
    mut child: std::process::Child,
    reader: thread::JoinHandle<Vec<u8>>,
) -> PtyOutput {
    let status = child.wait().unwrap();
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let stderr = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
    PtyOutput {
        status,
        stdout,
        stderr,
    }
}

fn run_pty_command_with_size(command: Command, input: &[u8], rows: u16, columns: u16) -> PtyOutput {
    let window = Winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let PtySession {
        child,
        mut master_writer,
        mut master_reader,
    } = start_pty_command(command, window);
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = master_reader.read_to_end(&mut bytes);
        bytes
    });
    master_writer.write_all(input).unwrap();
    master_writer.flush().unwrap();
    drop(master_writer);
    finish_pty_command(child, reader)
}

fn run_resized_pty_command(
    command: Command,
    initial_size: (u16, u16),
    resized: (u16, u16),
    input: &[u8],
) -> PtyOutput {
    let initial_window = Winsize {
        ws_row: initial_size.0,
        ws_col: initial_size.1,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let PtySession {
        child,
        mut master_writer,
        mut master_reader,
    } = start_pty_command(command, initial_window);
    let (ready_sender, ready_receiver) = std::sync::mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        let mut ready_sender = Some(ready_sender);
        loop {
            match master_reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    bytes.extend_from_slice(&buffer[..read]);
                    if bytes
                        .windows("Choose a worktree".len())
                        .any(|window| window == b"Choose a worktree")
                    {
                        if let Some(sender) = ready_sender.take() {
                            sender.send(()).unwrap();
                        }
                    }
                }
            }
        }
        bytes
    });
    ready_receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("picker did not render before the resize");
    let resized_window = Winsize {
        ws_row: resized.0,
        ws_col: resized.1,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `master_writer` owns a valid PTY descriptor and the ioctl only
    // reads the fully initialized window-size value for this call.
    let resized = unsafe {
        nix::libc::ioctl(
            master_writer.as_raw_fd(),
            nix::libc::TIOCSWINSZ,
            &raw const resized_window,
        )
    };
    assert_eq!(resized, 0);
    master_writer.write_all(input).unwrap();
    master_writer.flush().unwrap();
    drop(master_writer);
    finish_pty_command(child, reader)
}

fn find_executable(name: &str) -> PathBuf {
    let output = Command::new("sh")
        .args(["-c", &format!("command -v {name}")])
        .output()
        .unwrap();
    assert!(output.status.success());
    PathBuf::from(String::from_utf8(output.stdout).unwrap().trim())
}

#[test]
fn commit_with_explicit_message_stages_all_change_kinds() {
    let repo = Repository::new();
    fs::write(repo.main.join("README.md"), "updated\n").unwrap();
    fs::write(repo.main.join("added.txt"), "added\n").unwrap();
    fs::write(repo.main.join("deleted.txt"), "delete me\n").unwrap();
    git(&repo.main, ["add", "deleted.txt"]);
    git(&repo.main, ["commit", "-m", "add deletable file"]);
    fs::remove_file(repo.main.join("deleted.txt")).unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["commit", "--stage-all", "-m", "feat: commit every change"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Running pre-commit hooks"), "{stderr}");
    assert!(
        elapsed_seconds_after(&stderr, "Created commit").is_some(),
        "commit completion omitted its duration: {stderr}"
    );
    assert!(stderr.contains("feat: commit every change"), "{stderr}");
    assert!(stderr.contains("Staged changes:"), "{stderr}");
    assert!(stderr.contains("README.md"), "{stderr}");
    assert!(stderr.contains("added.txt"), "{stderr}");
    assert!(stderr.contains("deleted.txt"), "{stderr}");
    assert!(
        stderr.contains("insertions(+)") && stderr.contains("deletions(-)"),
        "{stderr}"
    );
    let subject = Command::new("git")
        .args(["log", "-1", "--format=%s"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(subject.stdout).unwrap().trim(),
        "feat: commit every change"
    );
    let changed = Command::new("git")
        .args(["show", "--format=", "--name-only", "HEAD"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    let changed = String::from_utf8(changed.stdout).unwrap();
    assert!(
        changed.contains("README.md")
            && changed.contains("added.txt")
            && changed.contains("deleted.txt")
    );
}

#[test]
fn commit_streams_and_clears_successful_pre_commit_hook_output() {
    let repo = Repository::new();
    let hook = repo.main.join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'pre-commit stdout\\n'\nprintf 'pre-commit stderr\\n' >&2\nsleep 5\nprintf 'pre-commit finished\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.main.join("README.md"), "updated\n").unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--stage-all", "-m", "test: stream hook output"])
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");
    let window = Winsize {
        ws_row: 24,
        ws_col: 600,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let PtySession {
        mut child,
        master_writer,
        mut master_reader,
    } = start_pty_command(command, window);
    drop(master_writer);
    let (started_sender, started_receiver) = std::sync::mpsc::sync_channel(1);
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        let mut started_sender = Some(started_sender);
        loop {
            match master_reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    bytes.extend_from_slice(&buffer[..read]);
                    if bytes
                        .windows("pre-commit stderr".len())
                        .any(|window| window == b"pre-commit stderr")
                    {
                        if let Some(sender) = started_sender.take() {
                            sender.send(()).unwrap();
                        }
                    }
                }
            }
        }
        bytes
    });

    started_receiver
        .recv_timeout(std::time::Duration::from_secs(4))
        .expect("pre-commit output was buffered until the hook completed");
    assert!(child.try_wait().unwrap().is_none());
    let output = finish_pty_command(child, reader);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("pre-commit stdout"),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("pre-commit stderr"),
        "{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("pre-commit finished"),
        "{}",
        output.stderr
    );
    let plain_stderr = console::strip_ansi_codes(&output.stderr);
    let running = plain_stderr.find("Running pre-commit hooks").unwrap();
    let hook = plain_stderr.find("pre-commit stdout").unwrap();
    let created = plain_stderr.find("Created commit").unwrap();
    assert!(running < hook && hook < created, "{}", output.stderr);
    let separator =
        plain_stderr[running + "Running pre-commit hooks".len()..hook].replace("\r\n", "\n");
    assert_eq!(separator, "\n", "{}", output.stderr);
    assert!(
        output.stderr.contains(&forced_style(
            pando::ui::heading_style(),
            "Running pre-commit hooks"
        )),
        "Running pre-commit hooks should use the shared heading color: {}",
        output.stderr
    );
    assert!(
        elapsed_seconds_after(&output.stderr, "Created commit").is_some_and(|seconds| seconds >= 5),
        "commit completion did not report hook duration: {}",
        output.stderr
    );
    let finished = output.stderr.find("pre-commit finished").unwrap();
    let created_raw = output.stderr.find("Created commit").unwrap();
    assert!(
        output.stderr[finished..created_raw].contains("\x1b[2K"),
        "successful hook output should be cleared before commit completion: {}",
        output.stderr
    );
}

#[test]
fn commit_keeps_pre_commit_hook_output_when_hook_fails() {
    let repo = Repository::new();
    let hook = repo.main.join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'pre-commit failed stdout\\n'\nprintf 'pre-commit failed stderr\\n' >&2\nexit 23\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo.main.join("README.md"), "updated\n").unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--stage-all", "-m", "test: failed hook output"])
        .current_dir(&repo.main)
        .env("CLICOLOR_FORCE", "1");
    let output = run_terminal_command(command);

    assert!(!output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let failed = output.stderr.find("pre-commit failed stdout").unwrap();
    assert!(output.stderr.contains("pre-commit failed stderr"));
    assert!(
        !output.stderr[failed..].contains("\x1b[2K"),
        "failed hook output should remain visible: {}",
        output.stderr
    );
}

#[test]
fn shared_commit_generator_requires_standalone_approval_interactively() {
    let repo = Repository::new();
    fs::write(
        repo.main.join(".pando.yaml"),
        "commit:\n  generation:\n    command: printf\n",
    )
    .unwrap();
    fs::write(repo.main.join("generated.txt"), "content\n").unwrap();
    let xdg = tempfile::tempdir().unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--stage-all"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path());

    let output = run_pty_command(command, b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("run pando trust commit-approve"),
        "{}",
        output.stderr
    );
    assert_eq!(
        Command::new("git")
            .args(["diff", "--cached", "--quiet"])
            .current_dir(&repo.main)
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
}

#[test]
fn shared_commit_generator_approval_preflights_noninteractive_terminals() {
    let repo = Repository::new();
    fs::write(
        repo.main.join(".pando.yaml"),
        "commit:\n  generation:\n    command: printf\n",
    )
    .unwrap();
    fs::write(repo.main.join("generated.txt"), "content\n").unwrap();
    let xdg = tempfile::tempdir().unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["commit", "--stage-all"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert!(
        stderr.contains("run pando trust commit-approve"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("repository requests these commit generation settings"),
        "{stderr}"
    );
    assert_eq!(
        Command::new("git")
            .args(["diff", "--cached", "--quiet"])
            .current_dir(&repo.main)
            .status()
            .unwrap()
            .code(),
        Some(0)
    );
}

#[test]
fn commit_generates_message_from_global_configuration() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: \"printf 'feat: generated\\n\\n- first change\\n- second change\\n'\"\n",
    ).unwrap();
    fs::write(repo.main.join("generated.txt"), "content\n").unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--stage-all"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("CLICOLOR_FORCE", "1");
    let output = run_terminal_command(command);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = &output.stderr;
    for heading in [
        "Staged changes:",
        "Generating commit message...",
        "Generated commit message:",
    ] {
        assert!(
            stderr.contains(&forced_style(pando::ui::heading_style(), heading)),
            "missing semantic heading {heading:?}: {stderr}"
        );
    }
    let plain_stderr = console::strip_ansi_codes(stderr);
    assert_eq!(
        plain_stderr.matches("Generated commit message").count(),
        1,
        "generation completion was printed more than once: {stderr}"
    );
    assert!(
        plain_stderr.lines().any(|line| {
            line.find("Generated commit message:").is_some_and(|start| {
                line[start + "Generated commit message:".len()..]
                    .split_whitespace()
                    .next()
                    .and_then(|duration| duration.strip_suffix('s'))
                    .is_some_and(|seconds| seconds.parse::<u64>().is_ok())
            })
        }),
        "generation completion omitted its duration: {stderr}"
    );
    assert!(
        stderr.contains(&forced_style(
            pando::ui::worktree_data_style(),
            "generated.txt"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&forced_style(
            pando::ui::worktree_data_style().bold(),
            "feat: generated"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&forced_style(
            pando::ui::success_style(),
            "Committed changes @"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains("\u{1b}[2m0s\u{1b}[0m") || stderr.contains("\u{1b}[2m1s\u{1b}[0m"),
        "missing muted elapsed metadata: {stderr}"
    );
    let hash = git_output(&repo.main, ["rev-parse", "--short=7", "HEAD"]);
    assert!(
        stderr.contains(&forced_style(pando::ui::muted_style(), hash)),
        "{stderr}"
    );
    let message = Command::new("git")
        .args(["log", "-1", "--format=%B"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(message.stdout).unwrap(),
        "feat: generated\n\n- first change\n- second change\n\n"
    );
}

#[test]
fn commit_generation_spinner_reports_elapsed_time() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: \"sleep 2; printf 'feat: generated\\n\\n- first change\\n- second change\\n'\"\n",
    )
    .unwrap();
    fs::write(repo.main.join("generated.txt"), "content\n").unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--stage-all"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("CLICOLOR_FORCE", "1");
    let output = run_terminal_command(command);

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let plain_stderr = console::strip_ansi_codes(&output.stderr);
    assert!(
        plain_stderr.contains("Generating commit message... 1s"),
        "generation spinner never displayed a nonzero elapsed time: {}",
        output.stderr
    );
    let completion_seconds = plain_stderr.lines().find_map(|line| {
        let start = line.find("Generated commit message:")?;
        line[start + "Generated commit message:".len()..]
            .split_whitespace()
            .next()?
            .strip_suffix('s')?
            .parse::<u64>()
            .ok()
    });
    assert!(
        completion_seconds.is_some_and(|seconds| seconds >= 2),
        "generation completion did not report the elapsed time: {}",
        output.stderr
    );
}

#[test]
fn commit_generator_failure_finishes_the_spinner_with_an_error_state() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: sleep 2; exit 23\n",
    )
    .unwrap();
    fs::write(repo.main.join("generated.txt"), "content\n").unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--stage-all"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("CLICOLOR_FORCE", "1");

    let output = run_terminal_command(command);

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let plain_stderr = console::strip_ansi_codes(&output.stderr);
    assert!(
        plain_stderr.contains("Generating commit message... 1s"),
        "generation spinner never displayed a nonzero elapsed time: {}",
        output.stderr
    );
    assert_eq!(
        plain_stderr
            .matches("Failed to generate commit message")
            .count(),
        1,
        "generation failure was printed more than once: {}",
        output.stderr
    );
    assert!(
        plain_stderr.contains("commit generator failed with status"),
        "{}",
        output.stderr
    );
}

#[test]
fn commit_generator_overflow_is_bounded_and_does_not_commit() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: dd if=/dev/zero bs=1024 count=80 2>/dev/null; cat >/dev/null\n",
    )
    .unwrap();
    fs::write(repo.main.join("large.txt"), "x".repeat(256 * 1024)).unwrap();
    git(&repo.main, ["add", "large.txt"]);
    let before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {
            "selection": "staged",
            "message": {"source": "configured_generator"},
            "dry_run": false
        }
    });

    let output = json_command_with_env(
        &repo.main,
        &["commit", "--input-output", "json"],
        Some(&request),
        &[("XDG_CONFIG_HOME", xdg.path())],
    );

    assert!(!output.status.success());
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "commit.generator_failed");
    let diagnostic = response["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["stream"] == "stdout")
        .expect("overflowing generator stdout is diagnosed");
    assert!(diagnostic["original_size"].as_u64().unwrap() > 64 * 1024);
    assert_eq!(diagnostic["truncated"], true);
    assert!(diagnostic["content"].as_str().unwrap().len() <= 64 * 1024);
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), before);
}

#[test]
fn commit_generator_trust_commands_distinguish_absent_and_user_controlled_settings() {
    let repo = Repository::new();
    let absent_xdg = tempfile::tempdir().unwrap();
    let absent = Command::cargo_bin("pando")
        .unwrap()
        .args(["trust", "commit-status"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", absent_xdg.path())
        .output()
        .unwrap();
    assert!(absent.status.success());
    assert_eq!(absent.stdout, b"");
    assert!(
        String::from_utf8(absent.stderr)
            .unwrap()
            .contains("No commit generator is configured.")
    );

    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: printf\n",
    )
    .unwrap();
    let controlled = Command::cargo_bin("pando")
        .unwrap()
        .args(["trust", "commit-status"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(controlled.status.success());
    assert_eq!(controlled.stdout, b"");
    assert!(
        String::from_utf8(controlled.stderr)
            .unwrap()
            .contains("The effective commit generator is user-controlled.")
    );

    let reset = Command::cargo_bin("pando")
        .unwrap()
        .args(["trust", "commit-reset"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(reset.status.success());
    assert_eq!(reset.stdout, b"");
    assert!(
        String::from_utf8(reset.stderr)
            .unwrap()
            .contains("No saved commit generator trust existed for this repository.")
    );
}

#[test]
fn commit_renders_custom_template_with_staged_context() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let captured = xdg.path().join("prompt.txt");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "commit:\n  generation:\n    command: 'cat > \"$CAPTURE\"; printf \"chore: generated\\n\\n- one\\n- two\\n\"'\n    template: |\n      repo={{ repo }} branch={{ branch }}\n      {% for subject in recent_commits %}history={{ subject }}\n      {% endfor %}{{ git_diff_stat }}\n      {{ git_diff }}\n",
    ).unwrap();
    fs::write(repo.main.join("custom.txt"), "content\n").unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["commit", "--stage-all"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("CAPTURE", &captured)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let prompt = fs::read_to_string(captured).unwrap();
    assert!(prompt.contains("repo=main branch=main"), "{prompt}");
    assert!(
        prompt.contains("history=initial") && prompt.contains("custom.txt"),
        "{prompt}"
    );
}

#[test]
fn bare_commit_uses_only_the_existing_index() {
    let repo = Repository::new();
    fs::write(repo.main.join("README.md"), "staged\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    fs::write(repo.main.join("README.md"), "unstaged\n").unwrap();
    fs::write(repo.main.join("untracked.txt"), "excluded\n").unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["commit", "-m", "fix: commit staged snapshot"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(git_output(&repo.main, ["show", "HEAD:README.md"]), "staged");
    assert_eq!(
        fs::read_to_string(repo.main.join("README.md")).unwrap(),
        "unstaged\n"
    );
    assert!(repo.main.join("untracked.txt").exists());
}

#[test]
fn human_and_json_provided_message_commits_share_one_semantic_result() {
    let repo = Repository::new();
    let parent = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let message = "fix: share commit operation";
    let timestamp = "2025-01-02T03:04:05Z";

    fs::write(repo.main.join("README.md"), "shared operation\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["commit", "--message", message])
        .current_dir(&repo.main)
        .env("GIT_AUTHOR_DATE", timestamp)
        .env("GIT_COMMITTER_DATE", timestamp)
        .output()
        .unwrap();
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    assert_eq!(human.stdout, b"");
    let human_commit = git_output(&repo.main, ["rev-parse", "HEAD"]);

    git(&repo.main, ["reset", "--hard", &parent]);
    fs::write(repo.main.join("README.md"), "shared operation\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "request_id": "commit-parity",
        "input": {
            "selection": "staged",
            "message": {"source": "provided", "value": message},
            "dry_run": false
        }
    });
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["commit", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("GIT_AUTHOR_DATE", timestamp)
        .env("GIT_COMMITTER_DATE", timestamp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let json = run_json_command(command, Some(&request));
    assert!(json.status.success());
    let response = assert_json_pure(&json);

    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), human_commit);
    assert_eq!(response["request_id"], "commit-parity");
    assert_eq!(response["result"]["commit"], human_commit);
    assert_eq!(response["result"]["selection"], "staged");
    assert_eq!(
        response["effects"],
        serde_json::json!([{
            "action": "commit.create",
            "attempted": true,
            "completed": true
        }])
    );
}

#[test]
fn json_dry_run_is_one_document_and_does_not_commit() {
    let repo = Repository::new();
    fs::write(repo.main.join("staged.txt"), "ready\n").unwrap();
    git(&repo.main, ["add", "staged.txt"]);
    let before = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args([
            "commit",
            "--dry-run",
            "--message",
            "test: preview",
            "--output",
            "json",
        ])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stderr, b"");
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "success");
    assert_eq!(value["result"]["outcome"], "dry_run");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), before);
}

fn json_command(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&serde_json::Value>,
) -> std::process::Output {
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_json_command(command, stdin)
}

fn json_command_with_env(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&serde_json::Value>,
    environment: &[(&str, &Path)],
) -> std::process::Output {
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(args)
        .current_dir(cwd)
        .envs(environment.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_json_command(command, stdin)
}

fn json_create_request(
    repo: &Repository,
    xdg: &TempDir,
    request: &serde_json::Value,
) -> std::process::Output {
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    run_json_command(command, Some(request))
}

fn run_raw_json_command(mut command: Command, stdin: &[u8]) -> std::process::Output {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    child.wait_with_output().unwrap()
}

fn run_json_command(
    mut command: Command,
    stdin: Option<&serde_json::Value>,
) -> std::process::Output {
    let mut child = command.spawn().unwrap();
    let mut child_stdin = child.stdin.take().unwrap();
    if let Some(value) = stdin {
        serde_json::to_writer(&mut child_stdin, value).unwrap();
    }
    drop(child_stdin);
    child.wait_with_output().unwrap()
}

fn assert_json_pure(output: &std::process::Output) -> serde_json::Value {
    assert_eq!(
        output.stderr,
        b"",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.last(), Some(&b'\n'));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn json_version_one_request_envelope_is_strict_and_preserves_identity() {
    let repo = Repository::new();
    let cases: &[(&[u8], &str, Option<&str>)] = &[
        (b"{", "json.invalid_request", None),
        (
            b"{\"schema_version\":1,\"input\":{\"property\":\"branch\"}} {}",
            "json.invalid_request",
            None,
        ),
        (
            b"{\"schema_version\":2,\"request_id\":\"unsupported-2\",\"input\":{\"property\":\"branch\"}}",
            "json.unsupported_schema_version",
            Some("unsupported-2"),
        ),
        (
            b"{\"schema_version\":1,\"input\":{\"property\":\"branch\"},\"extra\":true}",
            "json.invalid_request",
            None,
        ),
        (b"{\"schema_version\":1}", "json.invalid_request", None),
    ];

    for (stdin, code, request_id) in cases {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["get", "--input-output", "json"])
            .current_dir(&repo.main);
        let output = run_raw_json_command(command, stdin);
        assert!(
            !output.status.success(),
            "{}",
            String::from_utf8_lossy(stdin)
        );
        let value = assert_json_pure(&output);
        assert_eq!(value["error"]["code"], *code, "{value}");
        assert_eq!(value["request_id"].as_str(), *request_id, "{value}");
    }

    let mixed = json_command(
        &repo.main,
        &["get", "branch", "--input-output", "json"],
        Some(&serde_json::json!({
            "schema_version": 1,
            "request_id": "mixed-1",
            "input": {"property": "branch"}
        })),
    );
    assert!(!mixed.status.success());
    let mixed = assert_json_pure(&mixed);
    assert_eq!(mixed["error"]["code"], "json.invalid_request");
    assert!(mixed.get("request_id").is_none());
}

#[test]
#[allow(clippy::too_many_lines)]
fn json_version_one_rejection_is_characterized_across_every_command_family() {
    let repo = Repository::new();
    let cases: &[(&[&str], serde_json::Value, &str, bool, bool)] = &[
        (
            &["list", "--input-output", "json"],
            serde_json::json!({}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["get", "--input-output", "json"],
            serde_json::json!({"property": "branch"}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["switch", "--input-output", "json"],
            serde_json::json!({}),
            "json.invalid_request",
            false,
            false,
        ),
        (
            &["create", "--input-output", "json"],
            serde_json::json!({}),
            "json.invalid_request",
            false,
            false,
        ),
        (
            &["remove", "--input-output", "json"],
            serde_json::json!({}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["merge", "--input-output", "json"],
            serde_json::json!({}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["commit", "--input-output", "json"],
            serde_json::json!({"selection": "staged", "message": {"source": "provided", "value": "message"}}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["pr", "create", "--input-output", "json"],
            serde_json::json!({}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["trust", "status", "--input-output", "json"],
            serde_json::json!({}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
        (
            &["install", "--input-output", "json"],
            serde_json::json!({}),
            "json.unsupported_schema_version",
            true,
            false,
        ),
    ];

    for (args, input, code, preserves_id, process_success) in cases {
        let output = json_command(
            &repo.main,
            args,
            Some(&serde_json::json!({
                "schema_version": 2,
                "request_id": "unsupported-family",
                "input": input
            })),
        );
        assert_eq!(output.status.success(), *process_success, "{args:?}");
        let value = assert_json_pure(&output);
        assert_eq!(value["schema_version"], 1, "{args:?}");
        assert_eq!(
            value["request_id"].as_str().is_some(),
            *preserves_id,
            "{args:?}"
        );
        if *preserves_id {
            assert_eq!(value["request_id"], "unsupported-family", "{args:?}");
        }
        assert_eq!(value["status"], "error", "{args:?}");
        assert_eq!(value["error"]["code"], *code, "{args:?}: {value}");
        assert!(value["result"].is_null(), "{args:?}: {value}");
        assert_eq!(value["effects"], serde_json::json!([]));
        assert_eq!(value["diagnostics"], serde_json::json!([]));
        assert_eq!(value["next_steps"], serde_json::json!([]));
    }
}

#[test]
fn json_version_one_responses_are_exclusive_single_documents() {
    let repo = Repository::new();
    let success = json_command(&repo.main, &["list", "--output", "json"], None);
    assert!(success.status.success());
    let success = assert_json_pure(&success);
    assert_eq!(success["status"], "success");
    assert!(success["result"].is_object());
    assert!(success["error"].is_null());

    let failure = json_command(
        &repo.main,
        &["get", "not-a-property", "--output", "json"],
        None,
    );
    assert!(!failure.status.success());
    let failure = assert_json_pure(&failure);
    assert_eq!(failure["status"], "error");
    assert!(failure["result"].is_null());
    assert!(failure["error"].is_object());

    for response in [&success, &failure] {
        assert_eq!(response["schema_version"], 1);
        assert!(response["context"].is_object());
        assert!(response["effects"].is_array());
        assert!(response["diagnostics"].is_array());
        assert!(response["next_steps"].is_array());
    }
}

#[test]
fn include_effect_details_have_a_runtime_derived_schema_for_both_leaves() {
    for command in ["switch", "create"] {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args([command, "--help", "--output", "json"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let value = assert_json_pure(&output);
        let schemas = &value["result"]["effect_detail_schemas"];
        let include = &schemas["copy_included_files"];
        assert!(include.is_object(), "{command}: {schemas}");
        let properties = include["properties"].as_object().unwrap();
        for field in [
            "include_file",
            "copied",
            "cloned",
            "skipped",
            "absolute_path_warnings",
        ] {
            assert!(properties.contains_key(field), "{command}: {include}");
        }
        let reason = &include["$defs"]["SkipReason"];
        assert_eq!(
            reason["enum"],
            serde_json::json!([
                "clone_unsupported",
                "destination_exists",
                "contains_worktree"
            ]),
            "{command}: {include}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)] // The full stable catalogs stay visible in one compatibility assertion.
fn json_exact_leaf_help_advertises_complete_operation_contracts() {
    let help = |args: &[&str]| {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_json_pure(&output)["result"].clone()
    };

    let switch = help(&["switch", "--help", "--output", "json"]);
    assert_eq!(
        switch["error_codes"],
        serde_json::json!([
            "json.invalid_request",
            "json.unsupported_schema_version",
            "repository.invalid",
            "repository.primary_unavailable",
            "repository.root_unavailable",
            "switch.selection_required",
            "switch.invalid_branch",
            "switch.config_invalid",
            "switch.from_not_applicable",
            "switch.fetch_not_applicable",
            "switch.base_unavailable",
            "switch.destination_unavailable",
            "switch.destination_invalid",
            "switch.destination_collision",
            "switch.irrelevant_remote",
            "switch.unknown_remote",
            "switch.remote_selection_required",
            "switch.approval_required",
            "switch.plan_stale",
            "switch.creation_failed",
            "switch.parent_record_failed",
            "switch.include_failed",
            "switch.setup_failed",
            "switch.setup_incomplete",
            "trust.approval_required"
        ])
    );

    let create = help(&["create", "--help", "--output", "json"]);
    assert_eq!(
        create["error_codes"],
        serde_json::json!([
            "json.invalid_request",
            "json.unsupported_schema_version",
            "repository.invalid",
            "repository.primary_unavailable",
            "repository.root_unavailable",
            "create.branch_required",
            "create.invalid_branch",
            "create.branch_registered",
            "create.config_invalid",
            "create.from_not_applicable",
            "create.fetch_not_applicable",
            "create.base_unavailable",
            "create.destination_unavailable",
            "create.destination_invalid",
            "create.destination_collision",
            "create.irrelevant_remote",
            "create.unknown_remote",
            "create.remote_selection_required",
            "create.plan_stale",
            "create.creation_failed",
            "create.description_failed",
            "create.parent_record_failed",
            "create.include_failed",
            "create.setup_failed",
            "trust.approval_required"
        ])
    );

    let removal = help(&["remove", "--help", "--output", "json"]);
    assert!(removal["result_schema"].to_string().contains("removed"));
    assert!(removal["result_schema"].to_string().contains("targets"));

    for leaf in [
        "status",
        "reset",
        "commit-status",
        "commit-reset",
        "commit-approve",
        "merge-status",
        "merge-reset",
        "merge-approve",
    ] {
        let trust = help(&["trust", leaf, "--help", "--output", "json"]);
        assert!(
            trust["result_schema"]
                .to_string()
                .contains("generator_status"),
            "{leaf}"
        );
    }
    for leaf in ["pr-status", "pr-reset", "pr-approve"] {
        let trust = help(&["trust", leaf, "--help", "--output", "json"]);
        assert!(trust["result_schema"].is_null(), "{leaf}");
        assert!(
            trust["error_codes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|code| code == "trust.json_unsupported"),
            "{leaf}"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn json_version_one_exact_leaf_help_matches_the_compatibility_fixture() {
    let fixture: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(include_str!("fixtures/version1/help.json")).unwrap();
    let cases: &[(&str, &[&str])] = &[
        ("cli", &["--help", "--output", "json"]),
        ("list", &["list", "--help", "--output", "json"]),
        ("get", &["get", "--help", "--output", "json"]),
        ("switch", &["switch", "--help", "--output", "json"]),
        ("create", &["create", "--help", "--output", "json"]),
        ("remove", &["remove", "--help", "--output", "json"]),
        ("merge", &["merge", "--help", "--output", "json"]),
        ("commit", &["commit", "--help", "--output", "json"]),
        ("pr.create", &["pr", "create", "--help", "--output", "json"]),
        (
            "trust.status",
            &["trust", "status", "--help", "--output", "json"],
        ),
        (
            "trust.reset",
            &["trust", "reset", "--help", "--output", "json"],
        ),
        (
            "trust.commit_status",
            &["trust", "commit-status", "--help", "--output", "json"],
        ),
        (
            "trust.commit_reset",
            &["trust", "commit-reset", "--help", "--output", "json"],
        ),
        (
            "trust.commit_approve",
            &["trust", "commit-approve", "--help", "--output", "json"],
        ),
        (
            "trust.pr_status",
            &["trust", "pr-status", "--help", "--output", "json"],
        ),
        (
            "trust.pr_reset",
            &["trust", "pr-reset", "--help", "--output", "json"],
        ),
        (
            "trust.pr_approve",
            &["trust", "pr-approve", "--help", "--output", "json"],
        ),
        (
            "trust.merge_status",
            &["trust", "merge-status", "--help", "--output", "json"],
        ),
        (
            "trust.merge_reset",
            &["trust", "merge-reset", "--help", "--output", "json"],
        ),
        (
            "trust.merge_approve",
            &["trust", "merge-approve", "--help", "--output", "json"],
        ),
        ("install", &["install", "--help", "--output", "json"]),
    ];
    assert_eq!(fixture.len(), cases.len());

    for (name, args) in cases {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args(*args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}");
        let actual = assert_json_pure(&output);
        assert_eq!(&actual, fixture.get(*name).unwrap(), "{name}");
    }
}

#[test]
fn json_version_one_schema_help_matches_runtime_envelopes() {
    let repo = Repository::new();
    let help = json_command(&repo.main, &["get", "--help", "--output", "json"], None);
    assert!(help.status.success());
    let help = assert_json_pure(&help);
    let request_schema = &help["result"]["request_schema"];
    assert_eq!(request_schema["additionalProperties"], false);
    let request_properties = request_schema["properties"].as_object().unwrap();
    assert_eq!(
        request_properties
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["input", "request_id", "schema_version"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    );
    assert_eq!(
        request_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap())
            .collect::<std::collections::BTreeSet<_>>(),
        ["input", "schema_version"].into_iter().collect()
    );
    assert_eq!(
        request_schema["properties"]["schema_version"]["type"],
        "integer"
    );
    assert_eq!(
        request_schema["properties"]["schema_version"]["enum"],
        serde_json::json!([1])
    );
    let response_schema = &help["result"]["response_schema"];
    assert_eq!(
        response_schema["properties"]["schema_version"]["type"],
        "integer"
    );
    assert_eq!(
        response_schema["properties"]["schema_version"]["enum"],
        serde_json::json!([1])
    );
    assert_eq!(response_schema["properties"]["status"]["type"], "string");
    assert_eq!(
        response_schema["properties"]["status"]["enum"],
        serde_json::json!(["success", "error"])
    );

    let output = json_command(&repo.main, &["get", "branch", "--output", "json"], None);
    let response = assert_json_pure(&output);
    let response_properties = help["result"]["response_schema"]["properties"]
        .as_object()
        .unwrap();
    for key in response.as_object().unwrap().keys() {
        assert!(
            response_properties.contains_key(key),
            "missing schema for {key}"
        );
    }
}

#[test]
fn human_and_json_get_preserve_the_same_natural_values() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!(
            "worktrees:\n  root: {}\n",
            repo.temp.path().join("worktrees").display()
        ),
    )
    .unwrap();
    for (property, expected_type) in [
        ("branch", "string"),
        ("slug", "string"),
        ("port", "number"),
        ("worktree-path", "object"),
        ("primary-worktree-path", "object"),
        ("worktree-root", "object"),
    ] {
        let human = Command::cargo_bin("pando")
            .unwrap()
            .args(["get", property])
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path())
            .output()
            .unwrap();
        assert!(human.status.success());
        assert_eq!(human.stderr, b"");

        let json = json_command_with_env(
            &repo.main,
            &["get", property, "--output", "json"],
            None,
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        );
        assert!(json.status.success());
        let json = assert_json_pure(&json);
        let value = &json["result"]["value"];
        assert_eq!(
            match value {
                serde_json::Value::String(_) => "string",
                serde_json::Value::Number(_) => "number",
                serde_json::Value::Object(_) => "object",
                _ => "unexpected",
            },
            expected_type
        );
        match property {
            "branch" | "slug" => assert_eq!(
                value.as_str().unwrap().as_bytes(),
                &human.stdout[..human.stdout.len() - 1]
            ),
            "port" => assert_eq!(
                value.as_u64().unwrap().to_string().as_bytes(),
                &human.stdout[..human.stdout.len() - 1]
            ),
            "worktree-path" | "primary-worktree-path" | "worktree-root" => assert_eq!(
                value["value"].as_str().unwrap().as_bytes(),
                &human.stdout[..human.stdout.len() - 1]
            ),
            _ => unreachable!(),
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn json_version_one_byte_paths_effects_diagnostics_and_recovery_are_public() {
    let repo = Repository::new();
    let non_utf8_parent = repo
        .temp
        .path()
        .join(OsString::from_vec(b"protocol-\xff".to_vec()));
    fs::create_dir(&non_utf8_parent).unwrap();
    let path = non_utf8_parent.join("topic");
    let output = Command::new("git")
        .args(["worktree", "add", "-b", "protocol-byte-path"])
        .arg(&path)
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let list = json_command(&path, &["list", "--output", "json"], None);
    assert!(list.status.success());
    let list = assert_json_pure(&list);
    let record = list["result"]["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["branch"] == "protocol-byte-path")
        .unwrap();
    assert_eq!(record["path"]["encoding"], "base64");
    assert!(
        record["path"]["value"]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    );

    let create = json_command(
        &path,
        &["create", "protocol-byte-path", "--output", "json"],
        None,
    );
    assert!(!create.status.success());
    let create = assert_json_pure(&create);
    assert_eq!(create["error"]["code"], "create.branch_registered");
    assert_eq!(create["effects"], serde_json::json!([]));
    assert_eq!(
        create["next_steps"][0]["invocation"]["working_directory"]["encoding"],
        "base64"
    );
    assert_eq!(create["diagnostics"], serde_json::json!([]));

    fs::write(repo.main.join("README.md"), "main conflict\n").unwrap();
    git(&repo.main, ["add", "README.md"]);
    git(&repo.main, ["commit", "-m", "main conflict"]);
    fs::write(path.join("README.md"), "topic conflict\n").unwrap();
    git(&path, ["add", "README.md"]);
    git(&path, ["commit", "-m", "topic conflict"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"no_remove": true, "no_squash": true}
    });
    let merge = json_command(&path, &["merge", "--input-output", "json"], Some(&request));
    assert!(!merge.status.success());
    let merge = assert_json_pure(&merge);
    assert_eq!(merge["error"]["code"], "merge.rebase_conflict");
    assert_eq!(
        merge["next_steps"][0]["invocation"]["working_directory"]["encoding"],
        "base64"
    );
    assert_eq!(
        merge["next_steps"][0]["invocation"]["stdin"]["input"]["no_remove"],
        true
    );
    assert_eq!(
        merge["next_steps"][0]["invocation"]["stdin"]["input"]["no_squash"],
        true
    );
}

#[test]
fn json_list_and_switch_include_commit_times_in_stable_git_order() {
    let repo = Repository::new();
    fs::write(repo.main.join("main-timestamp.txt"), "main\n").unwrap();
    git(&repo.main, ["add", "main-timestamp.txt"]);
    commit_with_dates(
        &repo.main,
        "main timestamp",
        "2030-01-01T00:00:00+0000",
        "2024-01-02T03:04:05-0500",
    );
    fs::write(repo.linked.join("feature-timestamp.txt"), "feature\n").unwrap();
    git(&repo.linked, ["add", "feature-timestamp.txt"]);
    commit_with_dates(
        &repo.linked,
        "feature timestamp",
        "2031-01-01T00:00:00+0000",
        "2024-01-03T04:05:06+0930",
    );

    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        "worktrees:\n  default-sort: branch\n",
    )
    .unwrap();

    let list = Command::cargo_bin("pando")
        .unwrap()
        .args(["list", "--output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(list.status.success());
    let list = assert_json_pure(&list);
    let worktrees = list["result"]["worktrees"].as_array().unwrap();
    assert_eq!(worktrees[0]["branch"], "main");
    assert_eq!(worktrees[1]["branch"], "feature");
    assert_eq!(worktrees[0]["last_commit_at"], "2024-01-02T03:04:05-05:00");
    assert_eq!(worktrees[1]["last_commit_at"], "2024-01-03T04:05:06+09:30");

    let switch = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "--output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(!switch.status.success());
    let switch = assert_json_pure(&switch);
    let choices = switch["context"]["choices"].as_array().unwrap();
    assert_eq!(choices[0]["branch"], "main");
    assert_eq!(choices[1]["branch"], "feature");
    assert_eq!(choices[0]["last_commit_at"], "2024-01-02T03:04:05-05:00");
    assert_eq!(choices[1]["last_commit_at"], "2024-01-03T04:05:06+09:30");

    for command in ["list", "switch"] {
        let help = Command::cargo_bin("pando")
            .unwrap()
            .args([command, "--help", "--output", "json"])
            .current_dir(&repo.main)
            .output()
            .unwrap();
        assert!(help.status.success());
        let help = assert_json_pure(&help);
        assert!(
            serde_json::to_string(&help["result"])
                .unwrap()
                .contains("last_commit_at"),
            "{help}"
        );
    }
}

#[test]
fn json_switch_argv_and_request_modes_select_existing_destination() {
    let repo = Repository::new();
    let argv = json_command(&repo.main, &["switch", "feature", "--output", "json"], None);
    assert!(argv.status.success());
    let argv = assert_json_pure(&argv);
    let request = serde_json::json!({"schema_version":1,"request_id":"switch-1","input":{"branch":"feature"}});
    let io = json_command(
        &repo.main,
        &["switch", "--input-output", "json"],
        Some(&request),
    );
    assert!(io.status.success());
    let io = assert_json_pure(&io);
    assert_eq!(argv["result"]["destination"], io["result"]["destination"]);
    assert_eq!(io["request_id"], "switch-1");
}

#[test]
fn json_switch_without_branch_returns_structured_choices_without_prompting() {
    let repo = Repository::new();
    let output = json_command(&repo.main, &["switch", "--output", "json"], None);
    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "switch.selection_required");
    assert_eq!(value["context"]["choices"].as_array().unwrap().len(), 2);
}

#[test]
fn json_switch_new_branch_dry_run_is_nonmutating_and_execution_requires_approval() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();
    let before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);
    let preview = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "new-topic", "--dry-run", "--output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(preview.status.success());
    let value = assert_json_pure(&preview);
    assert_eq!(value["result"]["outcome"], "creation_plan");
    assert_eq!(value["result"]["approval_required"], true);
    assert_eq!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"]),
        before
    );
    assert!(!root.exists());
    let execute = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "new-topic", "--output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .output()
        .unwrap();
    assert!(!execute.status.success());
    assert_eq!(
        assert_json_pure(&execute)["error"]["code"],
        "switch.approval_required"
    );
}

#[test]
fn json_create_makes_a_new_branch_and_reports_both_effects() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let head = git_output(&repo.main, ["rev-parse", "HEAD"]);

    let preview = create_command(
        &repo,
        &xdg,
        &["create", "new-topic", "--dry-run", "--output", "json"],
    );
    assert!(preview.status.success());
    let value = assert_json_pure(&preview);
    assert_eq!(value["command"], "create");
    assert_eq!(value["result"]["outcome"], "creation_plan");
    assert_eq!(value["result"]["kind"], "new");
    assert_eq!(value["result"]["start_point"], head);
    assert_eq!(value["effects"][0]["action"], "create_branch");
    assert_eq!(value["effects"][0]["attempted"], false);
    assert!(!root.exists());

    let execute = create_command(&repo, &xdg, &["create", "new-topic", "--output", "json"]);
    assert!(execute.status.success());
    let value = assert_json_pure(&execute);
    assert_eq!(value["result"]["outcome"], "created");
    assert_eq!(value["result"]["start_point"], head);
    assert_eq!(value["effects"].as_array().unwrap().len(), 2);
    assert_eq!(value["effects"][0]["action"], "create_branch");
    assert_eq!(value["effects"][0]["completed"], true);
    assert_eq!(value["effects"][1]["action"], "create_worktree");
    assert!(root.join("new-topic/.git").exists());
    assert!(git_output(&repo.main, ["branch", "--list", "new-topic"]).contains("new-topic"));
}

#[test]
fn json_switch_and_create_report_post_create_approval_before_mutation() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let hook_output = repo.temp.path().join("hook-ran");
    fs::write(
        repo.main.join(".pando.yaml"),
        format!(
            "hooks:\n  post-create:\n    - name: First step\n      command: printf first > {}\n    - name: Second step\n      command: printf second >> {}\n",
            hook_output.display(),
            hook_output.display()
        ),
    )
    .unwrap();
    git(&repo.main, ["branch", "existing-topic"]);
    let before = git_output(&repo.main, ["worktree", "list", "--porcelain"]);

    for (command, branch) in [("switch", "existing-topic"), ("create", "new-topic")] {
        let output = create_command(&repo, &xdg, &[command, branch, "--output", "json"]);

        assert!(!output.status.success());
        let value = assert_json_pure(&output);
        assert_eq!(value["error"]["code"], "trust.approval_required");
        assert_eq!(value["context"]["approval"]["phase"], "post-create");
        assert_eq!(
            value["context"]["approval"]["commands"],
            serde_json::json!([
                {"name":"First step","command":format!("printf first > {}", hook_output.display())},
                {"name":"Second step","command":format!("printf second >> {}", hook_output.display())}
            ])
        );
        assert!(
            value["context"]["approval"]["repository"]
                .as_str()
                .is_some_and(|identity| identity.starts_with("hex:"))
        );
        assert!(
            value["context"]["approval"]["identity"]
                .as_str()
                .is_some_and(|identity| !identity.is_empty())
        );
        assert_eq!(value["next_steps"][0]["action"], "trust.approve_hooks");
        assert_eq!(
            value["next_steps"][0]["invocation"]["argv"],
            serde_json::json!(["pando", command, branch])
        );
        assert_eq!(value["next_steps"][0]["requires_human_approval"], true);
        assert_eq!(
            git_output(&repo.main, ["worktree", "list", "--porcelain"]),
            before
        );
        assert!(!root.join(branch).exists());
        assert!(!hook_output.exists());
        assert!(!xdg.path().join("pando/trust.json").exists());
        assert!(!repo.main.join(".git/pando-state").exists());
    }
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "new-topic"]),
        ""
    );
}

#[test]
fn post_create_approval_gates_an_explicit_fresh_base_fetch() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let advanced = advance_origin(&repo, &origin);
    assert_ne!(stale, advanced);
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with(&root, "  base: fresh\n");
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: printf ran > hook-ran\n",
    )
    .unwrap();

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/fetched", "--fetch", "--output", "json"],
    );

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "trust.approval_required");
    assert_eq!(git_output(&repo.main, ["rev-parse", "origin/main"]), stale);
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/fetched"]),
        ""
    );
    assert!(!root.join("topic/fetched").exists());
    assert!(!xdg.path().join("pando/trust.json").exists());
}

#[test]
fn explicit_start_fetch_times_only_git_after_approval_and_keeps_json_quiet() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let advanced = advance_origin(&repo, &origin);
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: printf setup-ran\\\\n\n",
    )
    .unwrap();
    let denied = create_command(
        &repo,
        &xdg,
        &[
            "create",
            "topic/denied",
            "--from",
            "origin/main",
            "--fetch",
            "--output",
            "json",
        ],
    );
    assert_eq!(denied.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&denied)["error"]["code"],
        "trust.approval_required"
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "origin/main"]), stale);
    assert!(!root.exists());

    let run_human = |branch, start, input| {
        let mut human = Command::cargo_bin("pando").unwrap();
        human
            .args(["create", branch, "--from", start, "--fetch"])
            .current_dir(&repo.main)
            .env("HOME", repo.temp.path())
            .env("XDG_CONFIG_HOME", xdg.path());
        run_pty_command(human, input)
    };
    let output = run_human("topic/human", "origin/main", b"y\r");
    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr);
    let approval = stderr
        .find("Trust and run these commands for this repository?")
        .unwrap();
    let timed = stderr.find("Fetched origin/main").expect(&stderr);
    let transcript = stderr.find("-> origin/main").expect(&stderr);
    assert!(approval < timed && timed < transcript, "{stderr}");
    assert_eq!(stderr.matches("Fetched origin/main").count(), 1, "{stderr}");
    assert_eq!(
        output.stdout,
        format!(
            "{}\n",
            root.canonicalize().unwrap().join("topic/human").display()
        )
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/human"]),
        advanced
    );

    let publisher = repo.temp.path().join("publisher");
    git(
        &publisher,
        ["commit", "--allow-empty", "-m", "publish again"],
    );
    git(&publisher, ["push", "origin", "main"]);
    let next = git_output(&publisher, ["rev-parse", "HEAD"]);
    let machine = create_command(
        &repo,
        &xdg,
        &[
            "create",
            "topic/machine",
            "--from",
            "refs/remotes/origin/main",
            "--fetch",
            "--output",
            "json",
        ],
    );
    let value = assert_json_pure(&machine);
    assert!(machine.status.success(), "{value}");
    assert_eq!(value["result"]["start_point"], next);
    assert_eq!(value["effects"][0]["action"], "fetch_base_ref");
    assert_eq!(value["effects"][0]["completed"], true);

    let failed = run_human("topic/failed", "origin/absent", b"");
    assert_eq!(failed.status.code(), Some(1), "{}", failed.stderr);
    assert_eq!(failed.stdout, "");
    let stderr = console::strip_ansi_codes(&failed.stderr);
    assert!(stderr.contains("Failed to fetch origin/absent"), "{stderr}");
    assert!(
        stderr.contains("couldn't find remote ref refs/heads/absent"),
        "{stderr}"
    );
    assert!(!root.join("topic/failed").exists());
}

#[test]
fn json_create_and_switch_capture_post_create_streams_in_order() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: shared\n      command: 'if read request; then test \"$request\" = human; fi; printf \"%020000d\" 0; pwd > hook-cwd; printf shared > setup-order'\n",
    )
    .unwrap();
    fs::write(repo.main.join(".gitignore"), "/.pando.local.yaml\n").unwrap();
    fs::write(
        repo.main.join(".pando.local.yaml"),
        "hooks:\n  post-create:\n    - name: local\n      command: 'printf \"%020001d\" 0 >&2; printf local >> setup-order'\n",
    )
    .unwrap();

    let mut approval = Command::cargo_bin("pando").unwrap();
    approval
        .args(["create", "approval-seed"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let approved = run_pty_command(approval, b"y\rhuman\n");
    assert!(approved.status.success(), "{}", approved.stderr);

    git(&repo.main, ["branch", "switch-topic"]);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"branch":"create-topic","dry_run":false}
    });
    let outputs = [
        json_create_request(&repo, &xdg, &request),
        create_command(&repo, &xdg, &["switch", "switch-topic", "--output", "json"]),
    ];

    for (output, branch) in outputs.into_iter().zip(["create-topic", "switch-topic"]) {
        assert!(output.status.success());
        assert_eq!(output.stderr, b"");
        assert!(output.stdout.ends_with(b"\n"));
        assert!(!output.stdout[..output.stdout.len() - 1].contains(&b'\n'));
        let value = assert_json_pure(&output);
        assert_eq!(value["status"], "success");
        assert_eq!(value["diagnostics"].as_array().unwrap().len(), 2);
        assert_eq!(value["diagnostics"][0]["source"], "hook");
        assert_eq!(value["diagnostics"][0]["stream"], "stdout");
        assert_eq!(value["diagnostics"][0]["original_size"], 20_000);
        assert_eq!(value["diagnostics"][0]["truncated"], true);
        assert_eq!(
            value["diagnostics"][0]["content"].as_str().unwrap().len(),
            16 * 1024
        );
        assert_eq!(value["diagnostics"][1]["stream"], "stderr");
        assert_eq!(value["diagnostics"][1]["original_size"], 20_001);
        assert_eq!(value["diagnostics"][1]["truncated"], true);
        assert_eq!(
            fs::read_to_string(root.join(branch).join("setup-order")).unwrap(),
            "sharedlocal"
        );
        assert_eq!(
            fs::read_to_string(root.join(branch).join("hook-cwd"))
                .unwrap()
                .trim(),
            fs::canonicalize(root.join(branch))
                .unwrap()
                .to_str()
                .unwrap()
        );
    }
}

#[test]
fn json_post_create_failure_and_interruption_preserve_recovery_contracts() {
    for (branch, command, outcome) in [
        (
            "failed-topic",
            "printf out; printf err >&2; exit 23",
            "Failed(23)",
        ),
        (
            "interrupted-topic",
            "printf before; kill -TERM $$",
            "Interrupted",
        ),
    ] {
        let repo = Repository::new();
        let root = repo.temp.path().join("topics");
        let xdg = config_home_with_root(&root);
        fs::write(
            repo.main.join(".pando.yaml"),
            format!("hooks:\n  post-create:\n    - command: '{command}'\n"),
        )
        .unwrap();

        let mut approval = Command::cargo_bin("pando").unwrap();
        approval
            .args(["create", "approval-seed"])
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        let approved = run_pty_command(approval, b"y\r");
        assert!(!approved.status.success());

        let request = serde_json::json!({
            "schema_version": 1,
            "input": {"branch":branch,"dry_run":false}
        });
        let output = json_create_request(&repo, &xdg, &request);

        assert!(!output.status.success());
        assert_eq!(output.stderr, b"");
        assert!(output.stdout.ends_with(b"\n"));
        assert!(!output.stdout[..output.stdout.len() - 1].contains(&b'\n'));
        let value = assert_json_pure(&output);
        assert_eq!(value["error"]["code"], "create.setup_failed");
        assert!(
            value["error"]["message"]
                .as_str()
                .unwrap()
                .contains(outcome)
        );
        assert_eq!(value["context"]["setup"], "incomplete");
        assert_eq!(value["effects"][0]["action"], "create_branch");
        assert_eq!(value["effects"][0]["completed"], true);
        assert_eq!(value["effects"][1]["action"], "create_worktree");
        assert_eq!(value["effects"][1]["completed"], true);
        assert_eq!(value["next_steps"][0]["action"], "create.recover_setup");
        assert_eq!(value["next_steps"][0]["mutation"], "setup");
        assert_eq!(value["diagnostics"][0]["source"], "hook");
        assert_eq!(value["diagnostics"][0]["stream"], "stdout");
        assert!(root.join(branch).join(".git").exists());
        assert!(repo.main.join(".git/pando-state/incomplete").exists());

        let switch_request = serde_json::json!({
            "schema_version": 1,
            "request_id": format!("recover-{branch}"),
            "input": {"branch": branch}
        });
        let switched = json_command_with_env(
            &repo.main,
            &["switch", "--input-output", "json"],
            Some(&switch_request),
            &[("XDG_CONFIG_HOME", xdg.path()), ("HOME", repo.temp.path())],
        );
        assert!(!switched.status.success());
        assert_eq!(switched.stderr, b"");
        let switched = assert_json_pure(&switched);
        assert_eq!(switched["status"], "error");
        assert!(switched["result"].is_null());
        assert_eq!(switched["error"]["code"], "switch.setup_incomplete");
        assert_eq!(switched["context"]["branch"], branch);
        assert_eq!(switched["context"]["setup"], "incomplete");
        assert!(switched["context"]["destination"].is_null());
        assert_eq!(switched["next_steps"][0]["action"], "switch.recover_setup");
        assert_eq!(switched["next_steps"][0]["mutation"], "setup");
        assert_eq!(switched["next_steps"][0]["requires_human_approval"], true);
        assert_eq!(
            switched["next_steps"][0]["invocation"]["argv"],
            serde_json::json!(["pando", "switch", branch])
        );
    }
}

#[test]
fn json_create_refuses_a_registered_branch_and_points_at_switch() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);

    let output = create_command(&repo, &xdg, &["create", "feature", "--output", "json"]);

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "create.branch_registered");
    assert_eq!(value["next_steps"][0]["action"], "switch");
    assert_eq!(value["effects"], serde_json::json!([]));
}

#[test]
fn json_create_classifies_local_remote_ambiguous_and_new_branches() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    git(&repo.main, ["branch", "local-only"]);
    git(&repo.main, ["remote", "add", "origin", "unused-origin"]);
    git(&repo.main, ["remote", "add", "upstream", "unused-upstream"]);
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
    );
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/ambiguous", "HEAD"],
    );
    git(
        &repo.main,
        ["update-ref", "refs/remotes/upstream/ambiguous", "HEAD"],
    );

    let local = create_command(
        &repo,
        &xdg,
        &["create", "local-only", "--dry-run", "--output", "json"],
    );
    assert!(local.status.success());
    let value = assert_json_pure(&local);
    assert_eq!(value["result"]["outcome"], "creation_plan");
    assert_eq!(value["result"]["remote"], serde_json::Value::Null);

    let remote = create_command(
        &repo,
        &xdg,
        &["create", "remote-only", "--dry-run", "--output", "json"],
    );
    assert!(remote.status.success());
    let value = assert_json_pure(&remote);
    assert_eq!(value["result"]["outcome"], "creation_plan");
    assert_eq!(value["result"]["remote"], "origin/remote-only");

    let new = create_command(
        &repo,
        &xdg,
        &["create", "brand-new", "--dry-run", "--output", "json"],
    );
    assert!(new.status.success());
    let value = assert_json_pure(&new);
    assert_eq!(value["result"]["kind"], "new");

    let ambiguous = create_command(
        &repo,
        &xdg,
        &["create", "ambiguous", "--dry-run", "--output", "json"],
    );
    assert!(!ambiguous.status.success());
    let value = assert_json_pure(&ambiguous);
    assert_eq!(value["error"]["code"], "create.remote_selection_required");
    assert_eq!(
        value["context"]["remotes"],
        serde_json::json!(["origin/ambiguous", "upstream/ambiguous"])
    );
    assert_eq!(value["next_steps"][0]["action"], "retry_with_remote");
    assert_eq!(
        value["next_steps"][0]["invocation"]["stdin"]["input"]["remote"],
        "origin/ambiguous"
    );
    assert_eq!(
        value["next_steps"][1]["invocation"]["stdin"]["input"]["remote"],
        "upstream/ambiguous"
    );
}

#[test]
fn json_create_request_mode_requires_a_branch() {
    let repo = Repository::new();
    let request = serde_json::json!({"schema_version":1,"request_id":"create-1","input":{}});
    let output = json_command(
        &repo.main,
        &["create", "--input-output", "json"],
        Some(&request),
    );

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["command"], "create");
    assert_eq!(value["request_id"], "create-1");
    assert_eq!(value["error"]["code"], "create.branch_required");
}

#[test]
fn json_create_request_sets_the_exact_branch_description() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let description = "Replace lifecycle guidance with\nnative Pando commands.";
    let request = serde_json::json!({
        "schema_version": 1,
        "request_id": "create-description-1",
        "input": {
            "branch": "topic/described",
            "description": description
        }
    });

    let output = json_create_request(&repo, &xdg, &request);

    assert!(output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["request_id"], "create-description-1");
    assert_eq!(value["result"]["outcome"], "created");
    assert_eq!(value["effects"][2]["action"], "set_branch_description");
    assert_eq!(value["effects"][2]["attempted"], true);
    assert_eq!(value["effects"][2]["completed"], true);
    assert_eq!(value["effects"][2]["details"]["description"], description);
    assert_eq!(
        branch_description(&repo.main, "topic/described").as_deref(),
        Some(description)
    );
}

#[test]
fn json_create_description_dry_run_reports_without_mutating() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {
            "branch": "topic/planned",
            "description": "Planned description",
            "dry_run": true
        }
    });

    let output = json_create_request(&repo, &xdg, &request);

    assert!(output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["outcome"], "creation_plan");
    assert_eq!(value["effects"][2]["action"], "set_branch_description");
    assert_eq!(value["effects"][2]["attempted"], false);
    assert_eq!(value["effects"][2]["completed"], false);
    assert!(!root.exists());
    assert_eq!(branch_description(&repo.main, "topic/planned"), None);
}

#[test]
fn json_create_description_overwrites_an_existing_local_branch_description() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "topic/existing"]);
    git(
        &repo.main,
        [
            "config",
            "branch.topic/existing.description",
            "Old description",
        ],
    );
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {
            "branch": "topic/existing",
            "description": "New description"
        }
    });

    let output = json_create_request(&repo, &xdg, &request);

    assert!(output.status.success());
    assert_eq!(
        branch_description(&repo.main, "topic/existing").as_deref(),
        Some("New description")
    );
}

#[test]
fn json_create_description_does_not_modify_a_registered_branch() {
    let repo = Repository::new();
    git(
        &repo.main,
        ["config", "branch.feature.description", "Keep this"],
    );
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {
            "branch": "feature",
            "description": "Do not write this"
        }
    });

    let output = json_create_request(&repo, &xdg, &request);

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "create.branch_registered");
    assert_eq!(value["effects"], serde_json::json!([]));
    assert_eq!(
        branch_description(&repo.main, "feature").as_deref(),
        Some("Keep this")
    );
}

/// Seeds `worktree` with ignored files, one of them outside the include file's selection.
fn seed_worktreeinclude(worktree: &Path) {
    fs::write(
        worktree.join(".gitignore"),
        ".env*\nconfig/local.yaml\nsecret.key\n/created/\n",
    )
    .unwrap();
    fs::write(
        worktree.join(".worktreeinclude"),
        ".env*\nconfig/local.yaml\nnot-ignored.txt\n",
    )
    .unwrap();
    fs::write(worktree.join(".env.local"), "TOKEN=abc\n").unwrap();
    fs::create_dir_all(worktree.join("config")).unwrap();
    fs::write(worktree.join("config/local.yaml"), "debug: true\n").unwrap();
    fs::write(worktree.join("secret.key"), "not selected\n").unwrap();
    fs::write(worktree.join("not-ignored.txt"), "untracked\n").unwrap();
}

#[test]
fn create_copies_ignored_files_selected_by_worktreeinclude() {
    let repo = Repository::new();
    seed_worktreeinclude(&repo.main);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(&repo, &xdg, &["create", "topic/included"]);
    let destination = root.join("topic/included");

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display()).as_bytes()
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("copied 2 files from .worktreeinclude"),
        "{stderr}"
    );
    assert_eq!(
        fs::read_to_string(destination.join(".env.local")).unwrap(),
        "TOKEN=abc\n"
    );
    assert_eq!(
        fs::read_to_string(destination.join("config/local.yaml")).unwrap(),
        "debug: true\n"
    );
    assert!(!destination.join("secret.key").exists());
    assert!(!destination.join("not-ignored.txt").exists());
}

#[test]
fn create_keeps_partially_ignored_directories_at_file_granularity() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "mixed/ignored.txt\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "mixed/\n").unwrap();
    fs::create_dir_all(repo.main.join("mixed")).unwrap();
    fs::write(repo.main.join("mixed/tracked.txt"), "tracked\n").unwrap();
    git(&repo.main, ["add", "mixed/tracked.txt"]);
    git(&repo.main, ["commit", "-m", "track mixed file"]);
    fs::write(repo.main.join("mixed/ignored.txt"), "ignored\n").unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/partial", "--output", "json"],
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["cloned"], serde_json::json!([]));
    assert_eq!(effect["details"]["skipped"], serde_json::json!([]));
    assert_eq!(effect["details"]["copied"], 1);
    assert_eq!(
        fs::read_to_string(root.join("topic/partial/mixed/ignored.txt")).unwrap(),
        "ignored\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("topic/partial/mixed/tracked.txt")).unwrap(),
        "tracked\n"
    );
}

#[test]
fn negative_include_pattern_is_not_reexpanded_by_directory_classification() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "cache/\n").unwrap();
    fs::write(
        repo.main.join(".worktreeinclude"),
        "cache/*\n!cache/excluded/\n",
    )
    .unwrap();
    fs::create_dir_all(repo.main.join("cache/included")).unwrap();
    fs::create_dir_all(repo.main.join("cache/excluded")).unwrap();
    fs::write(repo.main.join("cache/included/marker"), "include\n").unwrap();
    fs::write(repo.main.join("cache/excluded/marker"), "exclude\n").unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/negative-include", "--output", "json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    let selected_paths = effect["details"]["cloned"]
        .as_array()
        .unwrap()
        .iter()
        .chain(effect["details"]["skipped"].as_array().unwrap())
        .map(|item| {
            item.get("path")
                .unwrap_or(item)
                .get("value")
                .unwrap()
                .as_str()
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(selected_paths, ["cache/included"]);
    assert!(!root.join("topic/negative-include/cache/excluded").exists());
}

#[test]
fn many_selected_files_are_checked_without_expanding_git_argv() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "*.env\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "*.env\n").unwrap();
    let basename = "x".repeat(80);
    for index in 0..5_000 {
        fs::write(
            repo.main
                .join(format!("candidate-{index:05}-{basename}.env")),
            "selected\n",
        )
        .unwrap();
    }
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/many-included-files", "--output", "json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["copied"], 5_000);
}

#[test]
fn nonignored_selected_directories_are_not_copied_or_reported() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "ignored/\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "notignored/\n").unwrap();
    fs::create_dir_all(repo.main.join("notignored")).unwrap();
    fs::write(repo.main.join("notignored/marker"), "keep local only\n").unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/nonignored", "--output", "json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["copied"], 0);
    assert_eq!(effect["details"]["cloned"], serde_json::json!([]));
    assert_eq!(effect["details"]["skipped"], serde_json::json!([]));
    assert!(!root.join("topic/nonignored/notignored").exists());
}

#[test]
fn partial_ignored_directory_copies_only_ignored_files() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "cache/*\n!cache/unignored/\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "cache/\n").unwrap();
    fs::create_dir_all(repo.main.join("cache/unignored")).unwrap();
    fs::write(repo.main.join("cache/ignored.env"), "selected\n").unwrap();
    fs::write(repo.main.join("cache/unignored/marker"), "not ignored\n").unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/partial-ignored", "--output", "json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["copied"], 1);
    assert_eq!(effect["details"]["cloned"], serde_json::json!([]));
    assert_eq!(effect["details"]["skipped"], serde_json::json!([]));
    assert_eq!(
        fs::read_to_string(root.join("topic/partial-ignored/cache/ignored.env")).unwrap(),
        "selected\n"
    );
    assert!(!root.join("topic/partial-ignored/cache/unignored").exists());
}

#[test]
fn create_excludes_nested_repositories_inside_included_directories() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "vendor/other-repository/\n").unwrap();
    fs::write(
        repo.main.join(".worktreeinclude"),
        "vendor/other-repository/\n",
    )
    .unwrap();
    fs::create_dir_all(repo.main.join("vendor")).unwrap();
    fs::write(repo.main.join("vendor/keep.txt"), "tracked\n").unwrap();
    git(&repo.main, ["add", "vendor/keep.txt"]);
    git(&repo.main, ["commit", "-m", "track parent directory"]);
    let nested = repo.main.join("vendor/other-repository");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, ["init"]);
    git(&nested, ["config", "user.email", "test@example.com"]);
    git(&nested, ["config", "user.name", "Test"]);
    fs::write(nested.join("nested.txt"), "do not copy\n").unwrap();
    git(&nested, ["add", "nested.txt"]);
    git(&nested, ["commit", "-m", "nested repository"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/nested-repo", "--output", "json"],
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["copied"], 0);
    assert_eq!(effect["details"]["cloned"], serde_json::json!([]));
    assert_eq!(effect["details"]["skipped"], serde_json::json!([]));
    let destination = root.join("topic/nested-repo/vendor/other-repository");
    assert!(!destination.exists());
}

#[test]
fn wholly_ignored_selected_parent_does_not_clone_a_nested_repository() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "vendor/\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "vendor/\n").unwrap();
    let nested = repo.main.join("vendor/nested-repository");
    fs::create_dir_all(&nested).unwrap();
    git(&nested, ["init"]);
    git(&nested, ["config", "user.email", "test@example.com"]);
    git(&nested, ["config", "user.name", "Test"]);
    fs::write(nested.join("nested.txt"), "do not copy\n").unwrap();
    git(&nested, ["add", "nested.txt"]);
    git(&nested, ["commit", "-m", "nested repository"]);
    let selection = git_output(
        &repo.main,
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--directory",
            "--exclude-from",
            ".worktreeinclude",
        ],
    );
    assert!(selection.contains("vendor/"), "selection: {selection:?}");
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/nested-parent", "--output", "json"],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["copied"], 0);
    assert_eq!(effect["details"]["cloned"], serde_json::json!([]));
    assert_eq!(effect["details"]["skipped"], serde_json::json!([]));
    let copied_parent = root.join("topic/nested-parent/vendor");
    let copied_nested_repo = copied_parent.join("nested-repository");
    assert!(!copied_parent.exists());
    assert!(!copied_nested_repo.join(".git").exists());
    assert!(!copied_nested_repo.join("nested.txt").exists());
}

#[test]
fn included_destination_collision_is_preserved_in_human_and_json() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), "cache/\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "cache/\n").unwrap();
    fs::create_dir_all(repo.main.join("cache")).unwrap();
    fs::write(repo.main.join("cache/source"), "source cache\n").unwrap();
    let hooks = repo.main.join(".git/hooks");
    git(
        &repo.main,
        ["config", "core.hooksPath", hooks.to_str().unwrap()],
    );
    let hook = hooks.join("post-checkout");
    fs::write(
        &hook,
        "#!/bin/sh\nif [ \"$3\" = 1 ]; then mkdir -p cache; printf preexisting > cache/marker; fi\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let human = create_command(&repo, &xdg, &["create", "topic/collision-human"]);
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        root.join("topic/collision-human/cache/marker").exists(),
        "post-checkout did not seed the target: {stderr}"
    );
    assert!(stderr.contains("destination_exists"), "{stderr}");
    assert_eq!(
        fs::read_to_string(root.join("topic/collision-human/cache/marker")).unwrap(),
        "preexisting"
    );

    let machine = create_command(
        &repo,
        &xdg,
        &["create", "topic/collision-json", "--output", "json"],
    );
    assert!(machine.status.success());
    let value = assert_json_pure(&machine);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["skipped"][0]["path"]["value"], "cache");
    assert_eq!(
        effect["details"]["skipped"][0]["reason"],
        "destination_exists"
    );
    assert_eq!(
        fs::read_to_string(root.join("topic/collision-json/cache/marker")).unwrap(),
        "preexisting"
    );
}

#[test]
fn included_registered_worktree_is_skipped_in_human_and_json() {
    let repo = Repository::new();
    fs::write(repo.main.join(".gitignore"), ".claude/\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), ".claude/\n").unwrap();
    let nested = repo.main.join(".claude/worktrees/nested");
    add_worktree(&repo.main, &nested, "nested-source-worktree");
    fs::write(nested.join("marker"), "registered tree\n").unwrap();
    assert!(
        git_output(&repo.main, ["worktree", "list", "--porcelain"])
            .contains(nested.to_str().unwrap())
    );
    let listed = Command::cargo_bin("pando")
        .unwrap()
        .args(["list", "--output", "json"])
        .current_dir(&repo.main)
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains(nested.to_str().unwrap()),
        "{}",
        String::from_utf8_lossy(&listed.stdout)
    );
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let human = create_command(&repo, &xdg, &["create", "topic/nested-human"]);
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains("contains_worktree"), "{stderr}");
    assert_eq!(
        fs::read_to_string(nested.join("marker")).unwrap(),
        "registered tree\n"
    );
    assert!(
        !root
            .join("topic/nested-human/.claude/worktrees/nested")
            .exists()
    );

    let machine = create_command(
        &repo,
        &xdg,
        &["create", "topic/nested-json", "--output", "json"],
    );
    assert!(machine.status.success());
    let value = assert_json_pure(&machine);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    assert_eq!(effect["details"]["skipped"][0]["path"]["value"], ".claude");
    assert_eq!(
        effect["details"]["skipped"][0]["reason"],
        "contains_worktree"
    );
    assert_eq!(
        fs::read_to_string(nested.join("marker")).unwrap(),
        "registered tree\n"
    );
    assert!(
        !root
            .join("topic/nested-json/.claude/worktrees/nested")
            .exists()
    );
}

#[test]
fn absolute_path_markers_warn_after_clone_and_keep_cloned_content() {
    let repo = Repository::new();
    let supports_clone = volume_supports_clone(repo.temp.path());
    fs::write(repo.main.join(".gitignore"), "cache/\n").unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "cache/\n").unwrap();
    fs::create_dir_all(repo.main.join("cache")).unwrap();
    fs::write(repo.main.join("cache/pyvenv.cfg"), "home = /source\n").unwrap();
    fs::write(
        repo.main.join("cache/CMakeCache.txt"),
        "CMAKE_HOME_DIRECTORY=/source\n",
    )
    .unwrap();
    fs::write(repo.main.join("cache/payload"), "warm\n").unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let human = create_command(&repo, &xdg, &["create", "topic/path-warning-human"]);
    assert!(
        human.status.success(),
        "{}",
        String::from_utf8_lossy(&human.stderr)
    );
    assert_eq!(
        human.stdout,
        format!(
            "{}\n",
            root.join("topic/path-warning-human")
                .canonicalize()
                .unwrap()
                .display()
        )
        .as_bytes()
    );
    let human_stderr = String::from_utf8_lossy(&human.stderr);
    let machine = create_command(
        &repo,
        &xdg,
        &["create", "topic/path-warning-json", "--output", "json"],
    );
    assert!(machine.status.success());
    let value = assert_json_pure(&machine);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();

    if supports_clone {
        assert!(
            human_stderr.contains("may still reference the source worktree path"),
            "{human_stderr}; effect: {}",
            value["effects"]
                .as_array()
                .unwrap()
                .iter()
                .find(|effect| effect["action"] == "copy_included_files")
                .unwrap()
        );
        assert!(human_stderr.contains("cache"));
        assert_eq!(effect["details"]["cloned"][0]["value"], "cache");
        assert_eq!(
            effect["details"]["absolute_path_warnings"][0]["value"],
            "cache"
        );
        assert_eq!(
            fs::read_to_string(root.join("topic/path-warning-json/cache/payload")).unwrap(),
            "warm\n"
        );
    } else {
        assert!(human_stderr.contains("Skipped cloning cache"));
        assert_eq!(
            effect["details"]["skipped"][0]["reason"],
            "clone_unsupported"
        );
        assert!(!root.join("topic/path-warning-json/cache").exists());
    }
}

#[test]
fn create_copies_included_files_from_the_invoking_worktree() {
    let repo = Repository::new();
    seed_worktreeinclude(&repo.linked);
    fs::write(repo.linked.join(".env.local"), "FROM=linked\n").unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["create", "from-linked"])
        .current_dir(&repo.linked)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("from-linked/.env.local")).unwrap(),
        "FROM=linked\n"
    );
}

#[test]
fn create_skips_worktreeinclude_when_configuration_disables_it() {
    let repo = Repository::new();
    seed_worktreeinclude(&repo.main);
    fs::write(
        repo.main.join(".pando.yaml"),
        "worktrees:\n  include: false\n",
    )
    .unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let output = create_command(&repo, &xdg, &["create", "topic/excluded"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains(".worktreeinclude"), "{stderr}");
    assert!(root.join("topic/excluded/.git").exists());
    assert!(!root.join("topic/excluded/.env.local").exists());

    let json = create_command(
        &repo,
        &xdg,
        &["create", "topic/excluded-json", "--output", "json"],
    );
    assert!(json.status.success());
    let value = assert_json_pure(&json);
    assert!(
        value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|effect| effect["action"] != "copy_included_files"),
        "{value}"
    );
}

#[test]
fn json_create_reports_the_copy_included_files_effect() {
    let repo = Repository::new();
    seed_worktreeinclude(&repo.main);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let preview = create_command(
        &repo,
        &xdg,
        &["create", "topic/json", "--dry-run", "--output", "json"],
    );
    assert!(preview.status.success());
    let value = assert_json_pure(&preview);
    assert_eq!(value["effects"][2]["action"], "copy_included_files");
    assert_eq!(value["effects"][2]["attempted"], false);
    assert!(value["effects"][2]["details"]["copied"].is_null());
    assert!(value["effects"][2]["details"]["cloned"].is_null());
    assert!(value["effects"][2]["details"]["skipped"].is_null());
    assert!(!root.exists());

    let execute = create_command(&repo, &xdg, &["create", "topic/json", "--output", "json"]);
    assert!(execute.status.success());
    let value = assert_json_pure(&execute);
    assert_eq!(value["effects"][2]["action"], "copy_included_files");
    assert_eq!(value["effects"][2]["completed"], true);
    assert_eq!(value["effects"][2]["details"]["copied"], 2);
    assert_eq!(
        value["effects"][2]["details"]["cloned"],
        serde_json::json!([])
    );
    assert_eq!(
        value["effects"][2]["details"]["skipped"],
        serde_json::json!([])
    );
    assert!(root.join("topic/json/.env.local").exists());
    assert!(root.join("topic/json/config/local.yaml").exists());
}

#[cfg(target_os = "macos")]
fn volume_supports_clone(root: &Path) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    unsafe extern "C" {
        fn clonefile(src: *const i8, dst: *const i8, flags: u32) -> i32;
    }
    let source = root.join("clone-probe-source");
    let destination = root.join("clone-probe-destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("marker"), "probe").unwrap();
    let source_c = CString::new(source.as_os_str().as_bytes()).unwrap();
    let destination_c = CString::new(destination.as_os_str().as_bytes()).unwrap();
    // SAFETY: the probe paths are NUL-terminated and remain alive for the call.
    let supported = unsafe { clonefile(source_c.as_ptr(), destination_c.as_ptr(), 0) } == 0;
    let _ = fs::remove_dir_all(source);
    let _ = fs::remove_dir_all(destination);
    supported
}

#[cfg(target_os = "linux")]
fn volume_supports_clone(root: &Path) -> bool {
    use std::os::fd::AsRawFd;

    let source = root.join("clone-probe-source");
    let destination = root.join("clone-probe-destination");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("marker"), "probe").unwrap();
    fs::create_dir(&destination).unwrap();
    let input = fs::File::open(source.join("marker")).unwrap();
    let output = fs::File::create(destination.join("marker")).unwrap();
    // SAFETY: both descriptors are valid for the duration of the FICLONE ioctl.
    let supported =
        unsafe { libc::ioctl(output.as_raw_fd(), 0x4004_9409_u64, input.as_raw_fd()) } == 0;
    drop((input, output));
    fs::remove_dir_all(source).unwrap();
    fs::remove_dir_all(destination).unwrap();
    supported
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn volume_supports_clone(_root: &Path) -> bool {
    false
}

fn assert_no_clone_staging(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.map(|entry| entry.unwrap()) {
        let entry_path = entry.path();
        assert!(
            !entry
                .file_name()
                .to_string_lossy()
                .contains(".pando-clone-")
        );
        if entry.file_type().unwrap().is_dir() {
            assert_no_clone_staging(&entry_path);
        }
    }
}

#[test]
fn json_create_reports_wholly_ignored_directory_clone_or_skip() {
    let repo = Repository::new();
    let supports_clone = volume_supports_clone(repo.temp.path());
    seed_worktreeinclude(&repo.main);
    fs::write(
        repo.main.join(".gitignore"),
        ".env*\nconfig/local.yaml\nsecret.key\n/created/\npackages/\n",
    )
    .unwrap();
    fs::write(
        repo.main.join(".worktreeinclude"),
        ".env*\nconfig/local.yaml\npackages/\n",
    )
    .unwrap();
    let directory = repo.main.join("packages/a/node_modules");
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("marker"), "payload").unwrap();
    fs::set_permissions(directory.join("marker"), fs::Permissions::from_mode(0o751)).unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/directory", "--output", "json"],
    );
    assert!(
        output.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    let details = &value["effects"][2]["details"];
    if supports_clone {
        let source = directory.join("marker");
        let target = root.join("topic/directory/packages/a/node_modules/marker");
        assert_eq!(
            fs::read_to_string(&target)
                .unwrap_or_else(|error| panic!("missing clone: {error}; details={details}")),
            "payload"
        );
        let source_metadata = fs::metadata(&source).unwrap();
        let target_metadata = fs::metadata(&target).unwrap();
        assert_eq!(
            source_metadata.permissions().mode(),
            target_metadata.permissions().mode()
        );
        assert_eq!(
            source_metadata.modified().unwrap(),
            target_metadata.modified().unwrap()
        );
        assert!(
            details["cloned"]
                .as_array()
                .unwrap()
                .iter()
                .any(|path| path["value"] == "packages")
        );
    } else {
        assert!(
            !root
                .join("topic/directory/packages/a/node_modules")
                .exists()
        );
        assert_eq!(details["skipped"][0]["reason"], "clone_unsupported");
        assert!(
            details["skipped"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["path"]["value"] == "packages")
        );
    }
    assert!(details["cloned"].is_array());
    assert!(details["skipped"].is_array());
    assert_no_clone_staging(&root.join("topic/directory"));
}

#[test]
fn json_switch_reports_wholly_ignored_directory_clone_or_skip() {
    let repo = Repository::new();
    let supports_clone = volume_supports_clone(repo.temp.path());
    seed_worktreeinclude(&repo.main);
    fs::write(
        repo.main.join(".gitignore"),
        ".env*\nconfig/local.yaml\nsecret.key\n/created/\npackages/\n",
    )
    .unwrap();
    fs::write(repo.main.join(".worktreeinclude"), "packages/\n").unwrap();
    let source = repo.main.join("packages/a/node_modules");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("marker"), "payload").unwrap();
    git(&repo.main, ["branch", "topic/switch-clone"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["switch", "topic/switch-clone", "--output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = assert_json_pure(&output);
    let effect = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "copy_included_files")
        .unwrap();
    if supports_clone {
        assert_eq!(
            fs::read_to_string(root.join("topic/switch-clone/packages/a/node_modules/marker"))
                .unwrap(),
            "payload"
        );
        assert!(effect["details"]["cloned"].is_array());
    } else {
        assert!(!root.join("topic/switch-clone/packages").exists());
        assert_eq!(
            effect["details"]["skipped"][0]["reason"],
            "clone_unsupported"
        );
    }
}

#[test]
fn json_create_revalidates_the_planned_source_before_mutation() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "topic/race"]);
    fs::write(repo.main.join("advanced.txt"), "advanced\n").unwrap();
    git(&repo.main, ["add", "advanced.txt"]);
    git(&repo.main, ["commit", "-m", "advance source"]);
    let advanced = git_output(&repo.main, ["rev-parse", "HEAD"]);
    git(&repo.main, ["reset", "--hard", "HEAD~1"]);

    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let fake_bin = repo.temp.path().join("source-race-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\ncase \"$*\" in\n  *topic/race*commit*) \"$REAL_GIT\" update-ref refs/heads/topic/race \"$ADVANCED\" ;;\nesac\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("ADVANCED", advanced)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let request = serde_json::json!({
        "schema_version": 1,
        "input": { "branch": "topic/race" }
    });

    let output = run_json_command(command, Some(&request));

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "create.plan_stale");
    assert!(
        value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|effect| { effect["attempted"] == false && effect["completed"] == false })
    );
    assert!(!root.join("topic/race").exists());
}

#[test]
fn json_create_description_failure_reports_partial_creation_and_recovery() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let fake_bin = repo.temp.path().join("description-failure-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nif [ \"$1\" = config ] && [ \"$2\" = --local ] && [ \"$3\" = --replace-all ]; then echo 'description write failed' >&2; exit 71; fi\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {
            "branch": "topic/partial",
            "description": "Requested description"
        }
    });
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = run_json_command(command, Some(&request));

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "create.description_failed");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("description write failed")
    );
    assert_eq!(value["effects"][0]["completed"], true);
    assert_eq!(value["effects"][1]["completed"], true);
    assert_eq!(value["effects"][2]["action"], "set_branch_description");
    assert_eq!(value["effects"][2]["attempted"], true);
    assert_eq!(value["effects"][2]["completed"], false);
    assert_eq!(
        value["next_steps"][0]["action"],
        "git.set_branch_description"
    );
    assert_eq!(
        value["next_steps"][0]["invocation"]["argv"][4],
        "branch.topic/partial.description"
    );
    assert!(root.join("topic/partial/.git").exists());
    assert_eq!(branch_description(&repo.main, "topic/partial"), None);
}

#[test]
fn parent_write_failure_preserves_the_worktree_and_offers_recovery() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: touch hook-ran\n",
    )
    .unwrap();
    let mut approval = Command::cargo_bin("pando").unwrap();
    approval
        .args(["create", "approval-seed"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let approved = run_pty_command(approval, b"y\r");
    assert!(approved.status.success(), "{}", approved.stderr);

    let request = serde_json::json!({"schema_version": 1, "input": {
        "branch": "task/partial", "from": "main", "description": "first"
    }});
    let mut create = parent_write_failure_command(&repo, &xdg);
    create
        .args(["create", "--input-output", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_json_command(create, Some(&request));
    assert_eq!(output.status.code(), Some(1));
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "create.parent_record_failed");
    assert!(
        value["error"]["message"]
            .as_str()
            .unwrap()
            .contains("parent write failed")
    );
    assert_eq!(value["context"]["created"], true);
    assert_eq!(value["context"]["setup"], "incomplete");
    for effect in &value["effects"].as_array().unwrap()[..3] {
        assert_eq!(effect["completed"], true);
    }
    assert_eq!(value["effects"][3]["action"], "record_parent");
    assert_eq!(value["effects"][3]["attempted"], true);
    assert_eq!(value["effects"][3]["completed"], false);
    assert_eq!(value["next_steps"][0]["action"], "git.set_branch_parent");
    assert_eq!(value["next_steps"][1]["action"], "create.recover_setup");
    assert!(root.join("task/partial/.git").exists());
    assert!(!root.join("task/partial/hook-ran").exists());
    let tip = git_output(&repo.main, ["rev-parse", "main"]);
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.task/partial.pando-parent-tip"]
        ),
        tip
    );
    assert_eq!(
        branch_description(&repo.main, "task/partial").as_deref(),
        Some("first")
    );
    let action = &value["next_steps"][0]["invocation"];
    assert_eq!(
        action["working_directory"]["value"],
        repo.main.canonicalize().unwrap().to_str().unwrap()
    );
    let argv: Vec<&str> = action["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert!(
        Command::new(argv[0])
            .args(&argv[1..])
            .current_dir(&repo.main)
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.task/partial.pando-parent"]
        ),
        "main"
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.task/partial.pando-parent-tip"]
        ),
        tip
    );
    let incomplete = create_command(&repo, &xdg, &["switch", "task/partial", "--output", "json"]);
    assert_eq!(incomplete.status.code(), Some(1));
    assert_eq!(
        assert_json_pure(&incomplete)["error"]["code"],
        "switch.setup_incomplete"
    );
}

fn parent_write_failure_command(repo: &Repository, xdg: &TempDir) -> Command {
    let fake_bin = repo.temp.path().join("parent-failure-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        r#"#!/bin/sh
case "$1:$2:$3:$4" in
  config:--local:--replace-all:branch.*.pando-parent)
    echo 'parent write failed' >&2; exit 71 ;;
esac
exec "$REAL_GIT" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"));
    command
}

#[test]
fn switch_parent_write_failure_reports_recovery_on_stderr() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let mut command = parent_write_failure_command(&repo, &xdg);
    command.args(["switch", "task/switch", "--from", "main"]);
    let output = run_pty_command(command, b"y\r");
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(stderr.contains("switch.parent_record_failed"), "{stderr}");
    assert!(stderr.contains("parent write failed"), "{stderr}");
    assert!(
        stderr.contains("git config --local --replace-all"),
        "{stderr}"
    );
    assert!(
        stderr.contains("branch.task/switch.pando-parent-tip"),
        "{stderr}"
    );
    assert!(!stderr.contains("Recorded parent branch"));
    assert!(root.join("task/switch/.git").exists());
}

#[test]
fn json_remove_dry_run_has_effects_and_does_not_remove() {
    let repo = Repository::new();
    let request =
        serde_json::json!({"schema_version":1,"input":{"branches":["feature"],"dry_run":true}});
    let output = json_command(
        &repo.main,
        &["remove", "--input-output", "json"],
        Some(&request),
    );
    assert!(output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["outcome"], "dry_run");
    assert!(
        value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["attempted"] == false)
    );
    assert!(repo.linked.exists());
}

#[test]
fn json_remove_execution_removes_multiple_worktrees_and_retains_branches() {
    let repo = Repository::new();
    let second = repo.add_worktree("second topic", "second");
    let request = serde_json::json!({"schema_version":1,"request_id":"remove-1","input":{"branches":["feature","second"]}});
    let output = json_command(
        &repo.main,
        &["remove", "--input-output", "json"],
        Some(&request),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["request_id"], "remove-1");
    assert_eq!(value["result"]["outcome"], "removed");
    assert_eq!(value["result"]["targets"].as_array().unwrap().len(), 2);
    assert!(
        value["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["completed"] == true)
    );
    assert!(!repo.linked.exists());
    assert!(!second.exists());
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "feature"]),
        "feature"
    );
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "second"]),
        "second"
    );
}

#[test]
fn json_remove_reports_later_target_approval_before_any_mutation() {
    let repo = Repository::new();
    let second = repo.add_worktree("second topic", "second");
    let xdg = tempfile::tempdir().unwrap();
    let second_output = repo.temp.path().join("second-hook-ran");
    fs::write(
        second.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-remove:\n    - name: Second removal\n      command: printf second > {}\n",
            second_output.display()
        ),
    )
    .unwrap();
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"branches": ["feature", "second"]}
    });
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "--force", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_json_command(command, Some(&request));

    assert!(!output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "trust.approval_required");
    assert_eq!(value["context"]["branch"], "second");
    assert_eq!(value["context"]["approval"]["phase"], "pre-remove");
    assert_eq!(
        value["context"]["approval"]["commands"],
        serde_json::json!([{
            "name": "Second removal",
            "command": format!("printf second > {}", second_output.display())
        }])
    );
    assert!(
        value["context"]["approval"]["repository"]
            .as_str()
            .is_some_and(|identity| identity.starts_with("hex:"))
    );
    assert!(
        value["context"]["approval"]["identity"]
            .as_str()
            .is_some_and(|identity| !identity.is_empty())
    );
    assert_eq!(
        value["next_steps"][0]["invocation"]["argv"],
        serde_json::json!(["pando", "remove", "second"])
    );
    assert!(repo.linked.exists());
    assert!(second.exists());
    assert!(!second_output.exists());
    assert!(!xdg.path().join("pando/trust.json").exists());
    assert!(git_output(&repo.main, ["branch", "--list", "feature"]).contains("feature"));
    assert!(git_output(&repo.main, ["branch", "--list", "second"]).contains("second"));
}

#[test]
fn declining_later_remove_approval_preserves_every_target() {
    let repo = Repository::new();
    let second = repo.add_worktree("second topic", "second");
    let xdg = tempfile::tempdir().unwrap();
    let first_output = repo.temp.path().join("first-hook-ran");
    let second_output = repo.temp.path().join("second-hook-ran");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-remove:\n    - command: printf first > {}\n",
            first_output.display()
        ),
    )
    .unwrap();
    fs::write(
        second.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-remove:\n    - command: printf second > {}\n",
            second_output.display()
        ),
    )
    .unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "--force", "feature", "second"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\rn\r");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("approval declined"),
        "{}",
        output.stderr
    );
    assert!(repo.linked.exists());
    assert!(second.exists());
    assert!(!first_output.exists());
    assert!(!second_output.exists());
    assert!(git_output(&repo.main, ["branch", "--list", "feature"]).contains("feature"));
    assert!(git_output(&repo.main, ["branch", "--list", "second"]).contains("second"));
}

#[test]
fn approved_remove_hooks_run_in_target_order_and_retain_branches() {
    let repo = Repository::new();
    let second = repo.add_worktree("second topic", "second");
    let xdg = tempfile::tempdir().unwrap();
    let hook_order = repo.temp.path().join("hook-order");
    let hook = format!(
        "hooks:\n  pre-remove:\n    - command: printf %s \"$(basename \"$PWD\")\" >> {}\n",
        hook_order.display()
    );
    fs::write(repo.linked.join(".pando.yaml"), &hook).unwrap();
    fs::write(second.join(".pando.yaml"), hook).unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "--force", "feature", "second"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert_eq!(
        fs::read_to_string(hook_order).unwrap(),
        "feature worktreesecond topic"
    );
    assert!(!repo.linked.exists());
    assert!(!second.exists());
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "feature"]),
        "feature"
    );
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "second"]),
        "second"
    );
}

#[test]
fn json_remove_hook_failure_keeps_bounded_stream_diagnostics_and_retry() {
    let repo = Repository::new();
    let xdg = tempfile::tempdir().unwrap();
    let later = repo.temp.path().join("later-hook-ran");
    fs::write(
        repo.linked.join(".pando.yaml"),
        format!(
            "hooks:\n  pre-remove:\n    - name: Noisy failure\n      command: printf hook-out; printf %020000d 0; printf hook-err >&2; printf %020001d 0 >&2; exit 23\n    - name: Later removal\n      command: touch {}\n",
            later.display()
        ),
    )
    .unwrap();

    // Grant approval through the public human flow. Its failing hook preserves
    // the target, allowing the structured retry to exercise the same command.
    let mut approve = Command::cargo_bin("pando").unwrap();
    approve
        .args(["remove", "--force", "feature"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let approved = run_pty_command(approve, b"y\r");
    assert!(!approved.status.success());
    assert!(approved.stderr.contains("hook-out"), "{}", approved.stderr);
    assert!(approved.stderr.contains("hook-err"), "{}", approved.stderr);
    assert!(repo.linked.exists());
    assert!(!later.exists());

    let request = serde_json::json!({
        "schema_version": 1,
        "request_id": "remove-hook-failure",
        "input": {"branches": ["feature"]}
    });
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "--force", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_json_command(command, Some(&request));

    assert!(!output.status.success());
    assert_eq!(output.stderr, b"");
    let value = assert_json_pure(&output);
    assert_eq!(value["error"]["code"], "remove.hook_failed");
    assert_eq!(value["request_id"], "remove-hook-failure");
    assert_eq!(value["context"]["completed_targets"], serde_json::json!([]));
    assert_eq!(value["context"]["failed_targets"][0]["branch"], "feature");
    assert_eq!(value["context"]["pending_targets"], serde_json::json!([]));
    assert_eq!(
        value["context"]["failed_targets"][0]["branch_retained"],
        true
    );
    let diagnostics = value["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics[0]["source"], "hook");
    assert_eq!(diagnostics[0]["stream"], "stdout");
    assert_eq!(diagnostics[0]["original_size"], 20_008);
    assert_eq!(diagnostics[0]["truncated"], true);
    assert_eq!(diagnostics[0]["content"].as_str().unwrap().len(), 16 * 1024);
    assert_eq!(diagnostics[1]["source"], "hook");
    assert_eq!(diagnostics[1]["stream"], "stderr");
    assert_eq!(diagnostics[1]["original_size"], 20_009);
    assert_eq!(diagnostics[1]["truncated"], true);
    assert_eq!(diagnostics[1]["content"].as_str().unwrap().len(), 16 * 1024);
    assert_eq!(value["effects"][0]["action"], "pre_remove_hooks");
    assert_eq!(value["effects"][0]["attempted"], true);
    assert_eq!(value["effects"][0]["completed"], false);
    assert_eq!(value["effects"][1]["action"], "remove_worktree");
    assert_eq!(value["effects"][1]["attempted"], false);
    assert_eq!(value["effects"][1]["completed"], false);
    assert_eq!(value["next_steps"][0]["action"], "remove.retry");
    assert_eq!(
        value["next_steps"][0]["invocation"]["stdin"],
        serde_json::json!({
            "schema_version": 1,
            "input": {"branches": ["feature"], "dry_run": false}
        })
    );
    assert!(repo.linked.exists());
    assert!(!later.exists());
    assert!(git_output(&repo.main, ["branch", "--list", "feature"]).contains("feature"));
}

#[test]
fn json_forced_remove_requires_explicit_force_and_reports_retention() {
    let repo = Repository::new();
    fs::write(repo.linked.join("dirty.txt"), "dirty\n").unwrap();
    let request = serde_json::json!({"schema_version":1,"input":{"branches":["feature"]}});
    let output = json_command(
        &repo.main,
        &["remove", "--force", "--input-output", "json"],
        Some(&request),
    );
    assert!(output.status.success());
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["targets"][0]["branch_retained"], true);
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "feature"]),
        "feature"
    );
}

#[test]
fn json_remove_rejects_legacy_force_in_request() {
    let repo = Repository::new();
    let request =
        serde_json::json!({"schema_version":1,"input":{"branches":["feature"],"force":true}});
    let output = json_command(
        &repo.main,
        &["remove", "--input-output", "json"],
        Some(&request),
    );
    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "json.invalid_request"
    );
    assert!(repo.linked.exists());
}

#[test]
fn human_remove_dry_run_uses_preflight_without_mutation() {
    let repo = Repository::new();
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["remove", "feature", "--dry-run"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert!(String::from_utf8_lossy(&output.stderr).contains("branch retained"));
    assert!(repo.linked.exists());
}

#[test]
fn json_remove_rejects_dirty_target_without_force_and_request_mixing() {
    let repo = Repository::new();
    fs::write(repo.linked.join("dirty.txt"), "dirty\n").unwrap();
    let output = json_command(&repo.main, &["remove", "feature", "--output", "json"], None);
    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "remove.force_required"
    );
    let request =
        serde_json::json!({"schema_version":1,"input":{"branches":["feature"],"dry_run":true}});
    let mixed = json_command(
        &repo.main,
        &["remove", "feature", "--input-output", "json"],
        Some(&request),
    );
    assert!(!mixed.status.success());
    assert_eq!(
        assert_json_pure(&mixed)["error"]["code"],
        "json.invalid_request"
    );
}

#[test]
fn json_merge_dry_run_reports_policy_and_never_mutates_refs_or_worktrees() {
    let repo = Repository::new();
    fs::write(repo.linked.join("topic.txt"), "topic\n").unwrap();
    git(&repo.linked, ["add", "topic.txt"]);
    git(&repo.linked, ["commit", "-m", "topic"]);
    fs::write(
        repo.main.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    git(&repo.main, ["add", ".pando.yaml"]);
    git(&repo.main, ["commit", "-m", "configure target"]);
    let main_before = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let topic_before = git_output(&repo.linked, ["rev-parse", "HEAD"]);
    let common_dir = PathBuf::from(git_output(
        &repo.linked,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ));
    let journal_dir = common_dir.join("pando-state/lifecycle");
    assert!(!journal_dir.exists());
    let output = json_command(
        &repo.linked,
        &["merge", "--no-remove", "--dry-run", "--output", "json"],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["outcome"], "dry_run");
    assert_eq!(value["result"]["policy"]["no_remove"], true);
    assert!(value["context"]["repository_identity"].is_object());
    assert!(value["context"]["topic_worktree"].is_object());
    assert!(value["context"]["primary_worktree"].is_object());
    assert!(value["context"]["source_commit"].is_string());
    assert!(value["context"]["target_commit"].is_string());
    let effects = value["effects"].as_array().unwrap();
    assert_eq!(
        effects
            .iter()
            .map(|effect| effect["action"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "journal",
            "rebase",
            "squash",
            "pre_merge_hooks",
            "fast_forward_merge",
            "reparent_children",
            "pre_remove_hooks",
            "remove_worktree",
            "destination",
            "journal_cleanup",
        ]
    );
    assert!(
        effects
            .iter()
            .all(|effect| { effect["attempted"] == false && effect["completed"] == false })
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), main_before);
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert!(repo.linked.exists());
    assert!(!journal_dir.exists());

    let human = Command::cargo_bin("pando")
        .unwrap()
        .args(["merge", "--no-remove", "--dry-run"])
        .current_dir(&repo.linked)
        .output()
        .unwrap();
    assert!(human.status.success());
    assert_eq!(human.stdout, b"", "dry run emitted a destination");
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(stderr.contains("Would merge feature into main"), "{stderr}");
    assert_eq!(git_output(&repo.main, ["rev-parse", "HEAD"]), main_before);
    assert_eq!(
        git_output(&repo.linked, ["rev-parse", "HEAD"]),
        topic_before
    );
    assert!(repo.linked.exists());
    assert!(!journal_dir.exists());
}

/// Adds a local bare repository as `origin`, publishes `main`, and records
/// `origin/HEAD`, so remote-tracking refs are observable without a network.
fn add_local_origin(repo: &Repository) -> PathBuf {
    let origin = repo.temp.path().join("origin.git");
    let output = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(&origin)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(
        &repo.main,
        ["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo.main, ["push", "origin", "main"]);
    git(&repo.main, ["remote", "set-head", "origin", "-a"]);
    origin
}

/// Commits an unpublished change so `HEAD` and `origin/main` name different commits.
fn advance_local_head(repo: &Repository) -> String {
    fs::write(repo.main.join("local-only.txt"), "local\n").unwrap();
    git(&repo.main, ["add", "local-only.txt"]);
    git(&repo.main, ["commit", "-m", "local only"]);
    git_output(&repo.main, ["rev-parse", "HEAD"])
}

/// Publishes a commit through a second clone, leaving this clone's tracking ref stale.
fn advance_origin(repo: &Repository, origin: &Path) -> String {
    let publisher = repo.temp.path().join("publisher");
    let output = Command::new("git")
        .arg("clone")
        .arg(origin)
        .arg(&publisher)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    git(&publisher, ["config", "user.email", "test@example.com"]);
    git(&publisher, ["config", "user.name", "Test User"]);
    git(&publisher, ["config", "commit.gpgsign", "false"]);
    fs::write(publisher.join("published.txt"), "published\n").unwrap();
    git(&publisher, ["add", "published.txt"]);
    git(&publisher, ["commit", "-m", "published"]);
    git(&publisher, ["push", "origin", "main"]);
    git_output(&publisher, ["rev-parse", "HEAD"])
}

/// Points global configuration at `root` and appends extra `worktrees:` keys.
fn config_home_with(root: &Path, extra: &str) -> TempDir {
    let xdg = tempfile::tempdir().unwrap();
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n{extra}", root.display()),
    )
    .unwrap();
    xdg
}

fn write_ignored_local_config(repo: &Repository, contents: &str) {
    fs::write(repo.main.join(".gitignore"), "/.pando.local.yaml\n").unwrap();
    fs::write(repo.main.join(".pando.local.yaml"), contents).unwrap();
}

/// Returns the rail's closing beat: the message after its final closing bar.
///
/// The spinner redraws itself with cursor-movement escapes rather than newlines,
/// so the rail is read as one styled stream instead of physical lines.
fn closing_beat(stderr: &str) -> String {
    let stripped = console::strip_ansi_codes(stderr).into_owned();
    let trimmed = stripped.trim_end();
    let bar = trimmed
        .rfind('\u{2514}')
        .unwrap_or_else(|| panic!("the rail must close with a bar: {trimmed}"));
    trimmed[bar..]
        .trim_start_matches('\u{2514}')
        .trim()
        .to_owned()
}

#[test]
fn create_closes_the_rail_with_the_created_worktree_outro() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "topic/rail"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"");
    let destination = root.join("topic/rail");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.canonicalize().unwrap().display())
    );
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(
        !stderr.contains("Worktree destination printed."),
        "the rail must not restate the stdout plumbing: {stderr}"
    );
    let closing = closing_beat(&output.stderr);
    assert!(
        closing.starts_with("Created worktree ") && closing.ends_with('s'),
        "the outro reports the outcome and keeps its elapsed suffix: {closing:?}"
    );
    assert_eq!(
        stderr.matches("Created worktree").count(),
        1,
        "the timed run still owns exactly one terminal state: {stderr}"
    );
}

#[test]
fn switch_creation_closes_the_rail_like_create() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "topic/switched"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "topic/switched"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"");

    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(
        !stderr.contains("Worktree destination printed."),
        "{stderr}"
    );
    let closing = closing_beat(&output.stderr);
    assert!(
        closing.starts_with("Created worktree "),
        "switch ends its creation path exactly like create: {closing:?}"
    );
    assert_eq!(stderr.matches("Created worktree").count(), 1, "{stderr}");
}

#[test]
fn create_with_post_create_commands_keeps_creation_as_a_step() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - name: prepare\n      command: echo hook-marker\n",
    )
    .unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "hooked"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\r");

    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    let created = stderr.find("Created worktree").expect(&stderr);
    let hook = stderr.rfind("hook-marker").expect(&stderr);
    assert!(
        created < hook,
        "creation stays a mid-rail step before hook output: {stderr}"
    );
    assert_eq!(stderr.matches("Created worktree").count(), 1, "{stderr}");
    assert_eq!(
        closing_beat(&output.stderr),
        "Post-create setup complete",
        "the setup outro closes the sequence: {stderr}"
    );
    assert!(
        !stderr.contains("Worktree destination printed."),
        "{stderr}"
    );
}

#[test]
fn create_defaults_to_the_invoking_head() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let head = advance_local_head(&repo);
    let root = repo.temp.path().join("created");

    for extra in ["", "  base: head\n"] {
        let branch = format!("topic/head{}", extra.len());
        let xdg = config_home_with(&root, extra);
        let output = create_command(&repo, &xdg, &["create", &branch]);

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(git_output(&repo.main, ["rev-parse", &branch]), head);
    }
}

#[test]
fn create_from_local_branch_overrides_fresh_base() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let head = advance_local_head(&repo);
    assert_ne!(published, head);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/from", "--from", "main"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "topic/from"]), head);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "{}\n",
            root.canonicalize().unwrap().join("topic/from").display()
        )
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("main"));
}

#[test]
fn create_from_local_branch_records_parent_and_pinned_tip() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let parent = "stack/api.v2";
    let child = "task/one.v1";
    git(&repo.main, ["branch", parent]);
    let tip = git_output(&repo.main, ["rev-parse", parent]);
    advance_local_head(&repo);
    let from_args = ["create", child, "--from", parent, "--output", "json"];
    for dry_run in [true, false] {
        let output = if dry_run {
            create_command(&repo, &xdg, &[&from_args[..], &["--dry-run"]].concat())
        } else {
            create_command(&repo, &xdg, &from_args)
        };
        assert!(output.status.success(), "{output:?}");
        let value = assert_json_pure(&output);
        assert_eq!(value["result"]["from"], parent);
        assert_eq!(value["result"]["parent"], parent);
        assert_eq!(value["result"]["start_point"], tip);
        let effect = value["effects"].as_array().unwrap().last().unwrap();
        assert_eq!(effect["action"], "record_parent");
        assert_eq!(effect["attempted"], !dry_run);
        assert_eq!(effect["completed"], !dry_run);
        assert_eq!(
            effect["details"],
            serde_json::json!({"branch": child, "parent": parent, "tip": tip})
        );
        if dry_run {
            assert!(!root.join(child).exists());
            assert_no_branch_parent(&repo.main, child);
        }
    }
    assert_eq!(
        git_output(
            &repo.main,
            [
                "config",
                "--local",
                "--get",
                &format!("branch.{child}.pando-parent")
            ]
        ),
        parent
    );
    assert_eq!(
        git_output(
            &repo.main,
            [
                "config",
                "--local",
                "--get",
                &format!("branch.{child}.pando-parent-tip")
            ]
        ),
        tip
    );

    let renamed = "task/renamed.v2";
    git(&root.join(child), ["branch", "-m", renamed]);
    assert_no_branch_parent(&repo.main, child);
    assert_eq!(
        git_output(
            &repo.main,
            [
                "config",
                "--local",
                "--get",
                &format!("branch.{renamed}.pando-parent")
            ]
        ),
        parent
    );
    assert_eq!(
        git_output(
            &repo.main,
            [
                "config",
                "--local",
                "--get",
                &format!("branch.{renamed}.pando-parent-tip")
            ]
        ),
        tip
    );
    git(
        &repo.main,
        ["worktree", "remove", root.join(child).to_str().unwrap()],
    );
    git(&repo.main, ["branch", "-D", renamed]);
    assert_no_branch_parent(&repo.main, renamed);
}

fn assert_no_branch_parent(cwd: &Path, branch: &str) {
    for entry in ["pando-parent", "pando-parent-tip"] {
        let output = Command::new("git")
            .args([
                "config",
                "--local",
                "--get",
                &format!("branch.{branch}.{entry}"),
            ])
            .current_dir(cwd)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{branch}.{entry}: {output:?}"
        );
        assert_eq!(output.stdout, b"");
        assert_eq!(output.stderr, b"");
    }
}

#[test]
fn create_from_resolves_local_branches_before_tags_and_accepts_revisions() {
    let repo = Repository::new();
    let previous = git_output(&repo.main, ["rev-parse", "HEAD"]);
    git(&repo.main, ["tag", "--no-sign", "release"]);
    git(
        &repo.main,
        ["tag", "--no-sign", "-a", "build", "-m", "build"],
    );
    let head = advance_local_head(&repo);
    git(&repo.main, ["branch", "release"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    for (branch, from, expected) in [
        ("local", "release", &head),
        ("tag", "build", &previous),
        ("oid", previous.as_str(), &previous),
        ("head", "HEAD", &head),
        ("relative", "HEAD~1", &previous),
    ] {
        let output = create_command(&repo, &xdg, &["create", branch, "--from", from]);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{}\n", root.canonicalize().unwrap().join(branch).display())
        );
        assert!(
            stderr.contains(&format!("--from {from:?} at {expected}")),
            "expected {expected:?}, got {stderr:?}"
        );
        assert_eq!(&git_output(&repo.main, ["rev-parse", branch]), expected);
    }
}

#[test]
fn create_only_records_a_parent_for_an_explicit_local_branch() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let remote_tip = git_output(&repo.main, ["rev-parse", "refs/remotes/origin/main"]);
    git(&repo.main, ["tag", "--no-sign", "start-tag", &remote_tip]);
    let head = advance_local_head(&repo);
    git(&repo.main, ["branch", "origin/main", &head]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    for (child, from, expected) in [
        ("implicit", None, &head),
        ("tracking", Some("origin/main"), &remote_tip),
        ("start/tag", Some("start-tag"), &remote_tip),
        ("start/commit", Some(remote_tip.as_str()), &remote_tip),
        ("start/head", Some("HEAD"), &head),
    ] {
        let mut args = vec!["create", child, "--output", "json"];
        if let Some(from) = from {
            args.extend(["--from", from]);
        }
        let output = create_command(&repo, &xdg, &args);
        assert!(output.status.success(), "{output:?}");
        let value = assert_json_pure(&output);
        assert_eq!(value["result"]["start_point"], *expected);
        assert!(value["result"].get("parent").is_none());
        assert!(
            !value["effects"]
                .as_array()
                .unwrap()
                .iter()
                .any(|effect| effect["action"] == "record_parent")
        );
        assert_no_branch_parent(&repo.main, child);
    }
    let fresh = config_home_with(&root, "  base: fresh\n");
    let output = create_command(
        &repo,
        &fresh,
        &["create", "implicit-fresh", "--output", "json"],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        assert_json_pure(&output)["result"]["start_point"],
        remote_tip
    );
    assert_no_branch_parent(&repo.main, "implicit-fresh");

    let qualified_local = create_command(
        &repo,
        &xdg,
        &[
            "create",
            "qualified",
            "--from",
            "refs/heads/origin/main",
            "--output",
            "json",
        ],
    );
    assert!(qualified_local.status.success(), "{qualified_local:?}");
    let value = assert_json_pure(&qualified_local);
    assert_eq!(value["result"]["parent"], "origin/main");
    assert_eq!(value["result"]["start_point"], head);
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.qualified.pando-parent"]
        ),
        "origin/main"
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.qualified.pando-parent-tip"]
        ),
        head
    );
}

#[test]
fn orphaned_tracking_starts_are_unavailable_without_falling_back_to_local_parent() {
    let repo = Repository::new();
    let remote_tip = git_output(&repo.main, ["rev-parse", "HEAD"]);
    let local_tip = advance_local_head(&repo);
    git(
        &repo.main,
        [
            "update-ref",
            "refs/remotes/unconfigured/collision",
            &remote_tip,
        ],
    );
    git(&repo.main, ["branch", "unconfigured/collision", &local_tip]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let refs_before = git_output(&repo.main, ["show-ref"]);
    for command in ["create", "switch"] {
        for start in [
            "unconfigured/collision",
            "refs/remotes/unconfigured/collision",
        ] {
            for flags in [&[][..], &["--fetch"], &["--fetch", "--dry-run"]] {
                let args = [command, "child", "--from", start, "--output", "json"];
                let output = create_command(&repo, &xdg, &[&args[..], flags].concat());
                let value = assert_json_pure(&output);
                assert_eq!(output.status.code(), Some(1), "{value}");
                assert_eq!(
                    value["error"]["code"],
                    format!("{command}.base_unavailable"),
                    "{value}"
                );
                assert!(
                    value["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("configure the matching remote")
                );
                assert_eq!(value["effects"], serde_json::json!([]));
            }
        }
    }
    assert!(!root.exists());
    assert_eq!(git_output(&repo.main, ["show-ref"]), refs_before);
    assert_no_branch_parent(&repo.main, "child");

    let output = create_command(
        &repo,
        &xdg,
        &[
            "create",
            "child",
            "--from",
            "refs/heads/unconfigured/collision",
            "--output",
            "json",
        ],
    );
    assert!(output.status.success(), "{output:?}");
    let value = assert_json_pure(&output);
    assert_eq!(value["result"]["start_point"], local_tip);
    assert_eq!(value["result"]["parent"], "unconfigured/collision");
    assert_branch_parent(&repo, "child", "unconfigured/collision", &local_tip);
}

#[test]
fn create_from_local_branch_with_remote_prefix_announces_parent_on_stderr() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let parent = "origin/collision";
    git(&repo.main, ["tag", "--no-sign", parent]);
    let tip = advance_local_head(&repo);
    git(&repo.main, ["branch", parent]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let args = ["create", "child", "--from", parent];

    let output = create_command(
        &repo,
        &xdg,
        &[&args[..], &["--fetch", "--output", "json"]].concat(),
    );
    assert!(!output.status.success(), "{output:?}");
    let error = &assert_json_pure(&output)["error"];
    assert_eq!(error["code"], "create.fetch_not_applicable");
    assert!(error["message"].as_str().unwrap().contains("local branch"));
    assert!(!root.exists());

    let output = create_command(&repo, &xdg, &args);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("Recorded parent branch \"origin/collision\""),
        "{stderr}"
    );
    let destination = root.canonicalize().unwrap().join("child");
    assert_eq!(
        output.stdout,
        format!("{}\n", destination.display()).as_bytes()
    );
    assert_eq!(git_output(&destination, ["rev-parse", "HEAD"]), tip);
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.child.pando-parent"]
        ),
        parent
    );
    assert_eq!(
        git_output(
            &repo.main,
            ["config", "--local", "branch.child.pando-parent-tip"]
        ),
        tip
    );
}

#[test]
fn create_from_tag_with_remote_prefix_does_not_fetch_or_record_a_parent() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let tag = "origin/release";
    let tip = git_output(&repo.main, ["rev-parse", "HEAD"]);
    git(&repo.main, ["tag", "--no-sign", "-a", tag, "-m", "release"]);
    advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let args = ["create", "child", "--from", tag, "--output", "json"];

    let output = create_command(&repo, &xdg, &[&args[..], &["--fetch"]].concat());
    assert!(!output.status.success(), "{output:?}");
    let error = &assert_json_pure(&output)["error"];
    assert_eq!(error["code"], "create.fetch_not_applicable");
    assert!(error["message"].as_str().unwrap().contains("revision"));
    assert!(!root.exists());

    let output = create_command(&repo, &xdg, &args);
    assert!(output.status.success(), "{output:?}");
    let body = assert_json_pure(&output);
    assert_eq!(body["result"]["start_point"], tip);
    assert!(body["result"].get("parent").is_none());
    assert!(body["result"].get("base_ref").is_none());
    assert_eq!(git_output(&root.join("child"), ["rev-parse", "HEAD"]), tip);
    assert_no_branch_parent(&repo.main, "child");
}

#[test]
fn create_from_unfetched_configured_branch_can_fetch_it_explicitly() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    git(
        &repo.main,
        ["remote", "add", "mirror", origin.to_str().unwrap()],
    );
    let tip = git_output(&repo.main, ["rev-parse", "refs/remotes/origin/main"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let args = [
        "create",
        "child",
        "--from",
        "mirror/main",
        "--output",
        "json",
    ];

    let output = create_command(&repo, &xdg, &args);
    assert!(!output.status.success(), "{output:?}");
    let error = &assert_json_pure(&output)["error"];
    assert_eq!(error["code"], "create.base_unavailable");
    assert!(error["message"].as_str().unwrap().contains("--fetch"));
    assert!(!root.exists());

    let output = create_command(&repo, &xdg, &[&args[..], &["--fetch"]].concat());
    assert!(output.status.success(), "{output:?}");
    let body = assert_json_pure(&output);
    assert_eq!(body["result"]["base_ref"], "mirror/main");
    assert_eq!(body["result"]["start_point"], tip);
    assert_eq!(git_output(&root.join("child"), ["rev-parse", "HEAD"]), tip);
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "refs/remotes/mirror/main"]),
        tip
    );
    assert_no_branch_parent(&repo.main, "child");
}

#[test]
fn create_from_remote_fetch_is_exact_and_waits_for_hook_approval() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let url = origin.to_str().unwrap();
    git(&repo.main, ["remote", "add", "team/upstream", url]);
    // Git's porcelain refuses overlapping remote names, but both can be configured.
    git(&repo.main, ["config", "remote.team.url", url]);
    git(&repo.main, ["fetch", "team/upstream"]);
    git(
        &repo.main,
        [
            "config",
            "--add",
            "remote.team/upstream.fetch",
            "+refs/heads/main:refs/remotes/alias/main",
        ],
    );
    git(
        &repo.main,
        ["update-ref", "refs/remotes/alias/main", &stale],
    );
    let advanced = advance_origin(&repo, &origin);
    git(
        &repo.temp.path().join("publisher"),
        ["push", "origin", "HEAD:release"],
    );
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    fs::write(
        repo.main.join(".pando.yaml"),
        "hooks:\n  post-create:\n    - command: printf ran > hook-ran\n",
    )
    .unwrap();

    let args = [
        "create",
        "topic/exact",
        "--from",
        "team/upstream/main",
        "--fetch",
    ];
    let blocked = create_command(&repo, &xdg, &[&args[..], &["--output", "json"]].concat());
    let body = assert_json_pure(&blocked);
    assert!(!blocked.status.success());
    assert_eq!(body["error"]["code"], "trust.approval_required");
    assert_eq!(
        body["next_steps"][0]["invocation"]["argv"],
        serde_json::json!([
            "pando",
            "create",
            "topic/exact",
            "--from=team/upstream/main",
            "--fetch"
        ])
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "team/upstream/main"]),
        stale
    );
    assert!(!root.exists());
    assert!(!xdg.path().join("pando/trust.json").exists());

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(args)
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\r");
    assert!(output.status.success(), "{}", output.stderr);
    assert!(
        output
            .stderr
            .contains(&format!("--from \"team/upstream/main\" at {advanced}"))
    );
    let destination = root.canonicalize().unwrap().join("topic/exact");
    assert_eq!(output.stdout, format!("{}\n", destination.display()));
    assert_eq!(
        fs::read_to_string(destination.join("hook-ran")).unwrap(),
        "ran"
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/exact"]),
        advanced
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "team/upstream/main"]),
        advanced
    );
    for untouched in ["origin/main", "alias/main"] {
        assert_eq!(git_output(&repo.main, ["rev-parse", untouched]), stale);
    }
    assert_eq!(
        git_output(
            &repo.main,
            ["branch", "-r", "--list", "team/upstream/release"]
        ),
        ""
    );
}

#[test]
fn explicit_from_dry_runs_name_the_pinned_start_without_fetching() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    assert_ne!(advance_origin(&repo, &origin), stale);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    for leaf in ["create", "switch"] {
        let args = [
            leaf,
            "topic/preview",
            "--from",
            "origin/main",
            "--fetch",
            "--dry-run",
        ];
        let human = create_command(&repo, &xdg, &args);
        assert!(human.status.success());
        assert_eq!(human.stdout, b"");
        let stderr = String::from_utf8(human.stderr).unwrap();
        assert!(
            stderr.contains(&format!("--from \"origin/main\" at {stale}")),
            "{stderr}"
        );
        assert!(stderr.contains("Would fetch origin/main"), "{stderr}");

        let json = create_command(&repo, &xdg, &[&args[..], &["--output", "json"]].concat());
        assert!(json.status.success());
        let body = assert_json_pure(&json);
        assert_eq!(body["result"]["from"], "origin/main");
        assert_eq!(body["result"]["start_point"], stale);
        assert_eq!(body["result"]["base_ref"], "origin/main");
        assert_eq!(
            body["effects"][0],
            serde_json::json!({
                "action": "fetch_base_ref", "attempted": false, "completed": false,
                "details": {"ref": "origin/main"}
            })
        );
    }
    assert_eq!(git_output(&repo.main, ["rev-parse", "origin/main"]), stale);
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/preview"]),
        ""
    );
    assert!(!root.exists());
}

#[test]
fn explicit_from_refuses_existing_branches_and_inapplicable_fetches() {
    let repo = Repository::new();
    add_local_origin(&repo);
    git(&repo.main, ["branch", "local-only"]);
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
    );
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);

    for leaf in ["create", "switch"] {
        for branch in ["main", "local-only", "remote-only"] {
            let output = create_command(
                &repo,
                &xdg,
                &[leaf, branch, "--from", "HEAD", "--output", "json"],
            );
            assert!(!output.status.success());
            assert_eq!(
                assert_json_pure(&output)["error"]["code"],
                format!("{leaf}.from_not_applicable")
            );
        }
        for (from, args, code, guidance) in [
            (
                "main",
                &["--fetch"][..],
                "fetch_not_applicable",
                "never fetched",
            ),
            (
                "HEAD",
                &["--fetch"][..],
                "fetch_not_applicable",
                "never fetched",
            ),
            (
                "origin/never-fetched",
                &[][..],
                "base_unavailable",
                "--fetch",
            ),
            (
                "unknown-remote/branch",
                &[][..],
                "base_unavailable",
                "configured remote",
            ),
            (
                "invalid-revision",
                &[][..],
                "base_unavailable",
                "valid commit revision",
            ),
            (
                "origin/*",
                &["--fetch"][..],
                "base_unavailable",
                "name one branch",
            ),
        ] {
            let argv = [leaf, "topic/rejected", "--from", from, "--output", "json"];
            let output = create_command(&repo, &xdg, &[&argv[..], args].concat());
            assert!(!output.status.success(), "{argv:?}");
            let body = assert_json_pure(&output);
            assert_eq!(body["error"]["code"], format!("{leaf}.{code}"), "{body}");
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(guidance),
                "{body}"
            );
        }
    }
    let human = create_command(&repo, &xdg, &["switch", "--from", "HEAD"]);
    assert!(!human.status.success());
    assert_eq!(human.stdout, b"");
    assert!(String::from_utf8_lossy(&human.stderr).contains("--from requires a branch"));
    assert!(!root.exists());
}

#[test]
fn explicit_from_json_switch_requires_approval_but_create_does_not() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    assert_ne!(advance_local_head(&repo), published);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let request = serde_json::json!({"schema_version": 1, "input": {
        "branch": "topic/requested", "from": "origin/main"
    }});
    for (input, code) in [
        (
            serde_json::json!({"schema_version": 1, "input": {"from": "origin/main"}}),
            "switch.from_not_applicable",
        ),
        (request.clone(), "switch.approval_required"),
    ] {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["switch", "--input-output", "json"])
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        let output = run_raw_json_command(command, &serde_json::to_vec(&input).unwrap());
        assert!(!output.status.success());
        assert_eq!(assert_json_pure(&output)["error"]["code"], code);
        assert!(!root.exists());
    }

    let output = json_create_request(&repo, &xdg, &request);
    assert!(output.status.success());
    let body = assert_json_pure(&output);
    assert_eq!(body["result"]["from"], "origin/main");
    assert_eq!(body["result"]["base_ref"], "origin/main");
    assert_eq!(body["result"]["start_point"], published);
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/requested"]),
        published
    );

    let mixed = create_command(
        &repo,
        &xdg,
        &["create", "--input-output", "json", "--from", "HEAD"],
    );
    assert!(!mixed.status.success());
    assert_eq!(
        assert_json_pure(&mixed)["error"]["code"],
        "json.invalid_request"
    );
}

#[test]
fn explicit_from_switch_creates_after_confirmation() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let advanced = advance_origin(&repo, &origin);
    assert_ne!(stale, advanced);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args([
            "switch",
            "topic/confirmed",
            "--from",
            "origin/main",
            "--fetch",
        ])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!(
            "{}\n",
            root.canonicalize()
                .unwrap()
                .join("topic/confirmed")
                .display()
        )
    );
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(
        stderr.contains(&format!("--from \"origin/main\" at {advanced}")),
        "{stderr}"
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/confirmed"]),
        advanced
    );
}

#[test]
fn explicit_from_switch_refuses_a_source_moved_at_confirmation() {
    let repo = Repository::new();
    let prior = git_output(&repo.main, ["rev-parse", "HEAD"]);
    git(&repo.main, ["branch", "source"]);
    let next = advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "topic/stale", "--from", "source"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let PtySession {
        mut child,
        mut master_writer,
        mut master_reader,
    } = start_pty_command(
        command,
        Winsize {
            ws_row: 24,
            ws_col: 240,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    );
    let (prompt_sender, prompt_receiver) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        let mut prompt_sender = Some(prompt_sender);
        while let Ok(read @ 1..) = master_reader.read(&mut buffer) {
            bytes.extend_from_slice(&buffer[..read]);
            if bytes
                .windows(b"Create this branch and worktree?".len())
                .any(|window| window == b"Create this branch and worktree?")
            {
                if let Some(sender) = prompt_sender.take() {
                    let _ = sender.send(());
                }
            }
        }
        bytes
    });
    if prompt_receiver
        .recv_timeout(Duration::from_secs(10))
        .is_err()
    {
        let _ = child.kill();
        let output = finish_pty_command(child, reader);
        panic!("confirmation did not appear: {}", output.stderr);
    }
    git(
        &repo.main,
        ["update-ref", "refs/heads/source", &next, &prior],
    );
    master_writer.write_all(b"y\r").unwrap();
    drop(master_writer);
    let output = finish_pty_command(child, reader);

    assert!(!output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr);
    assert!(
        stderr.contains(&format!("--from \"source\" at {prior}")),
        "{stderr}"
    );
    assert!(
        stderr.contains("confirmed --from start point changed"),
        "{stderr}"
    );
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/stale"]),
        ""
    );
    assert!(!root.exists());
}

#[test]
fn explicit_from_create_revalidates_the_revision_after_planning() {
    let repo = Repository::new();
    git(&repo.main, ["tag", "--no-sign", "starting-point"]);
    let next = advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    let fake_bin = repo.temp.path().join("source-race-bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\ncase \"$*\" in\n  'rev-parse --verify --end-of-options starting-point^{commit}')\n    if [ -f \"$RESOLVED\" ]; then\n      \"$REAL_GIT\" update-ref refs/tags/starting-point \"$NEXT\" || exit\n    fi\n    : > \"$RESOLVED\"\n    ;;\nesac\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("RESOLVED", repo.temp.path().join("resolved"))
        .env("NEXT", &next);
    let output = run_raw_json_command(
        command,
        br#"{"schema_version":1,"input":{"branch":"topic/stale","from":"starting-point"}}"#,
    );
    assert!(!output.status.success());
    let body = assert_json_pure(&output);
    assert_eq!(body["error"]["code"], "create.plan_stale");
    assert_eq!(body["effects"][0]["attempted"], false);
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "starting-point"]),
        next
    );
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/stale"]),
        ""
    );
    assert!(!root.exists());
}

#[test]
fn explicit_from_completion_offers_local_and_remote_qualified_candidates() {
    let repo = Repository::new();
    add_local_origin(&repo);
    for leaf in ["create", "switch"] {
        let candidates = complete(&repo.main, &["pando", leaf, "topic/new", "--from", ""]);
        assert!(
            candidates.iter().any(|item| item == "main"),
            "{candidates:?}"
        );
        assert!(
            candidates.iter().any(|item| item == "origin/main"),
            "{candidates:?}"
        );
    }
}

#[test]
fn create_fresh_uses_the_configured_target_branch_tracking_ref() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let head = advance_local_head(&repo);
    assert_ne!(published, head);
    fs::write(
        repo.main.join(".pando.yaml"),
        "worktrees:\n  target-branch: main\n",
    )
    .unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/fresh"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/fresh"]),
        published
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!("from branch \"origin/main\" at {published}")),
        "{stderr}"
    );
}

#[test]
fn create_fresh_falls_back_to_origin_head() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/inferred"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/inferred"]),
        published
    );
}

#[test]
fn create_base_resolves_local_over_shared_over_global() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let head = advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");
    fs::write(repo.main.join(".pando.yaml"), "worktrees:\n  base: head\n").unwrap();

    let shared_wins = create_command(&repo, &xdg, &["create", "topic/shared"]);
    assert!(
        shared_wins.status.success(),
        "{}",
        String::from_utf8_lossy(&shared_wins.stderr)
    );
    assert_eq!(git_output(&repo.main, ["rev-parse", "topic/shared"]), head);

    write_ignored_local_config(&repo, "worktrees:\n  base: fresh\n");
    let local_wins = create_command(&repo, &xdg, &["create", "topic/local"]);
    assert!(
        local_wins.status.success(),
        "{}",
        String::from_utf8_lossy(&local_wins.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/local"]),
        published
    );
}

#[test]
fn create_rejects_an_unknown_base_value() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: stale\n");

    let output = create_command(&repo, &xdg, &["create", "topic/invalid"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("pando/config.yaml"), "{stderr}");
    assert!(stderr.contains("stale"), "{stderr}");
}

#[test]
fn create_fresh_without_a_resolvable_base_fails_with_guidance() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/unresolvable"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("worktrees.target-branch"), "{stderr}");
    assert!(stderr.contains("git remote set-head origin -a"), "{stderr}");
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/unresolvable"]),
        ""
    );
}

#[test]
fn create_fresh_with_an_unfetched_tracking_ref_fails_with_guidance() {
    let repo = Repository::new();
    add_local_origin(&repo);
    fs::write(
        repo.main.join(".pando.yaml"),
        "worktrees:\n  target-branch: release\n",
    )
    .unwrap();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/unfetched"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("origin/release"), "{stderr}");
    assert!(stderr.contains("--fetch"), "{stderr}");
}

#[test]
fn local_target_branch_overrides_the_shared_target_branch() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_local_head(&repo);
    fs::write(
        repo.main.join(".pando.yaml"),
        "worktrees:\n  target-branch: release\n",
    )
    .unwrap();
    write_ignored_local_config(&repo, "worktrees:\n  target-branch: main\n");
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/local-target"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/local-target"]),
        published
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!("from branch \"origin/main\" at {published}")),
        "{stderr}"
    );
}

#[test]
fn create_fresh_retains_the_dirty_source_warning() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");
    fs::write(repo.main.join("dirty.txt"), "dirty\n").unwrap();

    let output = create_command(&repo, &xdg, &["create", "topic/dirty"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("remain in the source worktree")
    );
}

#[test]
fn switch_confirmation_names_the_fresh_base() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["switch", "topic/confirmed"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path());
    let output = run_pty_command(command, b"y\r");

    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(
        stderr.contains(&format!("from branch \"origin/main\" at {published}")),
        "{stderr}"
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/confirmed"]),
        published
    );
}

#[test]
fn switch_from_local_branch_announces_parent_only_after_approval() {
    let repo = Repository::new();
    let root = repo.temp.path().join("topics");
    let xdg = config_home_with_root(&root);
    let branch = "child";
    let args = ["switch", branch, "--from", "main"];
    let preview = create_command(
        &repo,
        &xdg,
        &[&args[..], &["--dry-run", "--output", "json"]].concat(),
    );
    assert!(preview.status.success(), "{preview:?}");
    let value = assert_json_pure(&preview);
    assert_eq!(value["result"]["from"], "main");
    assert_eq!(value["result"]["parent"], "main");
    assert_eq!(value["result"]["approval_required"], true);
    assert_eq!(value["effects"][2]["attempted"], false);
    assert_eq!(value["effects"][2]["completed"], false);
    assert_no_branch_parent(&repo.main, branch);
    let human_preview = create_command(&repo, &xdg, &[&args[..], &["--dry-run"]].concat());
    assert!(human_preview.status.success());
    assert_eq!(human_preview.stdout, b"");
    assert!(
        String::from_utf8_lossy(&human_preview.stderr)
            .contains("Would record parent branch \"main\"")
    );

    for answer in [b"n\r", b"y\r"] {
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(args)
            .current_dir(&repo.main)
            .env("XDG_CONFIG_HOME", xdg.path())
            .env("HOME", repo.temp.path());
        let output = run_pty_command(command, answer);
        let stderr = console::strip_ansi_codes(&output.stderr);
        assert_eq!(output.status.success(), answer == b"y\r", "{stderr}");
        if answer == b"n\r" {
            assert!(stderr.contains("branch creation declined"));
            assert_eq!(output.stdout, "");
            assert!(!stderr.contains("Recorded parent branch"));
            assert_no_branch_parent(&repo.main, branch);
        } else {
            assert!(
                stderr.contains("Recorded parent branch \"main\""),
                "{stderr}"
            );
            assert!(
                stderr.contains("--into") && stderr.contains("--base"),
                "{stderr}"
            );
            assert_eq!(
                output.stdout.trim_end(),
                root.canonicalize().unwrap().join(branch).to_str().unwrap()
            );
            assert_eq!(
                git_output(
                    &repo.main,
                    ["config", "--local", "branch.child.pando-parent"]
                ),
                "main"
            );
            assert_eq!(
                git_output(
                    &repo.main,
                    ["config", "--local", "branch.child.pando-parent-tip"]
                ),
                git_output(&repo.main, ["rev-parse", "main"])
            );
        }
    }
}

#[test]
fn create_dry_run_reflects_the_configured_base() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/planned", "--dry-run"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!("from branch \"origin/main\" at {published}")),
        "{stderr}"
    );
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/planned"]),
        ""
    );
}

#[test]
fn fetch_refreshes_a_stale_base_ref_before_branching() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    let advanced = advance_origin(&repo, &origin);
    assert_ne!(stale, advanced);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    // Without the flag, fresh mode uses the tracking ref exactly as it stands.
    let offline = create_command(&repo, &xdg, &["create", "topic/offline"]);
    assert!(
        offline.status.success(),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/offline"]),
        stale
    );

    let fetched = create_command(&repo, &xdg, &["create", "topic/fetched", "--fetch"]);
    assert!(
        fetched.status.success(),
        "{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/fetched"]),
        advanced
    );
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "origin/main"]),
        advanced,
        "only the resolved base ref is refreshed"
    );
}

#[test]
fn fetch_is_rejected_when_it_would_do_nothing() {
    let repo = Repository::new();
    add_local_origin(&repo);
    git(&repo.main, ["branch", "topic/local"]);
    git(&repo.main, ["push", "origin", "main:published"]);
    git(&repo.main, ["fetch", "origin"]);
    let root = repo.temp.path().join("created");
    let fresh = config_home_with(&root, "  base: fresh\n");
    let head = config_home_with(&root, "  base: head\n");

    let head_mode = create_command(&repo, &head, &["create", "topic/new", "--fetch"]);
    assert!(!head_mode.status.success());
    assert!(
        String::from_utf8(head_mode.stderr)
            .unwrap()
            .contains("worktrees.base is 'head'")
    );

    for (branch, reason) in [
        ("topic/local", "already exists locally"),
        ("published", "already has a remote-tracking ref"),
        ("feature", "already has a registered worktree"),
    ] {
        let output = create_command(&repo, &fresh, &["create", branch, "--fetch"]);
        assert!(!output.status.success(), "{branch}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(reason), "{branch}: {stderr}");
        assert_eq!(output.stdout, b"", "{branch}");
    }
}

#[test]
fn create_dry_run_reports_the_fetch_as_unattempted() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_origin(&repo, &origin);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/planned", "--dry-run", "--fetch"],
    );

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("Would fetch origin/main"), "{stderr}");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "origin/main"]),
        stale,
        "a dry run must not refresh the tracking ref"
    );
}

#[test]
fn json_create_bases_a_new_branch_on_the_fresh_tracking_ref() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/json", "--output", "json"]);

    let value = assert_json_pure(&output);
    assert!(output.status.success());
    assert_eq!(value["result"]["outcome"], "created");
    assert_eq!(value["result"]["kind"], "new");
    assert_eq!(value["result"]["start_point"], published);
    assert_eq!(value["result"]["base_ref"], "origin/main");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/json"]),
        published
    );
}

#[test]
fn json_switch_dry_run_reports_the_fresh_base_and_an_unattempted_fetch() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let stale = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_origin(&repo, &origin);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(
        &repo,
        &xdg,
        &[
            "switch",
            "topic/json",
            "--dry-run",
            "--fetch",
            "--output",
            "json",
        ],
    );

    let value = assert_json_pure(&output);
    assert!(output.status.success());
    assert_eq!(value["result"]["outcome"], "creation_plan");
    assert_eq!(value["result"]["approval_required"], true);
    assert_eq!(value["result"]["start_point"], stale);
    assert_eq!(value["result"]["base_ref"], "origin/main");
    let fetch = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "fetch_base_ref")
        .expect("the plan names the fetch it would run");
    assert_eq!(fetch["attempted"], false);
    assert_eq!(fetch["completed"], false);
    assert_eq!(fetch["details"]["ref"], "origin/main");
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "origin/main"]),
        stale,
        "a dry run must not refresh the tracking ref"
    );
}

#[test]
fn json_reports_an_inapplicable_fetch_as_a_typed_error() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: head\n");

    let output = create_command(
        &repo,
        &xdg,
        &["create", "topic/json", "--fetch", "--output", "json"],
    );

    let value = assert_json_pure(&output);
    assert!(!output.status.success());
    assert_eq!(value["error"]["code"], "create.fetch_not_applicable");
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/json"]),
        ""
    );
}

#[test]
fn json_request_mode_create_accepts_the_fetch_option() {
    let repo = Repository::new();
    let origin = add_local_origin(&repo);
    let advanced = advance_origin(&repo, &origin);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["create", "--input-output", "json"])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let request = serde_json::json!({
        "schema_version": 1,
        "request_id": "create-fetch-1",
        "input": {"branch": "topic/requested", "fetch": true},
    });
    let mut stdin = child.stdin.take().unwrap();
    serde_json::to_writer(&mut stdin, &request).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();

    let value = assert_json_pure(&output);
    assert!(output.status.success());
    assert_eq!(value["request_id"], "create-fetch-1");
    assert_eq!(value["result"]["start_point"], advanced);
    assert_eq!(value["result"]["base_ref"], "origin/main");
    let fetch = value["effects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|effect| effect["action"] == "fetch_base_ref")
        .expect("the response reports the fetch it ran");
    assert_eq!(fetch["attempted"], true);
    assert_eq!(fetch["completed"], true);
    assert_eq!(
        git_output(&repo.main, ["rev-parse", "topic/requested"]),
        advanced
    );
}

#[test]
fn json_reports_an_unresolvable_fresh_base_as_a_typed_error() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["create", "topic/json", "--output", "json"]);

    let value = assert_json_pure(&output);
    assert!(!output.status.success());
    assert_eq!(value["error"]["code"], "create.base_unavailable");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("worktrees.target-branch"), "{message}");
    assert!(
        message.contains("git remote set-head origin -a"),
        "{message}"
    );
    assert_eq!(
        git_output(&repo.main, ["branch", "--list", "topic/json"]),
        ""
    );
}

#[test]
fn dry_run_previews_a_multi_remote_branch_without_prompting() {
    let repo = Repository::new();
    let root = repo.temp.path().join("created");
    let xdg = config_home_with_root(&root);
    for remote in ["alpha", "beta"] {
        let bare = repo.temp.path().join(format!("{remote}.git"));
        let output = Command::new("git")
            .args(["init", "--bare", "-b", "main"])
            .arg(&bare)
            .output()
            .unwrap();
        assert!(output.status.success());
        git(
            &repo.main,
            ["remote", "add", remote, bare.to_str().unwrap()],
        );
        git(&repo.main, ["push", remote, "main:shared"]);
    }
    git(&repo.main, ["fetch", "--all"]);

    // No PTY: resolving the remote choice here would fail the interactivity
    // preflight, and a preview has no reason to make that choice at all.
    let output = create_command(&repo, &xdg, &["switch", "shared", "--dry-run"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("Would create a worktree for shared")
    );
}

#[test]
fn switch_dry_run_names_the_fresh_base_on_the_human_rail() {
    let repo = Repository::new();
    add_local_origin(&repo);
    let published = git_output(&repo.main, ["rev-parse", "origin/main"]);
    advance_local_head(&repo);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    let output = create_command(&repo, &xdg, &["switch", "topic/preview", "--dry-run"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains(&format!("from branch \"origin/main\" at {published}")),
        "{stderr}"
    );
}

#[test]
fn json_rejects_a_fetch_for_a_branch_that_is_not_genuinely_new() {
    let repo = Repository::new();
    add_local_origin(&repo);
    git(&repo.main, ["branch", "topic/local"]);
    let root = repo.temp.path().join("created");
    let xdg = config_home_with(&root, "  base: fresh\n");

    for (branch, reason) in [
        ("topic/local", "already exists locally"),
        ("feature", "already has a registered worktree"),
    ] {
        let output = create_command(
            &repo,
            &xdg,
            &["create", branch, "--fetch", "--output", "json"],
        );
        let value = assert_json_pure(&output);
        assert!(!output.status.success(), "{branch}");
        assert_eq!(value["error"]["code"], "create.fetch_not_applicable");
        assert!(
            value["error"]["message"].as_str().unwrap().contains(reason),
            "{branch}: {value}"
        );
    }
}

#[test]
fn json_help_exposes_create_description_and_shared_base_inputs() {
    let repo = Repository::new();

    for command in ["switch", "create"] {
        let output = json_command(&repo.main, &[command, "--help", "--output", "json"], None);
        let value = assert_json_pure(&output);
        let schema = &value["result"]["request_schema"];
        let input_type = schema["properties"]["input"]["$ref"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        let properties = schema["$defs"][input_type]["properties"]
            .as_object()
            .unwrap();
        assert!(properties.contains_key("fetch"), "{command}: {schema}");
        assert!(properties.contains_key("branch"), "{command}: {schema}");
        assert!(properties.contains_key("dry_run"), "{command}: {schema}");
        assert_eq!(properties.contains_key("description"), command == "create");
        let errors = serde_json::to_string(&value["result"]["error_codes"]).unwrap();
        assert!(
            errors.contains(&format!("{command}.fetch_not_applicable")),
            "{command}: {errors}"
        );
        assert!(
            errors.contains(&format!("{command}.base_unavailable")),
            "{command}: {errors}"
        );
        let actions = serde_json::to_string(&value["result"]["actions"]).unwrap();
        let result_schema = &value["result"]["result_schema"];
        assert!(result_schema.is_object(), "{command}: {result_schema}");
        let serialized_schema = serde_json::to_string(result_schema).unwrap();
        for outcome in ["existing", "creation_plan", "created"] {
            assert!(
                serialized_schema.contains(outcome),
                "{command}: {serialized_schema}"
            );
        }
        assert_eq!(
            actions.contains("set_branch_description"),
            command == "create"
        );
        assert_eq!(
            errors.contains("create.description_failed"),
            command == "create"
        );
    }
}

#[test]
fn json_switch_rejects_the_create_only_description_field() {
    let repo = Repository::new();
    let request = serde_json::json!({
        "schema_version": 1,
        "input": {"branch": "feature", "description": "Not valid for switch"}
    });

    let output = json_command(
        &repo.main,
        &["switch", "--input-output", "json"],
        Some(&request),
    );

    assert!(!output.status.success());
    assert_eq!(
        assert_json_pure(&output)["error"]["code"],
        "json.invalid_request"
    );
}

#[test]
fn complete_env_emits_a_zsh_registration_script() {
    let mut command = Command::cargo_bin("pando").unwrap();
    let output = command.env("_PANDO_COMPLETE", "zsh").output().unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("#compdef pando"));
    assert!(stdout.contains("compdef _clap_dynamic_completer_pando pando"));
}

#[test]
fn complete_env_completes_subcommands() {
    let candidates = complete(&std::env::current_dir().unwrap(), &["pando", ""]);

    assert!(candidates.iter().any(|value| value == "switch"));
    assert!(candidates.iter().any(|value| value == "create"));
    assert!(candidates.iter().any(|value| value == "remove"));
}

#[test]
fn complete_env_completes_flags() {
    let candidates = complete(&std::env::current_dir().unwrap(), &["pando", "--out"]);

    assert!(candidates.iter().any(|value| value == "--output"));
}

#[test]
fn complete_env_completes_get_properties() {
    let candidates = complete(&std::env::current_dir().unwrap(), &["pando", "get", ""]);

    assert!(candidates.iter().any(|value| value == "branch"));
    assert!(candidates.iter().any(|value| value == "port"));
    assert!(candidates.iter().any(|value| value == "worktree-path"));
}

/// `COMPLETE` is generic enough to be set in a shell for unrelated reasons.
/// `clap_complete`'s default trigger variable name is exactly that, so the
/// binary is configured to listen on `_PANDO_COMPLETE` instead. A stray
/// `COMPLETE` in the environment must leave `pando list` behaving
/// normally rather than emitting a completion script on stdout, which the
/// installed zsh dispatcher would otherwise `cd` into for `switch`.
#[test]
fn stray_complete_env_var_does_not_trigger_completion() {
    let repo = Repository::new();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["list"])
        .current_dir(&repo.main)
        .env("COMPLETE", "bash")
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("complete") && !stdout.contains("compdef"),
        "a stray COMPLETE env var must not emit a completion script: {stdout}"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("Worktrees"));
}

/// Drives the `_PANDO_COMPLETE=zsh` protocol and returns candidate values
/// with any `:help` suffix stripped. The final entry of `words` is the word
/// being completed, matching how zsh passes `${words[@]}`.
fn complete_lines(dir: &Path, words: &[&str]) -> Vec<String> {
    let index = words.len() - 1;
    let mut command = Command::cargo_bin("pando").unwrap();
    let output = command
        .env("_PANDO_COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", index.to_string())
        .arg("--")
        .args(words)
        .current_dir(dir)
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "completion failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn complete(dir: &Path, words: &[&str]) -> Vec<String> {
    complete_lines(dir, words)
        .into_iter()
        .map(|line| {
            line.split_once(':')
                .map_or(line.clone(), |(value, _)| value.to_owned())
        })
        .collect()
}

#[test]
fn switch_completes_local_and_remote_branches() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "solo"]);
    // A remote-tracking ref without a matching local branch. Created directly
    // so the test needs no network and no second repository.
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
    );

    let candidates = complete(&repo.main, &["pando", "switch", ""]);

    assert!(candidates.iter().any(|value| value == "main"));
    assert!(candidates.iter().any(|value| value == "feature"));
    assert!(candidates.iter().any(|value| value == "solo"));
    // The candidate value is the short branch name, not `origin/remote-only`:
    // `smart::resolve_and_switch` probes `refs/remotes/origin/{branch}`, so a
    // remote-qualified value would never match and would instead create a new
    // local branch literally named `origin/remote-only`.
    assert!(candidates.iter().any(|value| value == "remote-only"));
    assert!(!candidates.iter().any(|value| value == "origin/remote-only"));
}

#[test]
fn switch_hides_remote_refs_that_shadow_a_local_branch() {
    let repo = Repository::new();
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/main", "HEAD"],
    );

    let candidates = complete(&repo.main, &["pando", "switch", ""]);

    assert!(candidates.iter().any(|value| value == "main"));
    assert!(
        !candidates.iter().any(|value| value == "origin/main"),
        "a remote ref shadowing a local branch is redundant: {candidates:?}"
    );
}

#[test]
fn switch_deduplicates_a_short_name_offered_by_multiple_remotes() {
    let repo = Repository::new();
    git(
        &repo.main,
        ["update-ref", "refs/remotes/origin/shared", "HEAD"],
    );
    git(
        &repo.main,
        ["update-ref", "refs/remotes/upstream/shared", "HEAD"],
    );

    let candidates = complete(&repo.main, &["pando", "switch", ""]);

    assert_eq!(
        candidates.iter().filter(|value| *value == "shared").count(),
        1,
        "a branch offered by two remotes must appear once: {candidates:?}"
    );
    let lines = complete_lines(&repo.main, &["pando", "switch", ""]);
    assert!(
        lines
            .iter()
            .any(|line| line == "shared:remote branch (origin, upstream)"),
        "the deduplicated candidate must retain every matching remote: {lines:?}"
    );
}

/// Proves the completed value actually resolves, not just that it looks
/// right: a repo whose only remote ref is `refs/remotes/origin/remote-only`
/// must let `pando create remote-only` track that remote branch, rather
/// than creating a literal `origin/remote-only` local branch with no upstream.
#[test]
fn create_resolves_the_completed_remote_branch_value_to_its_remote() {
    let repo = Repository::new();
    let remote = repo.temp.path().join("origin.git");
    git(
        repo.temp.path(),
        ["init", "--bare", remote.to_str().unwrap()],
    );
    git(
        &repo.main,
        ["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo.main, ["branch", "remote-only"]);
    git(&repo.main, ["push", "origin", "remote-only"]);
    git(&repo.main, ["branch", "-D", "remote-only"]);

    let candidates = complete(&repo.main, &["pando", "switch", ""]);
    let value = candidates
        .iter()
        .find(|value| value.as_str() != "main" && value.as_str() != "feature")
        .expect("the remote branch should be offered as a candidate");
    assert_eq!(value, "remote-only");

    let xdg = tempfile::tempdir().unwrap();
    let root = repo.temp.path().join("created");
    fs::create_dir_all(xdg.path().join("pando")).unwrap();
    fs::write(
        xdg.path().join("pando/config.yaml"),
        format!("worktrees:\n  root: {}\n", root.display()),
    )
    .unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["create", value])
        .current_dir(&repo.main)
        .env("XDG_CONFIG_HOME", xdg.path())
        .env("HOME", repo.temp.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let destination = root.join("remote-only");
    assert!(destination.exists());
    assert_eq!(
        git_output(&destination, ["rev-parse", "--abbrev-ref", "HEAD"]),
        "remote-only"
    );
    assert_eq!(
        git_output(
            &destination,
            [
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}"
            ]
        ),
        "origin/remote-only"
    );
}

#[test]
fn create_excludes_branches_that_already_have_a_worktree() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "solo"]);

    let candidates = complete(&repo.main, &["pando", "create", ""]);

    assert!(candidates.iter().any(|value| value == "solo"));
    assert!(
        !candidates.iter().any(|value| value == "feature"),
        "feature already has a worktree: {candidates:?}"
    );
    assert!(
        !candidates.iter().any(|value| value == "main"),
        "main is the primary worktree: {candidates:?}"
    );
}

#[test]
fn remove_offers_only_branches_with_a_topic_worktree() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "solo"]);

    let candidates = complete(&repo.main, &["pando", "remove", ""]);

    assert!(candidates.iter().any(|value| value == "feature"));
    assert!(
        !candidates.iter().any(|value| value == "solo"),
        "solo has no worktree to remove: {candidates:?}"
    );
    assert!(
        !candidates.iter().any(|value| value == "main"),
        "the primary worktree is not removable: {candidates:?}"
    );
}

#[test]
fn branch_completion_filters_by_prefix() {
    let repo = Repository::new();
    git(&repo.main, ["branch", "feat-a"]);
    git(&repo.main, ["branch", "other"]);

    let candidates = complete(&repo.main, &["pando", "switch", "feat"]);

    assert!(candidates.iter().any(|value| value == "feat-a"));
    assert!(!candidates.iter().any(|value| value == "other"));
}

#[test]
fn branch_completion_discovery_failure_is_silent_and_read_only() {
    let repo = Repository::new();
    let fake_bin = repo.temp.path().join("completion-bin");
    let call_log = repo.temp.path().join("completion-calls");
    fs::create_dir(&fake_bin).unwrap();
    let fake_git = fake_bin.join("git");
    fs::write(
        &fake_git,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CALL_LOG\"\ncase \"$*\" in\n  *refs/remotes*) exit 71 ;;\nesac\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .env("_PANDO_COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .env("PATH", &fake_bin)
        .env("REAL_GIT", find_executable("git"))
        .env("CALL_LOG", &call_log)
        .arg("--")
        .args(["pando", "create", ""])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.lines().any(|line| matches!(
            line.split_once(':').map_or(line, |(value, _)| value),
            "main" | "feature"
        )),
        "branch facts must be all-or-nothing after discovery fails: {stdout}"
    );
    assert_eq!(output.stderr, b"");
    let calls = fs::read_to_string(call_log).unwrap();
    for mutation in ["fetch", "worktree add", "config", "reset", "checkout"] {
        assert!(
            !calls.lines().any(|call| call.starts_with(mutation)),
            "completion invoked mutation {mutation:?}: {calls}"
        );
    }
}

#[test]
fn branch_completion_outside_a_repository_is_silent() {
    let outside = tempfile::tempdir().unwrap();

    let mut command = Command::cargo_bin("pando").unwrap();
    let output = command
        .env("_PANDO_COMPLETE", "zsh")
        .env("_CLAP_COMPLETE_INDEX", "2")
        .arg("--")
        .args(["pando", "switch", ""])
        .current_dir(outside.path())
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        output.stderr,
        b"",
        "a completion widget must never print diagnostics: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.lines().any(|line| line.contains("error")),
        "no error text may reach the completion line: {stdout}"
    );
}

fn run_clean(cwd: &Path, args: &[&str], input: &[u8]) -> PtyOutput {
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("clean")
        .args(args)
        .current_dir(cwd)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path());
    run_pty_command(command, input)
}

fn has_branch(dir: &Path, branch: &str) -> bool {
    Command::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success()
}

fn initialize_test_submodule(repo: &Repository, worktree: &Path) {
    let source = repo.temp.path().join("submodule-source");
    fs::create_dir(&source).unwrap();
    git(&source, ["init", "-b", "main"]);
    git(&source, ["config", "user.email", "test@example.com"]);
    git(&source, ["config", "user.name", "Test User"]);
    git(&source, ["config", "commit.gpgsign", "false"]);
    fs::write(source.join("payload"), "submodule contents\n").unwrap();
    git(&source, ["add", "."]);
    git(&source, ["commit", "-m", "initial"]);
    git(
        worktree,
        [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source.to_str().unwrap(),
            "nested",
        ],
    );
    git(worktree, ["commit", "-am", "add submodule"]);
}

#[test]
fn clean_removes_multiple_detached_worktrees_by_path() {
    let repo = Repository::new();
    let second = repo.add_worktree("other-detached", "other");
    git(&repo.linked, ["checkout", "--detach"]);
    git(&second, ["checkout", "--detach"]);

    let output = run_clean(&repo.main, &[], b"\x01\ry");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("Remove 2 worktrees"),
        "{}",
        output.stderr
    );
    assert!(!repo.linked.exists());
    assert!(!second.exists());
    assert!(has_branch(&repo.main, "feature"));
    assert!(has_branch(&repo.main, "other"));
}

#[cfg(target_os = "linux")]
#[test]
fn clean_detached_selection_preserves_non_utf8_path_bytes() {
    use std::os::unix::ffi::OsStringExt as _;
    let repo = Repository::new();
    let path = repo
        .temp
        .path()
        .join(std::ffi::OsString::from_vec(b"byte-detached-\xff".to_vec()));
    let created = Command::new("git")
        .args(["worktree", "add", "--detach"])
        .arg(&path)
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let output = run_clean(&repo.main, &[], b"byte-detached \ry");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(!path.exists());
    assert!(repo.linked.exists());
}

#[test]
fn clean_removes_current_detached_worktree_and_runs_hooks() {
    let repo = Repository::new();
    git(&repo.linked, ["checkout", "--detach"]);
    let marker = repo.temp.path().join("removed-hook");
    write_ignored_local_config(
        &repo,
        &format!(
            "hooks:\n  pre-remove:\n    - command: touch '{}'\n",
            marker.display()
        ),
    );

    let output = run_clean(&repo.linked, &[], b" \ryy");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    assert!(!repo.linked.exists());
    assert!(marker.exists());
}

#[test]
fn clean_detached_dry_run_preserves_worktree() {
    let repo = Repository::new();
    git(&repo.linked, ["checkout", "--detach"]);
    let output = run_clean(&repo.main, &["--dry-run"], b" \ry");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output
            .stderr
            .contains("Would remove worktree for (detached)")
    );
    assert!(repo.linked.exists());
}

#[test]
fn clean_locked_detached_worktree_cannot_be_selected() {
    let repo = Repository::new();
    git(&repo.linked, ["checkout", "--detach"]);
    git(
        &repo.main,
        ["worktree", "lock", repo.linked.to_str().unwrap()],
    );
    let output = run_clean(&repo.main, &[], b" \r");
    assert!(output.status.success(), "{}", output.stderr);
    assert!(output.stderr.contains("No worktrees were selected."));
    assert!(repo.linked.exists());
}

#[test]
fn clean_confirms_removing_initialized_submodules() {
    let repo = Repository::new();
    initialize_test_submodule(&repo, &repo.linked);
    let output = run_clean(&repo.main, &[], b" \ry");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(
        output.stderr.contains("deletes initialized submodules"),
        "{}",
        output.stderr
    );
    assert!(!repo.linked.exists());
    assert!(has_branch(&repo.main, "feature"));
}

#[test]
fn clean_declining_submodule_confirmation_preserves_contents() {
    let repo = Repository::new();
    initialize_test_submodule(&repo, &repo.linked);
    let output = run_clean(&repo.main, &[], b" \rn");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.contains("deletes initialized submodules"));
    assert!(repo.linked.join("nested/payload").exists());
}

#[test]
fn remove_interactive_confirms_force_required_worktrees() {
    for submodule in [false, true] {
        let repo = Repository::new();
        if submodule {
            initialize_test_submodule(&repo, &repo.linked);
        } else {
            fs::write(repo.linked.join("dirty"), "keep me").unwrap();
        }
        let mut command = Command::cargo_bin("pando").unwrap();
        command.args(["remove", "feature"]).current_dir(&repo.main);
        let output = run_pty_command(command, b"y");
        assert!(output.status.success(), "{}", output.stderr);
        assert_eq!(output.stdout, "");
        assert!(output.stderr.contains("Force-remove worktree"));
        assert!(!repo.linked.exists());
        assert!(has_branch(&repo.main, "feature"));
    }
}

#[test]
fn remove_interactive_decline_and_cancel_preserve_all_targets() {
    for input in [b"n".as_slice(), b"\x1b".as_slice(), b"\r".as_slice()] {
        let repo = Repository::new();
        let second = repo.add_worktree("second", "second");
        initialize_test_submodule(&repo, &second);
        let marker = repo.temp.path().join("hook-must-not-run");
        write_ignored_local_config(
            &repo,
            &format!(
                "hooks:\n  pre-remove:\n    - command: touch '{}'\n",
                marker.display()
            ),
        );
        let mut command = Command::cargo_bin("pando").unwrap();
        command
            .args(["remove", "feature", "second"])
            .current_dir(&repo.main);
        let output = run_pty_command(command, input);
        assert_eq!(
            output.status.success(),
            input != b"\x1b",
            "{}",
            output.stderr
        );
        assert_eq!(output.stdout, "");
        assert!(repo.linked.exists());
        assert!(second.join("nested/payload").exists());
        assert!(!marker.exists());
    }
}

#[test]
fn remove_interactive_force_flag_skips_confirmation() {
    let repo = Repository::new();
    initialize_test_submodule(&repo, &repo.linked);
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "--force", "feature"])
        .current_dir(&repo.main);
    let output = run_pty_command(command, b"");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(!output.stderr.contains("Force-remove worktree"));
    assert!(!repo.linked.exists());
}

#[test]
fn remove_interactive_dry_run_keeps_force_required_worktree() {
    let repo = Repository::new();
    initialize_test_submodule(&repo, &repo.linked);
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "--dry-run", "feature"])
        .current_dir(&repo.main);
    let output = run_pty_command(command, b"y");
    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(output.stderr.contains("Would remove worktree"));
    assert!(repo.linked.join("nested/payload").exists());
}

#[test]
fn remove_noninteractive_submodules_still_require_force() {
    let repo = Repository::new();
    initialize_test_submodule(&repo, &repo.linked);
    let request = serde_json::json!({"schema_version":1,"input":{"branches":["feature"]}});
    let output = json_command(
        &repo.main,
        &["remove", "--input-output", "json"],
        Some(&request),
    );
    assert!(!output.status.success());
    let response = assert_json_pure(&output);
    assert_eq!(response["error"]["code"], "remove.force_required");
    assert!(
        response["effects"]
            .as_array()
            .unwrap()
            .iter()
            .all(|effect| effect["attempted"] == false)
    );
    assert!(repo.linked.join("nested/payload").exists());
    for args in [
        vec!["remove", "feature"],
        vec!["remove", "feature", "--output", "json"],
    ] {
        let output = Command::cargo_bin("pando")
            .unwrap()
            .args(args)
            .current_dir(&repo.main)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(repo.linked.join("nested/payload").exists());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("--force")
                || String::from_utf8_lossy(&output.stdout).contains("remove.force_required")
        );
    }
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["remove", "--force", "feature"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert!(!repo.linked.exists());
}

#[test]
fn remove_uninitialized_submodules_do_not_require_confirmation() {
    let repo = Repository::new();
    initialize_test_submodule(&repo, &repo.linked);
    let second = repo.add_worktree("uninitialized", "uninitialized");
    git(&second, ["merge", "--ff-only", "feature"]);
    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["remove", "uninitialized"])
        .current_dir(&repo.main)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"");
    assert!(!second.exists());
    assert!(repo.linked.exists());
}

#[test]
fn clean_force_approval_does_not_apply_to_other_selected_worktrees() {
    let repo = Repository::new();
    let second = repo.add_worktree("second", "second");
    fs::write(repo.linked.join("dirty"), "approved to discard").unwrap();
    write_ignored_local_config(
        &repo,
        &format!(
            "hooks:\n  pre-remove:\n    - command: touch '{}'\n",
            second.join("became-dirty").display()
        ),
    );
    let output = run_clean(&repo.main, &[], b"\x01\ryy");
    assert!(!output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    assert!(!repo.linked.exists());
    assert!(second.join("became-dirty").exists());
    assert!(output.stderr.contains("failed"));
}

#[test]
fn clean_without_a_terminal_points_at_remove() {
    let repo = Repository::new();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .arg("clean")
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("requires an interactive terminal"),
        "{stderr}"
    );
    assert!(stderr.contains("pando remove"), "{stderr}");
    assert!(repo.linked.exists());
}

#[test]
fn clean_rejects_structured_output() {
    let repo = Repository::new();

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["clean", "--output", "json"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("only supports human output"), "{stdout}");
    assert!(repo.linked.exists());
}

#[test]
fn clean_lists_topic_worktrees_with_a_size_column_and_omits_the_primary() {
    let repo = Repository::new();

    let output = run_clean(&repo.main, &[], b"\x1b");

    assert!(!output.status.success());
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("Select worktrees to remove"), "{stderr}");
    assert!(stderr.contains("SIZE"), "{stderr}");
    assert!(stderr.contains("feature"), "{stderr}");
    assert!(stderr.contains("up to"), "{stderr}");
    assert!(!stderr.contains("main"), "{stderr}");
    assert!(stderr.contains("cleanup cancelled"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(repo.linked.exists());
}

#[test]
fn clean_fills_the_size_column_after_the_first_frame() {
    let repo = Repository::new();
    fs::write(repo.linked.join("payload"), vec![0u8; 512 * 1024]).unwrap();
    let mut command = Command::cargo_bin("pando").unwrap();
    command.arg("clean").current_dir(&repo.main);
    let PtySession {
        child,
        mut master_writer,
        mut master_reader,
    } = start_pty_command(
        command,
        Winsize {
            ws_row: 24,
            ws_col: 600,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    );
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = master_reader.read_to_end(&mut bytes);
        bytes
    });

    thread::sleep(Duration::from_millis(500));
    master_writer.write_all(b"\x1b").unwrap();
    master_writer.flush().unwrap();
    drop(master_writer);
    let output = finish_pty_command(child, reader);

    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("KiB") || stderr.contains("MiB"), "{stderr}");
}

#[test]
fn clean_applied_with_nothing_selected_removes_nothing() {
    let repo = Repository::new();

    let output = run_clean(&repo.main, &[], b"\r");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("No worktrees were selected."), "{stderr}");
    assert!(stderr.contains("Nothing removed."), "{stderr}");
    assert!(repo.linked.exists());
}

#[test]
fn clean_declined_at_the_confirmation_removes_nothing() {
    let repo = Repository::new();

    let output = run_clean(&repo.main, &[], b" \rn");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("Cleanup declined."), "{stderr}");
    assert!(repo.linked.exists());
}

#[test]
fn clean_removes_the_selected_worktree_and_reports_the_space_reclaimed() {
    let repo = Repository::new();

    let output = run_clean(&repo.main, &[], b" \ry");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(
        stderr.contains("Removed 1 worktree; branches retained."),
        "{stderr}"
    );
    assert!(stderr.contains("Reclaimed up to "), "{stderr}");
    assert!(!repo.linked.exists(), "{stderr}");
    assert!(has_branch(&repo.main, "feature"), "{stderr}");
}

#[test]
fn clean_selects_every_visible_worktree_with_ctrl_a() {
    let repo = Repository::new();
    let second = repo.add_worktree("second-clean", "second-clean");

    let output = run_clean(&repo.main, &[], b"\x01\ry");

    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(
        stderr.contains("Removed 2 worktrees; branches retained."),
        "{stderr}"
    );
    assert!(!repo.linked.exists(), "{stderr}");
    assert!(!second.exists(), "{stderr}");
    assert!(has_branch(&repo.main, "feature"), "{stderr}");
    assert!(has_branch(&repo.main, "second-clean"), "{stderr}");
}

#[test]
fn clean_confirmation_names_the_worktrees_whose_changes_are_discarded() {
    let repo = Repository::new();
    fs::write(repo.linked.join("dirty.txt"), "dirty\n").unwrap();

    let output = run_clean(&repo.main, &[], b" \ry");

    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(
        stderr.contains("Removing feature discards uncommitted changes."),
        "{stderr}"
    );
    assert!(!repo.linked.exists(), "{stderr}");
}

#[test]
fn clean_dry_run_previews_the_plan_without_removing_anything() {
    let repo = Repository::new();

    let output = run_clean(&repo.main, &["--dry-run"], b" \ry");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("Would reclaim up to "), "{stderr}");
    assert!(
        stderr.contains("Would remove worktree for feature"),
        "{stderr}"
    );
    assert!(repo.linked.exists(), "{stderr}");
}

#[test]
fn clean_removing_the_current_worktree_writes_the_primary_path_to_stdout() {
    let repo = Repository::new();

    let output = run_clean(&repo.linked, &[], b" \ry");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(
        output.stdout,
        format!("{}\n", repo.main.canonicalize().unwrap().display())
    );
    assert!(!repo.linked.exists(), "{}", output.stderr);
}

#[test]
fn clean_refuses_to_select_a_worktree_that_cannot_be_removed() {
    let repo = Repository::new();
    git(
        &repo.main,
        [
            "worktree",
            "lock",
            repo.linked.to_str().unwrap(),
            "--reason",
            "pinned",
        ],
    );

    let output = run_clean(&repo.main, &[], b" \r");

    assert!(output.status.success(), "{}", output.stderr);
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("locked: pinned"), "{stderr}");
    assert!(stderr.contains("No worktrees were selected."), "{stderr}");
    assert!(repo.linked.exists());
}

#[test]
fn clean_picker_fits_a_narrow_terminal() {
    let repo = Repository::new();
    repo.add_worktree(
        &format!("worktree-{}", "very-long-path-segment-".repeat(8)),
        "long-path-clean",
    );
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("clean")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1");

    let terminal_columns = 40;
    let output = run_pty_command_with_size(command, b"\x1b", 24, terminal_columns);

    assert!(!output.status.success());
    let frame_start = output
        .stderr
        .rfind("◆  Select")
        .expect("the frame should retain its header");
    let frame_end = output.stderr[frame_start..]
        .find("\x1b[?25h")
        .map_or(output.stderr.len(), |offset| frame_start + offset);
    let frame = &output.stderr[frame_start..frame_end];
    assert!(frame.contains("└"), "{frame}");
    assert!(
        frame.lines().all(|line| {
            unicode_width::UnicodeWidthStr::width(console::strip_ansi_codes(line).as_ref())
                <= usize::from(terminal_columns)
        }),
        "{frame}"
    );
}

#[test]
fn remove_reports_every_target_when_a_batch_stops_partway() {
    let repo = Repository::new();
    let holder = repo.temp.path().join("holder");
    fs::create_dir(&holder).unwrap();
    let second = holder.join("second-remove");
    add_worktree(&repo.main, &second, "second-remove");
    // Clearing the second worktree needs write access to a directory that
    // denies it, so Git fails after the first target is already gone.
    fs::set_permissions(&holder, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(holder.join("probe"), "probe").is_ok() {
        // A privileged run writes anyway, which is not what this asserts.
        fs::set_permissions(&holder, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let output = Command::cargo_bin("pando")
        .unwrap()
        .args(["remove", "feature", "second-remove"])
        .current_dir(&repo.main)
        .output()
        .unwrap();

    fs::set_permissions(&holder, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!output.status.success());
    let stderr = console::strip_ansi_codes(&String::from_utf8_lossy(&output.stderr)).into_owned();
    assert!(stderr.contains("feature: removed"), "{stderr}");
    assert!(stderr.contains("second-remove: failed"), "{stderr}");
    assert!(stderr.contains("Rerun pando remove"), "{stderr}");
    assert!(!repo.linked.exists(), "{stderr}");
}

#[test]
fn clean_ctrl_s_cycles_the_sort_through_size() {
    let repo = Repository::new();
    repo.add_worktree("second-sort", "second-sort");

    // Git order, branch A-Z, last commit newest-first, path A-Z, then size.
    let output = run_clean(&repo.main, &[], b"\x13\x13\x13\x13\x1b");

    assert!(!output.status.success());
    let stderr = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(stderr.contains("(Git order)"), "{stderr}");
    assert!(stderr.contains("(branch A-Z)"), "{stderr}");
    assert!(stderr.contains("(size largest-first)"), "{stderr}");
    assert!(stderr.contains("SIZE ↓"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

#[test]
fn clean_reuses_its_own_measurements_instead_of_walking_again() {
    let repo = Repository::new();

    let output = run_clean(&repo.main, &[], b" \ry");

    assert!(output.status.success(), "{}", output.stderr);
    let plain = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(!plain.contains("Measuring"), "{plain}");
    assert!(plain.contains("Removing feature (up to "), "{plain}");
    assert!(plain.contains("Removed feature (up to "), "{plain}");
    assert!(!repo.linked.exists(), "{plain}");
}

#[test]
fn remove_reports_progress_and_size_for_every_target() {
    let repo = Repository::new();
    let second = repo.add_worktree("second-progress", "second-progress");
    fs::write(second.join("payload"), vec![0u8; 512 * 1024]).unwrap();
    git(&second, ["add", "payload"]);
    git(&second, ["commit", "-m", "payload"]);
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .args(["remove", "feature", "second-progress"])
        .current_dir(&repo.main);

    let output = run_pty_command(command, b"");

    assert!(output.status.success(), "{}", output.stderr);
    assert_eq!(output.stdout, "");
    let plain = console::strip_ansi_codes(&output.stderr).into_owned();
    assert!(plain.contains("Measuring 2 worktrees"), "{plain}");
    assert!(plain.contains("Removing feature (up to "), "{plain}");
    assert!(
        plain.contains("Removing second-progress (up to 5"),
        "{plain}"
    );
    assert!(
        plain.contains("Removed 2 worktrees; branches retained. Reclaimed up to "),
        "{plain}"
    );
    assert!(!repo.linked.exists(), "{plain}");
    assert!(!second.exists(), "{plain}");
}

#[test]
fn clean_puts_the_cursor_on_the_rail_and_state_in_one_column() {
    let repo = Repository::new();
    repo.add_worktree("second-cursor", "second-cursor");
    let mut command = Command::cargo_bin("pando").unwrap();
    command
        .arg("clean")
        .current_dir(&repo.main)
        .env("NO_COLOR", "1");

    // Check the first worktree, move the cursor to the second, then cancel.
    let output = run_pty_command(command, b" \x1b[B\x1b");

    assert!(!output.status.success());
    let frame_start = output
        .stderr
        .rfind("◆  Select")
        .expect("the frame should retain its header");
    let frame_end = output.stderr[frame_start..]
        .find("\x1b[?25h")
        .map_or(output.stderr.len(), |offset| frame_start + offset);
    let frame = &output.stderr[frame_start..frame_end];
    // One glyph carries checked state; the cursor rides the rail, so both stay
    // legible with color disabled.
    assert!(
        frame.lines().any(|line| line.starts_with("│  ◼")),
        "{frame}"
    );
    assert!(
        frame.lines().any(|line| line.starts_with("❯  ◻")),
        "{frame}"
    );
    assert!(!frame.contains('●'), "{frame}");
    assert!(!frame.contains('○'), "{frame}");
}
