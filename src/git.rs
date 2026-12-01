use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, IsTerminal, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset};
use fs2::FileExt;
use sha2::{Digest, Sha256};

use crate::{Condition, Worktree, WorktreeKind, debug, hash};

/// Private execution kernel for the installed Git executable.
///
/// Callers choose only the stream policy needed by the repository operation;
/// executable selection, working directory, terminal routing, and optional
/// editor suppression stay local to this module.
struct GitProcess {
    command: Command,
    diagnostic_label: String,
}

struct PipedContexts {
    start: &'static str,
    open_input: &'static str,
    write_input: &'static str,
    writer_panicked: &'static str,
    await_output: &'static str,
}

struct RelayResult {
    rows: usize,
    ends_with_newline: bool,
    writable: bool,
}

struct TerminalLayout {
    width: usize,
    rows: usize,
    line: Vec<u8>,
    ends_with_newline: bool,
}

impl TerminalLayout {
    fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            rows: 0,
            line: Vec::new(),
            ends_with_newline: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\n' {
                self.rows += terminal_rows_for_line(&self.line, self.width);
                self.line.clear();
                self.ends_with_newline = true;
            } else {
                self.line.push(byte);
                self.ends_with_newline = false;
            }
        }
    }

    fn finish(mut self) -> (usize, bool) {
        if !self.line.is_empty() {
            self.rows += terminal_rows_for_line(&self.line, self.width);
        }
        (self.rows, self.ends_with_newline)
    }
}

impl GitProcess {
    fn new<I, S>(cwd: &Path, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|arg| arg.as_ref().to_owned())
            .collect();
        let diagnostic_label = args
            .iter()
            .take(2)
            .fold(String::from("git"), |mut label, arg| {
                label.push(' ');
                label.push_str(&arg.to_string_lossy());
                label
            });
        let mut command = Command::new("git");
        // Partial clones must not turn local observations into implicit fetches.
        command
            .args(&args)
            .current_dir(cwd)
            .env("GIT_NO_LAZY_FETCH", "1");
        Self {
            command,
            diagnostic_label,
        }
    }

    fn suppress_editor(mut self) -> Self {
        self.command.env("GIT_EDITOR", "true");
        self
    }

    fn restack_rebase(cwd: &Path, args: &[&str], id: &str) -> Self {
        // Use the same comment syntax as the verifier. In particular, a
        // configured comment string must not hide a pick from the sequencer.
        let mut process = Self::new(
            cwd,
            ["-c", "core.commentChar=#", "rebase"]
                .into_iter()
                .chain(args.iter().copied()),
        );
        process.command.env("GIT_REFLOG_ACTION", restack_action(id));
        process
    }

    fn disable_terminal_prompt(mut self) -> Self {
        self.command.env("GIT_TERMINAL_PROMPT", "0");
        self
    }

    fn captured(mut self) -> std::io::Result<Output> {
        let _span = debug::Span::new(self.diagnostic_label);
        self.command.stdin(Stdio::null()).output()
    }

    fn bounded_capture(mut self, timeout: Duration, limit: usize) -> Result<Output> {
        let _span = debug::Span::new(self.diagnostic_label);
        let mut child = self
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let output = bounded_git_output(&mut child, timeout, limit);
        if output.is_err() {
            // Git can start a transport or credential helper that still holds
            // the pipes. Terminate the group before reaping its Git leader.
            if let Ok(pid) = libc::pid_t::try_from(child.id()) {
                // SAFETY: Git was started as the leader of its own process group.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
            }
            let _ = child.wait();
        }
        output
    }

    fn captured_inheriting_stdin(mut self) -> std::io::Result<Output> {
        let _span = debug::Span::new(self.diagnostic_label);
        self.command.stdin(Stdio::inherit()).output()
    }

    fn streamed(self) -> Result<Output> {
        self.streamed_with_cleanup(false)
    }

    /// Streams Git and hook output while the command runs, then clears the
    /// transcript from an interactive terminal only after success.
    fn streamed_ephemeral(self) -> Result<Output> {
        self.streamed_with_cleanup(io::stderr().is_terminal())
    }

    fn streamed_with_cleanup(mut self, clear_on_success: bool) -> Result<Output> {
        let _span = debug::Span::new(self.diagnostic_label);
        let mut child = self
            .command
            .stdin(Stdio::inherit())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().context("streamed Git has no stdout")?;
        let stderr = child.stderr.take().context("streamed Git has no stderr")?;
        let terminal_width =
            clear_on_success.then(|| usize::from(console::Term::stderr().size().1).max(1));
        let (stdout_relay, stderr_relay, relay_writer) = open_stderr().ok().map_or_else(
            || (None, None, None),
            |output| {
                let (sender, receiver) = mpsc::sync_channel::<Vec<u8>>(8);
                let writer =
                    thread::spawn(move || relay_git_output(output, &receiver, terminal_width));
                (Some(sender.clone()), Some(sender), Some(writer))
            },
        );
        let stdout_reader = thread::spawn(move || capture_git_stream(stdout, stdout_relay));
        let stderr_reader = thread::spawn(move || capture_git_stream(stderr, stderr_relay));
        let status = child.wait()?;
        let stdout = stdout_reader
            .join()
            .map_err(|_| anyhow!("streamed Git stdout reader panicked"))??;
        let stderr = stderr_reader
            .join()
            .map_err(|_| anyhow!("streamed Git stderr reader panicked"))??;
        let relay = relay_writer.and_then(|writer| writer.join().ok());
        let output = Output {
            status,
            stdout,
            stderr,
        };
        if clear_on_success && output.status.success() {
            if let Some(relay) = relay {
                clear_relayed_output(&relay);
            }
        }
        Ok(output)
    }

    fn piped(mut self, input: Vec<u8>, contexts: &PipedContexts) -> Result<Output> {
        let _span = debug::Span::new(self.diagnostic_label);
        let mut child = self
            .command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context(contexts.start)?;
        let mut stdin = child.stdin.take().context(contexts.open_input)?;
        let write_context = contexts.write_input;
        let writer =
            thread::spawn(move || -> Result<()> { stdin.write_all(&input).context(write_context) });
        let output = child.wait_with_output();
        let writer = writer
            .join()
            .map_err(|_| anyhow!(contexts.writer_panicked))?;
        let output = output.context(contexts.await_output)?;
        if output.status.success() {
            writer?;
        }
        Ok(output)
    }
}

fn bounded_git_output(child: &mut Child, timeout: Duration, limit: usize) -> Result<Output> {
    let mut stdout = child.stdout.take().context("Git has no stdout pipe")?;
    let mut stderr = child.stderr.take().context("Git has no stderr pipe")?;
    let poll_pipe = |fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let mut pipes = [poll_pipe(stdout.as_raw_fd()), poll_pipe(stderr.as_raw_fd())];
    let mut output = [Vec::new(), Vec::new()];
    let started = Instant::now();
    loop {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            bail!("Git did not finish within {} seconds", timeout.as_secs());
        }
        if pipes.iter().all(|pipe| pipe.fd < 0) {
            if let Some(status) = child.try_wait()? {
                let [stdout, stderr] = output;
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
            continue;
        }
        let millis = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
        // SAFETY: the two poll descriptors are backed by the open child pipes.
        let ready = unsafe { libc::poll(pipes.as_mut_ptr(), 2, millis) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        let readers: [&mut dyn Read; 2] = [&mut stdout, &mut stderr];
        for ((pipe, reader), (name, capture)) in pipes
            .iter_mut()
            .zip(readers)
            .zip(["stdout", "stderr"].into_iter().zip(&mut output))
        {
            if pipe.revents == 0 {
                continue;
            }
            let mut buffer = [0; 8192];
            match reader.read(&mut buffer) {
                Ok(0) => pipe.fd = -1,
                Ok(count) if count <= limit - capture.len() => {
                    capture.extend_from_slice(&buffer[..count]);
                }
                Ok(_) => bail!("Git {name} exceeded the {limit}-byte limit"),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).with_context(|| format!("reading Git {name}")),
            }
        }
    }
}

/// A typed source for creating a registered worktree.
///
/// Keeping these variants semantic prevents command callers from assembling
/// `git worktree add` arguments or accidentally changing tracking behavior.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorktreeSource<'source> {
    Existing,
    Tracking { remote_ref: &'source str },
    New { start_point: &'source str },
}

/// Whether removal may discard uncommitted worktree changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RemovalMode {
    Safe,
    Force,
}

/// Captured diagnostics from a worktree removal.
#[derive(Debug)]
pub(crate) struct RemovalDiagnostics {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// Concrete interface for safe worktree creation, description, and removal.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WorktreeMutation<'cwd> {
    cwd: &'cwd Path,
}

impl<'cwd> WorktreeMutation<'cwd> {
    #[must_use]
    pub(crate) fn new(cwd: &'cwd Path) -> Self {
        Self { cwd }
    }

    /// Creates a worktree from a semantic branch source.
    ///
    /// # Errors
    ///
    /// Returns an error when Git cannot create the worktree. Git remains the
    /// safety authority and refuses destination collisions rather than
    /// adopting, repairing, pruning, moving, or deleting an existing path.
    pub(crate) fn create(
        self,
        destination: &Path,
        branch: &str,
        source: WorktreeSource<'_>,
    ) -> Result<()> {
        match source {
            WorktreeSource::Existing => run_worktree_add(
                self.cwd,
                vec![
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    destination.as_os_str(),
                    OsStr::new(branch),
                ],
                branch,
                destination,
            ),
            WorktreeSource::Tracking { remote_ref } => run_worktree_add(
                self.cwd,
                vec![
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    OsStr::new("--track"),
                    OsStr::new("-b"),
                    OsStr::new(branch),
                    destination.as_os_str(),
                    OsStr::new(remote_ref),
                ],
                branch,
                destination,
            ),
            WorktreeSource::New { start_point } => run_worktree_add(
                self.cwd,
                vec![
                    OsStr::new("worktree"),
                    OsStr::new("add"),
                    OsStr::new("-b"),
                    OsStr::new(branch),
                    destination.as_os_str(),
                    OsStr::new(start_point),
                ],
                branch,
                destination,
            ),
        }
    }

    /// Sets the repository-local description after creation succeeds.
    ///
    /// # Errors
    ///
    /// Returns an error when Git cannot update the local configuration.
    pub(crate) fn describe(self, branch: &str, description: &str) -> Result<()> {
        let key = format!("branch.{branch}.description");
        let output = GitProcess::new(
            self.cwd,
            ["config", "--local", "--replace-all", &key, description],
        )
        .captured()
        .context("failed to start Git while setting the branch description")?;
        if output.status.success() {
            Ok(())
        } else {
            bail!(
                "Git failed to set the description for branch {branch:?}: {}",
                stderr_detail(&output)
            )
        }
    }

    /// Writes the parent while preserving the existing tip unless supplied.
    /// Publish the name last so an interrupted rewrite remains retryable.
    pub(crate) fn record_parent(
        self,
        _lease: &LineageLease,
        branch: &str,
        parent: &str,
        tip: Option<&str>,
    ) -> Result<()> {
        let [tip_key, parent_key] = branch_parent_config_keys(branch);
        if let Some(tip) = tip {
            self.set_parent_config(&tip_key, tip)?;
        }
        self.set_parent_config(&parent_key, parent)
    }

    fn set_parent_config(self, key: &str, value: &str) -> Result<()> {
        let output = run_git(self.cwd, ["config", "--local", "--replace-all", key, value])
            .with_context(|| format!("failed to start Git while setting {key}"))?;
        ensure_success(&output, &format!("setting {key}"))
    }

    /// Removes a registered worktree while retaining its branch.
    ///
    /// # Errors
    ///
    /// Returns an error when Git cannot start.
    pub(crate) fn remove(self, path: &Path, mode: RemovalMode) -> Result<RemovalDiagnostics> {
        let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
        if mode == RemovalMode::Force {
            args.push(OsStr::new("--force"));
        }
        args.push(path.as_os_str());
        let output = GitProcess::new(self.cwd, args)
            .captured()
            .context("failed to start git worktree remove")?;
        Ok(RemovalDiagnostics {
            status: output.status,
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

/// Repository-wide authority to validate and change Pando's recorded lineage.
/// Native Git does not honor this advisory lock. Closing the file releases it.
#[derive(Debug)]
pub(crate) struct LineageLease {
    _file: fs::File,
}

impl LineageLease {
    pub(crate) fn try_acquire(repository: &Repository) -> Result<Option<Self>> {
        let directory = repository.common_dir.join("pando-state");
        fs::create_dir_all(&directory)
            .with_context(|| format!("failed to create state directory {}", directory.display()))?;
        let path = directory.join("lineage.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open lineage lease {}", path.display()))?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error)
                .with_context(|| format!("failed to acquire lineage lease {}", path.display())),
        }
    }
}

/// Config keys in write order: the tip must exist before the parent is published.
pub(crate) fn branch_parent_config_keys(branch: &str) -> [String; 2] {
    [
        format!("branch.{branch}.pando-parent-tip"),
        format!("branch.{branch}.pando-parent"),
    ]
}

/// Typed transcript from a captured lifecycle mutation.
#[derive(Debug)]
pub(crate) struct MutationTranscript {
    pub(crate) succeeded: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

/// Controls whether a lifecycle operation is rendered directly or captured
/// for an owning adapter. The operation still chooses stdin and environment
/// policy, so callers cannot accidentally inherit an editor or prompt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LifecycleOutput {
    Captured,
    Displayed,
}

/// The journal identities required to prove an active, pinned restack.
pub(crate) struct RestackProof<'a> {
    pub(crate) branch: &'a str,
    pub(crate) original_tip: &'a str,
    pub(crate) target_tip: &'a str,
    pub(crate) upstream: &'a str,
    pub(crate) operation_id: &'a str,
}

/// Concrete mutation interface for Git operations that change branch history
/// or the index during commit and merge lifecycles.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LifecycleMutation<'cwd> {
    cwd: &'cwd Path,
}

impl<'cwd> LifecycleMutation<'cwd> {
    #[must_use]
    pub(crate) fn new(cwd: &'cwd Path) -> Self {
        Self { cwd }
    }

    fn run(self, args: &[&str], operation: &str, output: LifecycleOutput) -> Result<String> {
        run_lifecycle_git(self.cwd, GitProcess::new(self.cwd, args), operation, output)
    }

    pub(crate) fn switch_branch(self, branch: &str, output: LifecycleOutput) -> Result<String> {
        self.run(&["switch", branch], "switch branch", output)
    }

    pub(crate) fn fast_forward(self, branch: &str, output: LifecycleOutput) -> Result<String> {
        self.run(
            &["merge", "--ff-only", &format!("refs/heads/{branch}")],
            "fast-forward merge",
            output,
        )
    }

    pub(crate) fn rebase_onto(self, target: &str, output: LifecycleOutput) -> Result<String> {
        self.run(&["rebase", target], "rebase", output)
    }

    pub(crate) fn rebase_onto_autostash(
        self,
        target: &str,
        output: LifecycleOutput,
    ) -> Result<String> {
        self.run(&["rebase", "--autostash", target], "rebase", output)
    }

    /// Replays only the topic history after its recorded parent tip.
    pub(crate) fn restack(
        self,
        target: &str,
        parent_tip: &str,
        id: &str,
        autostash: bool,
        output: LifecycleOutput,
    ) -> Result<String> {
        let mut args = vec!["--onto", target, parent_tip];
        // Keep one commit per pinned pick, even when the target already has
        // its changes. The retry proof must not mistake a skip for progress.
        args.extend([
            "--merge",
            "--no-fork-point",
            "--no-update-refs",
            "--no-rebase-merges",
            "--reapply-cherry-picks",
            "--keep-empty",
            "--empty=keep",
        ]);
        if autostash {
            args.push("--autostash");
        }
        let process = GitProcess::restack_rebase(self.cwd, &args, id);
        run_lifecycle_git(self.cwd, process, "restack", output)
    }

    pub(crate) fn continue_rebase(self, output: LifecycleOutput) -> Result<String> {
        self.run(&["rebase", "--continue"], "continue rebase", output)
    }

    pub(crate) fn continue_restack(self, id: &str, output: LifecycleOutput) -> Result<String> {
        let process = GitProcess::restack_rebase(self.cwd, &["--continue"], id);
        run_lifecycle_git(self.cwd, process, "continue restack", output)
    }

    pub(crate) fn rebase_in_progress(self) -> Result<bool> {
        Ok(self.rebase_state()?.is_some())
    }

    fn rebase_state(self) -> Result<Option<PathBuf>> {
        let git_dir = worktree_identity(self.cwd)
            .with_context(|| format!("failed to inspect rebase state in {}", self.cwd.display()))?;
        Ok(["rebase-merge", "rebase-apply"]
            .into_iter()
            .map(|backend| git_dir.join(backend))
            .find(|state| state.exists()))
    }

    /// The tagged HEAD log proves Pando started the replay, not that Git's
    /// editable instructions still match the journaled replay boundary.
    pub(crate) fn owns_active_restack(
        self,
        proof: &RestackProof<'_>,
        observed_head: &str,
    ) -> Result<bool> {
        let Some(state) = self.rebase_state()? else {
            return Ok(false);
        };
        if !state.ends_with("rebase-merge") || state.with_file_name("rebase-apply").exists() {
            return Ok(false);
        }
        let source_ref = format!("refs/heads/{}", proof.branch);
        let matches = |file, expected| {
            fs::read_to_string(state.join(file)).is_ok_and(|value| value.trim() == expected)
        };
        let action = restack_action(proof.operation_id);
        Ok(matches("orig-head", proof.original_tip)
            && matches("onto", proof.target_tip)
            && matches("head-name", &source_ref)
            && branch_commit_observed(self.cwd, &source_ref)
                .is_ok_and(|tip| tip == proof.original_tip)
            && latest_reflog_matches(self.cwd, "HEAD", observed_head, |message| {
                message.strip_prefix(&action).is_some_and(|suffix| {
                    suffix.split_once(": ").is_some_and(|(step, _)| {
                        matches!(
                            step,
                            " (start)" | " (pick)" | " (continue)" | " (reset)" | " (merge)"
                        )
                    })
                })
            })
            && restack_sequence_matches(self.cwd, &state, proof, observed_head))
    }

    /// An unchanged commit alone cannot distinguish an unstarted restack from
    /// a completed replay whose result was later reset to the original tip.
    pub(crate) fn restack_origin_stamp(self, branch: &str, tip: &str) -> Option<String> {
        let source_ref = format!("refs/heads/{branch}");
        let entries = reflog_excerpt(self.cwd, &source_ref, "-2", "--format=%H%x00%gD%x00%gs")?;
        let (newest, _) = entries.split_once('\0')?;
        (newest == tip).then(|| hash::encode_hex(&Sha256::digest(entries.as_bytes())))
    }

    /// Git records the actual branch update at rebase completion. Do not infer
    /// success from a rewritten-looking HEAD or adopt a native manual replay.
    pub(crate) fn observed_restack_finish(
        self,
        branch: &str,
        target_tip: &str,
        id: &str,
        head: &str,
    ) -> bool {
        let source_ref = format!("refs/heads/{branch}");
        let message = format!(
            "{} (finish): {source_ref} onto {target_tip}",
            restack_action(id)
        );
        latest_reflog_matches(self.cwd, &source_ref, head, |actual| actual == message)
    }

    pub(crate) fn stage_all(self) -> Result<()> {
        let output = run_git(self.cwd, ["add", "--all"])
            .with_context(|| format!("failed to start git add --all in {}", self.cwd.display()))?;
        ensure_success(&output, "git add --all")
            .with_context(|| format!("failed to stage changes in {}", self.cwd.display()))
    }

    pub(crate) fn reset_soft(self, commit: &str) -> Result<String> {
        self.run(
            &["reset", "--soft", commit],
            "soft reset",
            LifecycleOutput::Captured,
        )
    }

    pub(crate) fn commit_message(self, message: &str) -> Result<String> {
        commit_message_stdin_impl(self.cwd, message)
            .with_context(|| format!("failed to create commit in {}", self.cwd.display()))
    }

    pub(crate) fn commit(self, message: &str) -> Result<()> {
        commit_impl(self.cwd, message)
            .with_context(|| format!("failed to create commit in {}", self.cwd.display()))
    }

    pub(crate) fn commit_captured(self, message: &str) -> Result<MutationTranscript> {
        let output = GitProcess::new(self.cwd, ["commit", "-m", message])
            .disable_terminal_prompt()
            .captured()
            .with_context(|| format!("failed to start git commit in {}", self.cwd.display()))?;
        Ok(MutationTranscript {
            succeeded: output.status.success(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }
}

#[derive(Debug)]
struct Discovery {
    worktrees: Vec<Worktree>,
    metadata_warning: Option<String>,
}

/// One byte-safe entry from Git's NUL-delimited porcelain status.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StatusEntry {
    pub(crate) code: [u8; 2],
    pub(crate) path: OsString,
    pub(crate) original_path: Option<OsString>,
}

impl StatusEntry {
    #[must_use]
    pub(crate) fn is_staged(&self) -> bool {
        self.code != *b"??" && self.code[0] != b' '
    }

    #[must_use]
    pub(crate) fn is_unstaged(&self) -> bool {
        self.code != *b"??" && self.code[1] != b' '
    }

    #[must_use]
    pub(crate) fn is_untracked(&self) -> bool {
        self.code == *b"??"
    }
}

/// A semantic snapshot of staged, unstaged, and untracked paths.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct StatusSnapshot {
    pub(crate) entries: Vec<StatusEntry>,
}

impl StatusSnapshot {
    #[must_use]
    pub(crate) fn is_dirty(&self) -> bool {
        !self.entries.is_empty()
    }

    pub(crate) fn into_porcelain(self) -> Vec<u8> {
        let mut output = Vec::new();
        for entry in self.entries {
            output.extend_from_slice(&entry.code);
            output.push(b' ');
            output.extend_from_slice(entry.path.as_bytes());
            output.push(0);
            if let Some(original_path) = entry.original_path {
                output.extend_from_slice(original_path.as_bytes());
                output.push(0);
            }
        }
        output
    }
}

/// A patch and its statistics observed from the Git index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StagedChanges {
    pub(crate) patch: String,
    pub(crate) statistics: String,
}

/// Selects whether a range snapshot observes committed or staged tree changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RangeDiffSource {
    Committed,
    Staged,
}

/// Commit messages and diff material for `ancestor..descendant`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CommitRange {
    pub(crate) head_commit: String,
    pub(crate) commit_count: usize,
    pub(crate) messages: Vec<String>,
    pub(crate) patch: String,
    pub(crate) statistics: String,
}

/// Diff material and committed subjects used to generate pull-request metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PullRequestChanges {
    pub(crate) patch: String,
    pub(crate) statistics: String,
    pub(crate) subjects: String,
}

/// Parent, tree, and message facts used to prove a newly created commit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CommitFacts {
    pub(crate) parents: Vec<String>,
    pub(crate) tree: String,
    pub(crate) message: String,
}

/// Concrete interface to commit graph, index, status, and diff observations.
///
/// Range construction, stable diff flags, message ordering, and byte-safe
/// status parsing stay behind this capability rather than leaking Git command
/// choreography into command modules.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HistoryObservation<'cwd> {
    cwd: &'cwd Path,
}

impl<'cwd> HistoryObservation<'cwd> {
    #[must_use]
    pub(crate) fn new(cwd: &'cwd Path) -> Self {
        Self { cwd }
    }

    pub(crate) fn head_commit(self) -> Result<String> {
        head_commit_observed(self.cwd)
    }

    pub(crate) fn commit(self, reference: &str) -> Result<String> {
        branch_commit_observed(self.cwd, reference)
    }

    /// Resolves a possible revision, distinguishing no commit from a Git failure.
    pub(crate) fn find_commit(self, reference: &str) -> Result<Option<String>> {
        let output = run_git(
            self.cwd,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )
        .with_context(|| format!("failed to inspect revision {reference:?}"))?;
        if output.status.code() == Some(1) && output.stderr.is_empty() {
            return Ok(None);
        }
        ensure_success(&output, &format!("resolving revision {reference:?}"))?;
        Ok(Some(
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        ))
    }

    pub(crate) fn is_ancestor(self, ancestor: &str, descendant: &str) -> Result<bool> {
        ancestry_observed(self.cwd, ancestor, descendant)
    }

    /// Observes replay-cut ancestry for pinned child tips in one Git walk.
    /// `None` means the proposed cut is already recorded or isn't in the child.
    pub(crate) fn child_cut_ancestry<'a>(
        self,
        proposed: &str,
        children: impl Iterator<Item = ChildReplayCut<'a>>,
    ) -> Result<Vec<Option<RecordedCutAncestry>>> {
        let children: Vec<_> = children.collect();
        let mut tips: BTreeSet<_> = children
            .iter()
            .filter(|child| child.recorded != Some(proposed))
            .map(|child| child.head)
            .collect();
        if tips.is_empty() {
            return Ok(vec![None; children.len()]);
        }
        tips.insert(proposed);
        let revisions: String = tips.into_iter().flat_map(|tip| [tip, "\n"]).collect();
        let output = GitProcess::new(
            self.cwd,
            ["rev-list", "--parents", "--topo-order", "--stdin"],
        )
        .piped(
            revisions.into_bytes(),
            &PipedContexts {
                start: "failed to start child ancestry observation",
                open_input: "failed to open child ancestry input",
                write_input: "failed to send pinned tips for child ancestry",
                writer_panicked: "child ancestry input writer panicked",
                await_output: "failed to read child ancestry",
            },
        )?;
        ensure_success(&output, "observing pinned child ancestry")?;
        let graph = std::str::from_utf8(&output.stdout).context("invalid child commit graph")?;
        Ok(observe_child_cuts(graph, proposed, &children))
    }

    pub(crate) fn status(self) -> Result<StatusSnapshot> {
        status_observed(self.cwd)
    }

    pub(crate) fn has_staged_changes(self) -> Result<bool> {
        staged_changes_present(self.cwd)
    }

    /// Resolves the tree represented by the current index.
    pub(crate) fn index_tree(self) -> Result<String> {
        git_stdout(self.cwd, ["write-tree"]).context("failed to resolve the Git index tree")
    }

    /// Observes the parent, tree, and full message of one commit.
    pub(crate) fn commit_facts(self, commit: &str) -> Result<CommitFacts> {
        let output = run_git(
            self.cwd,
            ["show", "--no-patch", "--format=%P%x00%T%x00%B", commit],
        )
        .context("failed to inspect squash commit facts")?;
        ensure_success(&output, "git show squash commit facts")?;
        let mut fields = output.stdout.splitn(3, |byte| *byte == 0);
        let parents = fields.next().context("Git omitted squash commit parents")?;
        let tree = fields.next().context("Git omitted squash commit tree")?;
        let message = fields.next().context("Git omitted squash commit message")?;
        Ok(CommitFacts {
            parents: String::from_utf8(parents.to_vec())?
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            tree: String::from_utf8(tree.to_vec())?,
            message: String::from_utf8(message.to_vec())?.trim_end().to_owned(),
        })
    }

    pub(crate) fn staged(self, target: Option<&str>) -> Result<StagedChanges> {
        Ok(StagedChanges {
            patch: staged_patch(self.cwd, target)?,
            statistics: staged_statistics(self.cwd, target)?,
        })
    }

    pub(crate) fn pull_request_changes(self, base: &str) -> Result<PullRequestChanges> {
        let diff_range = format!("{base}...HEAD");
        let subject_range = format!("{base}..HEAD");
        Ok(PullRequestChanges {
            patch: stable_diff(self.cwd, &diff_range, None)?,
            statistics: stable_diff(self.cwd, &diff_range, Some("--stat"))?,
            subjects: git_stdout(self.cwd, ["log", "--format=%s", &subject_range])?,
        })
    }

    pub(crate) fn count_from_head(self, ancestor: &str) -> Result<usize> {
        let head = self.head_commit()?;
        range_commit_count(self.cwd, ancestor, &head)
    }

    pub(crate) fn range_from_head(
        self,
        ancestor: &str,
        diff_source: RangeDiffSource,
    ) -> Result<CommitRange> {
        let head_commit = self.head_commit()?;
        let commit_count = range_commit_count(self.cwd, ancestor, &head_commit)?;
        let messages = range_commit_messages(self.cwd, ancestor, &head_commit)?;
        let (patch, statistics) = match diff_source {
            RangeDiffSource::Committed => (
                range_patch(self.cwd, ancestor, &head_commit, None)?,
                range_patch(self.cwd, ancestor, &head_commit, Some("--stat"))?,
            ),
            RangeDiffSource::Staged => (
                staged_patch(self.cwd, Some(ancestor))?,
                staged_statistics(self.cwd, Some(ancestor))?,
            ),
        };
        Ok(CommitRange {
            head_commit,
            commit_count,
            messages,
            patch,
            statistics,
        })
    }

    pub(crate) fn recent_subjects(self) -> Result<Vec<String>> {
        recent_subjects_observed(self.cwd)
    }
}

/// Concrete read-only interface to facts reported by the installed Git executable.
///
/// This interface owns discovery and enrichment choreography so callers receive
/// typed snapshots without learning command order or structured-output formats.
#[derive(Clone, Copy, Debug)]
pub struct RepositoryObservation<'cwd> {
    cwd: &'cwd Path,
}

impl<'cwd> RepositoryObservation<'cwd> {
    #[must_use]
    pub fn new(cwd: &'cwd Path) -> Self {
        Self { cwd }
    }

    fn discover(self, observation: ConditionObservation) -> Result<Discovery> {
        Ok(Discovery {
            worktrees: discover_worktrees(self.cwd, observation)?,
            metadata_warning: None,
        })
    }

    fn discover_with_metadata(self) -> Result<Discovery> {
        let mut discovery = self.discover(ConditionObservation::Full)?;
        discovery.metadata_warning = enrich_last_commit_at(self.cwd, &mut discovery.worktrees)
            .err()
            .map(|error| format!("failed to load last-commit metadata: {error:#}"));
        Ok(discovery)
    }

    /// Resolves repository context without running `git status` anywhere.
    ///
    /// Each worktree's condition reports only filesystem accessibility: an
    /// accessible worktree is [`Condition::Unknown`] rather than clean or dirty.
    /// Callers that need one worktree's clean/dirty state observe it with
    /// [`Self::worktree_condition`]; only whole-repository presentations such as
    /// `list` and the pickers pay for every worktree's status.
    pub(crate) fn repository(self) -> Result<Repository> {
        repository_from_worktrees(
            self.cwd,
            self.discover(ConditionObservation::Accessibility)?,
        )
    }

    /// Observes one worktree's full condition, including clean or dirty.
    pub(crate) fn worktree_condition(worktree: &Worktree) -> Condition {
        inspect_condition(worktree)
    }

    /// Resolves repository context and enriches worktrees with commit timestamps.
    ///
    /// # Errors
    ///
    /// Returns an error when base discovery or repository path resolution fails.
    pub fn repository_with_metadata(self) -> Result<Repository> {
        repository_from_worktrees(self.cwd, self.discover_with_metadata()?)
    }

    pub(crate) fn repository_with_branches(self) -> Result<RepositoryBranches> {
        repository_with_branches_observed(self.cwd)
    }

    /// Resolves a worktree's stable administrative identity.
    ///
    /// # Errors
    ///
    /// Returns an error when Git cannot resolve the worktree's administrative directory.
    pub(crate) fn worktree_identity(self) -> Result<PathBuf> {
        worktree_identity(self.cwd)
    }

    pub(crate) fn branch_is_checked_out(self, branch: &str) -> bool {
        git_stdout(
            self.cwd,
            ["symbolic-ref", "--quiet", "--no-recurse", "HEAD"],
        )
        .is_ok_and(|head| head == format!("refs/heads/{branch}"))
    }

    pub(crate) fn is_ignored(self, path: &Path) -> Result<bool> {
        is_ignored(self.cwd, path)
    }

    pub(crate) fn would_be_ignored(self, path: &Path) -> Result<bool> {
        would_be_ignored(self.cwd, path)
    }

    /// Lists untracked files, relative to this worktree's root, that both match
    /// the gitignore-syntax patterns in `include_file` and are ignored by Git.
    ///
    /// # Errors
    ///
    /// Returns an error when Git cannot list untracked files or evaluate ignore rules.
    pub(crate) fn included_ignored_files(self, include_file: &Path) -> Result<Vec<IncludedPath>> {
        included_ignored_files(self.cwd, include_file)
    }

    pub(crate) fn resolve_path(path: &Path) -> Result<PathBuf> {
        canonical_or_normalized(path)
    }

    pub(crate) fn completion_branch_names(self) -> Result<CompletionBranchNames> {
        discover_completion_branch_names(self.cwd)
    }

    /// Reports initialized submodules that make Git require forced removal.
    pub(crate) fn has_initialized_submodules(self) -> Result<bool> {
        if self.worktree_identity()?.join("modules").is_dir() {
            return Ok(true);
        }
        let output = run_git(self.cwd, ["ls-files", "--stage", "-z"])?;
        ensure_success(&output, "git ls-files")?;
        Ok(output.stdout.split(|byte| *byte == 0).any(|entry| {
            if !entry.starts_with(b"160000 ") {
                return false;
            }
            let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
                return false;
            };
            let path = OsStr::from_bytes(&entry[tab + 1..]);
            self.cwd.join(path).join(".git").exists()
        }))
    }

    pub(crate) fn configured_editor(self) -> Result<Option<String>> {
        let output = run_git(self.cwd, ["config", "--get", "core.editor"])?;
        if !output.status.success() {
            return Ok(None);
        }
        let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        Ok((!value.is_empty()).then_some(value))
    }

    pub(crate) fn committed_file(self, path: &str) -> Result<Option<String>> {
        let object = format!("HEAD:{path}");
        let output = run_git(self.cwd, ["show", &object])?;
        if !output.status.success() {
            return Ok(None);
        }
        String::from_utf8(output.stdout)
            .context("repository pull-request template is not UTF-8")
            .map(Some)
    }
}

pub(crate) struct CompletionBranchNames {
    pub(crate) local: Vec<String>,
    pub(crate) remote: Vec<String>,
}

#[derive(Debug)]
pub struct Repository {
    pub worktrees: Vec<Worktree>,
    pub current_index: usize,
    pub primary: Option<PathBuf>,
    pub common_dir: PathBuf,
    pub metadata_warning: Option<String>,
}

impl Repository {
    #[must_use]
    pub fn current(&self) -> &Worktree {
        &self.worktrees[self.current_index]
    }

    /// Returns the canonical primary-worktree path used as repository identity.
    ///
    /// # Errors
    ///
    /// Returns an error when there is no primary worktree or its path cannot be resolved.
    pub fn identity(&self) -> Result<PathBuf> {
        let primary = self
            .primary
            .as_ref()
            .context("the current repository has no primary worktree")?;
        canonical_or_normalized(primary)
            .with_context(|| format!("failed to resolve repository path {}", primary.display()))
    }

    /// Returns the current named branch from this repository snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error for detached, bare, or unknown current worktree states.
    pub fn current_branch(&self) -> Result<&str> {
        match &self.current().kind {
            WorktreeKind::Branch(branch) => Ok(branch),
            WorktreeKind::Detached => bail!(
                "the current worktree at {} is detached; this query requires a named branch",
                self.current().path.display()
            ),
            WorktreeKind::Bare => {
                bail!("the current repository is bare; this query requires a worktree")
            }
            WorktreeKind::Unknown => {
                bail!("Git did not report a named branch for the current worktree")
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ConditionObservation {
    Full,
    Accessibility,
}

fn discover_worktrees(cwd: &Path, observation: ConditionObservation) -> Result<Vec<Worktree>> {
    let output = run_git(cwd, ["worktree", "list", "--porcelain", "-z"])
        .context("failed to list Git worktrees for the current repository")?;
    ensure_success(&output, "git worktree list")
        .context("failed to list Git worktrees for the current repository")?;

    let mut worktrees = parse_porcelain(&output.stdout)?;
    let current = current_record(&worktrees, cwd);
    for (index, worktree) in worktrees.iter_mut().enumerate() {
        worktree.current = current == Some(index);
    }
    match observation {
        ConditionObservation::Full => inspect_conditions(&mut worktrees),
        ConditionObservation::Accessibility => {
            for worktree in &mut worktrees {
                worktree.condition = inspect_accessibility(worktree).unwrap_or(Condition::Unknown);
            }
        }
    }
    Ok(worktrees)
}

/// Observes every worktree's condition, running the per-worktree `git status`
/// probes concurrently on a pool bounded by the available parallelism.
///
/// Each probe is independent and read-only, so a repository with many
/// worktrees pays roughly one status walk per core instead of one per
/// worktree. Results land in each worktree's own slot, so discovery order is
/// unchanged.
fn inspect_conditions(worktrees: &mut [Worktree]) {
    let workers = thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(worktrees.len());
    if workers <= 1 {
        for worktree in worktrees {
            worktree.condition = inspect_condition(worktree);
        }
        return;
    }
    let next = AtomicUsize::new(0);
    let conditions: Vec<_> = worktrees.iter().map(|_| OnceLock::new()).collect();
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(worktree) = worktrees.get(index) else {
                        break;
                    };
                    let _ = conditions[index].set(inspect_condition(worktree));
                }
            });
        }
    });
    for (worktree, condition) in worktrees.iter_mut().zip(conditions) {
        worktree.condition = condition.into_inner().unwrap_or(Condition::Unknown);
    }
}

fn repository_from_worktrees(cwd: &Path, discovery: Discovery) -> Result<Repository> {
    let worktrees = discovery.worktrees;
    let current_index = worktrees
        .iter()
        .position(|worktree| worktree.current)
        .context("the current directory is not inside a registered Git worktree")?;
    let primary = worktrees
        .first()
        .filter(|worktree| !worktree.is_bare())
        .map(|worktree| canonical_or_normalized(&worktree.path))
        .transpose()?;
    let common = git_path_stdout(
        cwd,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .context("failed to resolve Git's common directory")?;
    let common_dir = canonical_or_normalized(&common)?;
    Ok(Repository {
        worktrees,
        current_index,
        primary,
        common_dir,
        metadata_warning: discovery.metadata_warning,
    })
}

fn enrich_last_commit_at(cwd: &Path, worktrees: &mut [Worktree]) -> Result<()> {
    let heads: BTreeSet<_> = worktrees
        .iter()
        .filter_map(|worktree| worktree.head.as_deref())
        .filter_map(normalized_head)
        .collect();
    let resolved = resolve_commit_timestamps(cwd, &heads)?;
    for worktree in worktrees {
        worktree.last_commit_at = worktree
            .head
            .as_deref()
            .and_then(normalized_head)
            .and_then(|head| resolved.get(&head).copied());
    }
    Ok(())
}

/// Resolves committer timestamps for a batch of commit object ids in one `cat-file` call.
///
/// `oids` must already be normalized (lowercase, valid hex). An empty set resolves
/// without starting a subprocess.
fn resolve_commit_timestamps(
    cwd: &Path,
    oids: &BTreeSet<String>,
) -> Result<HashMap<String, DateTime<FixedOffset>>> {
    if oids.is_empty() {
        return Ok(HashMap::new());
    }

    let requests = oids
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let output = GitProcess::new(cwd, ["cat-file", "--batch"]).piped(
        format!("{requests}\n").into_bytes(),
        &PipedContexts {
            start: "failed to start git cat-file --batch",
            open_input: "failed to open git cat-file input",
            write_input: "failed to write git cat-file input",
            writer_panicked: "git cat-file input writer panicked",
            await_output: "failed to read git cat-file output",
        },
    )?;
    ensure_success(&output, "git cat-file --batch")?;
    parse_commit_batch(&output.stdout, oids)
}

/// One local branch (`refs/heads`) as reported by `git for-each-ref`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BranchRecord {
    pub(crate) branch: String,
    pub(crate) head: String,
    pub(crate) last_commit_at: Option<DateTime<FixedOffset>>,
    upstream: Option<BranchUpstream>,
}

/// Git's upstream mapping without guessing where a remote name ends.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BranchUpstream {
    Local,
    Remote(String),
}

/// A repository's worktrees together with its local branches.
///
/// Both share committer timestamps resolved in a single `cat-file --batch` pass,
/// so building this costs exactly one additional Git subprocess (`for-each-ref`)
/// over [`repository_with_metadata`].
#[derive(Debug)]
pub(crate) struct RepositoryBranches {
    pub(crate) repository: Repository,
    pub(crate) branches: Vec<BranchRecord>,
}

fn repository_with_branches_observed(cwd: &Path) -> Result<RepositoryBranches> {
    let mut worktrees = discover_worktrees(cwd, ConditionObservation::Full)?;
    let (mut branches, non_utf8) = discover_branch_refs(cwd)?;

    let worktree_heads = worktrees
        .iter()
        .filter_map(|worktree| worktree.head.as_deref())
        .filter_map(normalized_head);
    let branch_heads = branches
        .iter()
        .filter_map(|branch| normalized_head(&branch.head));
    let all_heads: BTreeSet<_> = worktree_heads.chain(branch_heads).collect();

    let mut metadata_warning = match resolve_commit_timestamps(cwd, &all_heads) {
        Ok(resolved) => {
            for worktree in &mut worktrees {
                worktree.last_commit_at = worktree
                    .head
                    .as_deref()
                    .and_then(normalized_head)
                    .and_then(|head| resolved.get(&head).copied());
            }
            for branch in &mut branches {
                branch.last_commit_at =
                    normalized_head(&branch.head).and_then(|head| resolved.get(&head).copied());
            }
            None
        }
        Err(error) => Some(format!("failed to load last-commit metadata: {error:#}")),
    };
    if !non_utf8.is_empty() {
        let suffix = format!("excluded non-UTF-8 branch name(s): {}", non_utf8.join(", "));
        metadata_warning = Some(
            metadata_warning.map_or(suffix.clone(), |existing| format!("{existing}; {suffix}")),
        );
    }

    let repository = repository_from_worktrees(
        cwd,
        Discovery {
            worktrees,
            metadata_warning,
        },
    )?;
    Ok(RepositoryBranches {
        repository,
        branches,
    })
}

fn discover_branch_refs(cwd: &Path) -> Result<(Vec<BranchRecord>, Vec<String>)> {
    let output = run_git(
        cwd,
        [
            "for-each-ref",
            "--format=%(objectname)%00%(refname:lstrip=2)%00%(upstream:remotename)%00",
            "refs/heads",
        ],
    )
    .context("failed to list local branches")?;
    ensure_success(&output, "git for-each-ref")?;
    Ok(parse_branch_refs(&output.stdout))
}

fn discover_completion_branch_names(cwd: &Path) -> Result<CompletionBranchNames> {
    let output = run_git(
        cwd,
        [
            "for-each-ref",
            "--format=%(refname)%00%(symref)%00",
            "refs/heads",
            "refs/remotes",
        ],
    )
    .context("failed to list branch names for completion")?;
    ensure_success(&output, "git for-each-ref")?;
    Ok(parse_completion_branch_names(&output.stdout))
}

fn parse_completion_branch_names(bytes: &[u8]) -> CompletionBranchNames {
    let mut local = Vec::new();
    let mut remote = Vec::new();
    let mut fields = bytes.split(|byte| *byte == 0);
    while let Some(raw_name) = fields.next() {
        let name = raw_name.strip_prefix(b"\n").unwrap_or(raw_name);
        if name.is_empty() {
            break;
        }
        let Some(symref) = fields.next() else {
            break;
        };
        if !symref.is_empty() {
            continue;
        }
        let Ok(name) = std::str::from_utf8(name) else {
            continue;
        };
        if let Some(branch) = name.strip_prefix("refs/heads/") {
            local.push(branch.to_owned());
        } else if let Some(branch) = name.strip_prefix("refs/remotes/") {
            remote.push(branch.to_owned());
        }
    }
    CompletionBranchNames { local, remote }
}

/// Parses NUL-delimited local branch identities and upstream mappings.
fn parse_branch_refs(bytes: &[u8]) -> (Vec<BranchRecord>, Vec<String>) {
    let mut records = Vec::new();
    let mut excluded = Vec::new();
    let mut fields = bytes.split(|byte| *byte == 0);
    while let Some(raw_head) = fields.next() {
        let head_field = raw_head.strip_prefix(b"\n").unwrap_or(raw_head);
        if head_field.is_empty() {
            break;
        }
        let (Some(branch_field), Some(remote_name)) = (fields.next(), fields.next()) else {
            break;
        };
        let head = String::from_utf8_lossy(head_field).into_owned();
        let upstream = match remote_name {
            b"." => Some(BranchUpstream::Local),
            b"" => None,
            _ => Some(BranchUpstream::Remote(
                String::from_utf8_lossy(remote_name).into_owned(),
            )),
        };
        match std::str::from_utf8(branch_field) {
            Ok(branch) => records.push(BranchRecord {
                branch: branch.to_owned(),
                head,
                last_commit_at: None,
                upstream,
            }),
            Err(_) => excluded.push(String::from_utf8_lossy(branch_field).into_owned()),
        }
    }
    (records, excluded)
}

#[derive(Debug)]
struct RemoteBranchRecord {
    branch: String,
    head: String,
}

fn discover_remote_branch_refs(cwd: &Path) -> Result<(Vec<RemoteBranchRecord>, Option<String>)> {
    let output = run_git(
        cwd,
        [
            "for-each-ref",
            "--format=%(objectname)%00%(refname)%00%(symref)%00",
            "refs/remotes",
        ],
    )
    .context("failed to list remote branches")?;
    ensure_success(&output, "git for-each-ref")?;
    Ok(parse_remote_branch_refs(&output.stdout))
}

/// Parses NUL-delimited `<objectname>\0<refname>\0<symref>\0` records.
fn parse_remote_branch_refs(bytes: &[u8]) -> (Vec<RemoteBranchRecord>, Option<String>) {
    let mut records = Vec::new();
    let mut origin_head = None;
    let mut fields = bytes.split(|byte| *byte == 0);
    while let Some(raw_head) = fields.next() {
        let head = raw_head.strip_prefix(b"\n").unwrap_or(raw_head);
        if head.is_empty() {
            break;
        }
        let (Some(raw_name), Some(raw_symref)) = (fields.next(), fields.next()) else {
            break;
        };
        let Ok(name) = std::str::from_utf8(raw_name) else {
            continue;
        };
        if !raw_symref.is_empty() {
            if name == "refs/remotes/origin/HEAD" {
                origin_head = std::str::from_utf8(raw_symref)
                    .ok()
                    .and_then(|target| target.strip_prefix("refs/remotes/origin/"))
                    .filter(|branch| !branch.is_empty())
                    .map(str::to_owned);
            }
            continue;
        }
        let Some(branch) = name.strip_prefix("refs/remotes/") else {
            continue;
        };
        records.push(RemoteBranchRecord {
            branch: branch.to_owned(),
            head: String::from_utf8_lossy(head).into_owned(),
        });
    }
    (records, origin_head)
}

fn normalized_head(head: &str) -> Option<String> {
    let valid_length = matches!(head.len(), 40 | 64);
    (valid_length
        && head.bytes().all(|byte| byte.is_ascii_hexdigit())
        && head.bytes().any(|byte| byte != b'0'))
    .then(|| head.to_ascii_lowercase())
}

fn parse_commit_batch(
    bytes: &[u8],
    heads: &BTreeSet<String>,
) -> Result<HashMap<String, DateTime<FixedOffset>>> {
    let mut cursor = 0;
    let mut resolved = HashMap::new();
    for head in heads {
        let header_end = bytes[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset)
            .context("git cat-file returned an incomplete header")?;
        let header = std::str::from_utf8(&bytes[cursor..header_end])
            .context("git cat-file returned a non-UTF-8 header")?;
        cursor = header_end + 1;
        if header.ends_with(" missing") {
            continue;
        }
        let mut fields = header.split_whitespace();
        let _object = fields.next().context("git cat-file omitted an object id")?;
        let kind = fields
            .next()
            .context("git cat-file omitted an object type")?;
        let size: usize = fields
            .next()
            .context("git cat-file omitted an object size")?
            .parse()
            .context("git cat-file returned an invalid object size")?;
        if fields.next().is_some() || cursor + size >= bytes.len() {
            bail!("git cat-file returned malformed batch output");
        }
        let object = &bytes[cursor..cursor + size];
        cursor += size;
        if bytes.get(cursor) != Some(&b'\n') {
            bail!("git cat-file omitted an object separator");
        }
        cursor += 1;
        if kind == "commit" {
            if let Some(timestamp) = parse_committer_timestamp(object) {
                resolved.insert(head.clone(), timestamp);
            }
        }
    }
    Ok(resolved)
}

fn parse_committer_timestamp(commit: &[u8]) -> Option<DateTime<FixedOffset>> {
    let line = commit
        .split(|byte| *byte == b'\n')
        .take_while(|line| !line.is_empty())
        .find(|line| line.starts_with(b"committer "))?;
    let mut fields = line.rsplit(|byte| *byte == b' ');
    let timezone = fields.next()?;
    let seconds = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    if timezone.len() != 5 || !matches!(timezone[0], b'+' | b'-') {
        return None;
    }
    let hours: i32 = std::str::from_utf8(&timezone[1..3]).ok()?.parse().ok()?;
    let minutes: i32 = std::str::from_utf8(&timezone[3..5]).ok()?.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    let sign = if timezone[0] == b'-' { -1 } else { 1 };
    let offset = FixedOffset::east_opt(sign * (hours * 60 + minutes) * 60)?;
    DateTime::from_timestamp(seconds, 0).map(|timestamp| timestamp.with_timezone(&offset))
}

/// Returns the current named branch.
///
/// # Errors
///
/// Returns an error for detached, bare, or unknown current worktree states.
/// Returns the configured origin URL, when one is available.
///
/// # Errors
/// Returns an error when origin is missing or Git cannot be invoked.
/// Asks Git to validate a proposed branch name.
///
/// # Errors
///
/// Returns an error when Git cannot run or rejects the name.
fn validate_branch(cwd: &Path, branch: &str) -> Result<()> {
    if branch.is_empty() {
        bail!("branch name cannot be empty");
    }
    let output = run_git(cwd, ["check-ref-format", "--branch", branch])
        .context("failed to ask Git to validate the branch name")?;
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "Git rejected branch name {branch:?}: {}",
            stderr_detail(&output)
        )
    }
}

/// Returns already-fetched remote-tracking refs matching a branch name.
///
/// # Errors
///
/// Returns an error when Git cannot inspect remote refs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PushPlan {
    pub(crate) remote: String,
    pub(crate) branch: String,
    pub(crate) set_upstream: bool,
}

/// A published parent name, with its pinned tip if the record is complete.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct BranchParent {
    pub(crate) branch: String,
    pub(crate) tip: Option<String>,
}

fn observe_branch_parents(cwd: &Path) -> Result<HashMap<String, BranchParent>> {
    let output = run_git(
        cwd,
        [
            "config",
            "--local",
            "--null",
            "--get-regexp",
            r"^branch\..*\.pando-parent(-tip)?$",
        ],
    )
    .context("failed to read recorded branch parents")?;
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(HashMap::new()); // No matching keys.
    }
    ensure_success(&output, "reading recorded branch parents")?;
    Ok(parse_branch_parents(&output.stdout))
}

/// Git emits `key\nvalue\0` (or just `key\0` for a valueless entry).
fn parse_branch_parents(bytes: &[u8]) -> HashMap<String, BranchParent> {
    let mut fields = HashMap::<_, (Option<String>, Option<String>)>::new();
    for entry in bytes.split(|byte| *byte == 0) {
        let mut entry = entry.splitn(2, |byte| *byte == b'\n');
        let key = entry.next().and_then(|key| std::str::from_utf8(key).ok());
        let Some(key) = key.and_then(|key| key.strip_prefix("branch.")) else {
            continue;
        };
        // Invalid UTF-8 must not erase the parent key and enable fallback.
        let value = entry
            .next()
            .and_then(|value| std::str::from_utf8(value).ok())
            .unwrap_or("");
        if let Some(branch) = key.strip_suffix(".pando-parent-tip") {
            fields.entry(branch).or_default().1 = normalized_head(value);
        } else if let Some(branch) = key.strip_suffix(".pando-parent") {
            fields.entry(branch).or_default().0 = Some(value.to_owned());
        }
    }
    fields
        .into_iter()
        .filter_map(|(name, (branch, tip))| {
            Some((
                name.to_owned(),
                BranchParent {
                    branch: branch?,
                    tip,
                },
            ))
        })
        .collect()
}

/// Raw Git facts consumed by one immutable branch planning snapshot.
pub(crate) struct BranchRefObservation {
    pub(crate) local: Vec<String>,
    pub(crate) local_commits: HashMap<String, String>,
    pub(crate) remote_branches: Vec<String>,
    pub(crate) remote_commits: HashMap<String, String>,
    pub(crate) remotes: Vec<String>,
    pub(crate) remote_urls: HashMap<String, RemoteUrls>,
    pub(crate) upstreams: HashMap<String, BranchUpstream>,
    pub(crate) origin_head: Option<String>,
    pub(crate) parents: HashMap<String, BranchParent>,
}

/// Observes all branch publication and target facts in one bounded epoch.
pub(crate) fn observe_branch_refs(cwd: &Path) -> Result<BranchRefObservation> {
    let (local_records, _) = discover_branch_refs(cwd)?;
    let (remote_records, origin_head) = discover_remote_branch_refs(cwd)?;
    let mut local = Vec::with_capacity(local_records.len());
    let mut local_commits = HashMap::with_capacity(local_records.len());
    let mut upstreams = HashMap::new();
    for record in local_records {
        local_commits.insert(record.branch.clone(), record.head);
        if let Some(upstream) = record.upstream {
            upstreams.insert(record.branch.clone(), upstream);
        }
        local.push(record.branch);
    }
    let mut remote_branches = Vec::with_capacity(remote_records.len());
    let mut remote_commits = HashMap::with_capacity(remote_records.len());
    for record in remote_records {
        remote_commits.insert(record.branch.clone(), record.head);
        remote_branches.push(record.branch);
    }
    let (remotes, remote_urls) = configured_remote_urls(cwd)?;
    Ok(BranchRefObservation {
        local,
        local_commits,
        remote_branches,
        remote_commits,
        remotes,
        remote_urls,
        upstreams,
        origin_head,
        parents: observe_branch_parents(cwd)?,
    })
}

/// Narrow mutation capability for ref refresh and publication.
#[derive(Clone, Copy)]
pub(crate) struct RefMutation<'cwd> {
    cwd: &'cwd Path,
}

impl<'cwd> RefMutation<'cwd> {
    #[must_use]
    pub(crate) fn new(cwd: &'cwd Path) -> Self {
        Self { cwd }
    }

    pub(crate) fn publish(self, plan: &PushPlan, display_output: bool) -> Result<()> {
        push(self.cwd, plan, display_output)
    }

    pub(crate) fn fetch_base_ref(self, base: &BaseRef) -> Result<String> {
        fetch_base_ref(self.cwd, base)
    }
}

/// An exact branch advertised by the selected remote, or a successful lookup
/// that did not find it. Transport and output failures are errors, not absence.
pub(crate) enum RemoteBranch {
    Present,
    Missing,
}

/// Read-only observation of remote refs. Does not download objects or write refs.
pub(crate) struct RemoteRefObservation<'cwd> {
    cwd: &'cwd Path,
}

impl<'cwd> RemoteRefObservation<'cwd> {
    pub(crate) fn new(cwd: &'cwd Path) -> Self {
        Self { cwd }
    }

    pub(crate) fn branch(self, remote: &str, branch: &str) -> Result<RemoteBranch> {
        let reference = format!("refs/heads/{branch}");
        // Resolving a remote name through Git uses its first fetch URL, not pushurl.
        let mut process = GitProcess::new(
            self.cwd,
            [
                "ls-remote",
                "--exit-code",
                "--heads",
                "--",
                remote,
                &reference,
            ],
        )
        .disable_terminal_prompt();
        process
            .command
            .env("GIT_ASKPASS", "false")
            .env("SSH_ASKPASS_REQUIRE", "never");
        let output = process.bounded_capture(Duration::from_secs(15), 64 * 1024)?;
        if output.status.code() == Some(2) && output.stdout.is_empty() {
            return Ok(RemoteBranch::Missing);
        }
        ensure_success(&output, "git ls-remote")?;
        if output.stdout.is_empty() || !output.stdout.ends_with(b"\n") {
            bail!("git ls-remote returned incomplete ref output");
        }
        // Git patterns can match at a slash boundary anywhere in a ref name.
        // Accept only the exact advertised ref in the heads namespace.
        let mut present = false;
        for record in output.stdout[..output.stdout.len() - 1].split(|byte| *byte == b'\n') {
            let mut fields = record.split(|byte| *byte == b'\t');
            let (Some(oid), Some(name), None) = (fields.next(), fields.next(), fields.next())
            else {
                bail!("git ls-remote returned a malformed ref record");
            };
            if std::str::from_utf8(oid)
                .ok()
                .and_then(normalized_head)
                .is_none()
                || !name.starts_with(b"refs/heads/")
            {
                bail!("git ls-remote returned a malformed branch record");
            }
            if name == reference.as_bytes() {
                if present {
                    bail!("git ls-remote returned duplicate records for the base branch");
                }
                present = true;
            }
        }
        Ok(if present {
            RemoteBranch::Present
        } else {
            RemoteBranch::Missing
        })
    }
}

pub(crate) fn validate_branch_name(cwd: &Path, branch: &str) -> Result<()> {
    validate_branch(cwd, branch)
}

#[derive(Default)]
pub(crate) struct RemoteUrls {
    pub(crate) fetch: Option<String>,
    pub(crate) push: Vec<String>,
}

fn configured_remote_urls(cwd: &Path) -> Result<(Vec<String>, HashMap<String, RemoteUrls>)> {
    let output = run_git(cwd, ["remote", "-v"])?;
    ensure_success(&output, "git remote -v")?;
    let mut remote_urls = HashMap::<String, RemoteUrls>::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let Some((remote, value)) = line.split_once('\t') else {
            continue;
        };
        if let Some(url) = value.strip_suffix(" (fetch)") {
            remote_urls
                .entry(remote.to_owned())
                .or_default()
                .fetch
                .get_or_insert_with(|| url.to_owned());
        } else if let Some(url) = value.strip_suffix(" (push)") {
            remote_urls
                .entry(remote.to_owned())
                .or_default()
                .push
                .push(url.to_owned());
        }
    }
    let mut remotes: Vec<_> = remote_urls
        .iter()
        .filter(|(_, urls)| urls.fetch.is_some())
        .map(|(name, _)| name.clone())
        .collect();
    remotes.sort();
    Ok((remotes, remote_urls))
}

/// One batched observation of effective remote fetch configuration. Only PR
/// planning needs it; other snapshots need not read these mappings.
#[derive(Default)]
pub(crate) struct RemoteFetchMappings(HashMap<String, Vec<FetchRefspec>>);

impl RemoteFetchMappings {
    pub(crate) fn observe(cwd: &Path) -> Result<Self> {
        let output = run_git(
            cwd,
            ["config", "--null", "--get-regexp", r"^remote\..*\.fetch$"],
        )
        .context("failed to read remote fetch mappings")?;
        if output.status.code() == Some(1) && output.stderr.is_empty() {
            return Ok(Self::default());
        }
        ensure_success(&output, "reading remote fetch mappings")?;
        let mut mappings = HashMap::<String, Vec<FetchRefspec>>::new();
        for entry in output.stdout.split(|byte| *byte == 0) {
            let mut fields = entry.splitn(2, |byte| *byte == b'\n');
            let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
                continue;
            };
            let Some(remote) = std::str::from_utf8(key)
                .ok()
                .and_then(|key| key.strip_prefix("remote.")?.strip_suffix(".fetch"))
            else {
                continue;
            };
            if let Some(refspec) = FetchRefspec::parse(value) {
                mappings.entry(remote.to_owned()).or_default().push(refspec);
            }
        }
        Ok(Self(mappings))
    }

    /// Identifies a unique local tracking ref for metadata history. This maps
    /// names from fetch configuration; it says nothing about remote publication.
    pub(crate) fn tracking_branch(&self, remote: &str, branch: &str) -> Option<String> {
        let specs = self.0.get(remote)?;
        let source = format!("refs/heads/{branch}");
        let source = source.as_bytes();
        let excluded = |name: &[u8]| {
            specs.iter().any(|spec| match spec {
                FetchRefspec::Exclude(pattern) => pattern.capture(name).is_some(),
                FetchRefspec::Map { .. } => false,
            })
        };
        if excluded(source) {
            return None;
        }
        let mappings = || {
            specs.iter().filter_map(|spec| match spec {
                FetchRefspec::Map {
                    source,
                    destination,
                } => Some((source, destination)),
                FetchRefspec::Exclude(_) => None,
            })
        };
        let mut destinations = mappings().filter_map(|(from, to)| from.map_to(source, to));
        let destination = destinations.next()?;
        if destinations.any(|other| other != destination)
            || mappings()
                .filter_map(|(from, to)| to.map_to(&destination, from))
                .any(|other| other != source && !excluded(&other))
        {
            return None;
        }
        std::str::from_utf8(destination.strip_prefix(b"refs/remotes/")?)
            .ok()
            .map(str::to_owned)
    }
}

enum FetchRefspec {
    Map {
        source: RefPattern,
        destination: RefPattern,
    },
    Exclude(RefPattern),
}

impl FetchRefspec {
    fn parse(value: &[u8]) -> Option<Self> {
        // Git ref names may contain non-UTF-8 bytes. Match on bytes so a
        // non-UTF-8 source still competes for a UTF-8 destination.
        if let Some(source) = value.strip_prefix(b"^") {
            return Some(Self::Exclude(RefPattern::parse(source)));
        }
        let mut fields = value
            .strip_prefix(b"+")
            .unwrap_or(value)
            .splitn(2, |b| *b == b':');
        let source = RefPattern::parse(fields.next()?);
        let destination = fields.next()?;
        if destination.is_empty() {
            return None; // Fetches to FETCH_HEAD only.
        }
        let mut destination = RefPattern::parse(destination);
        // Git expands an exact `remotes/...` destination to `refs/remotes/...`.
        // Wildcard destinations are used verbatim.
        if destination.suffix.is_none() && destination.prefix.starts_with(b"remotes/") {
            destination.prefix.splice(..0, b"refs/".iter().copied());
        }
        Some(Self::Map {
            source,
            destination,
        })
    }
}

struct RefPattern {
    prefix: Vec<u8>,
    suffix: Option<Vec<u8>>,
}

impl RefPattern {
    fn parse(bytes: &[u8]) -> Self {
        let mut parts = bytes.splitn(2, |byte| *byte == b'*');
        Self {
            prefix: parts.next().unwrap_or_default().to_vec(),
            suffix: parts.next().map(<[u8]>::to_vec),
        }
    }

    fn capture<'name>(&self, name: &'name [u8]) -> Option<&'name [u8]> {
        match &self.suffix {
            Some(suffix) => name
                .strip_prefix(self.prefix.as_slice())?
                .strip_suffix(suffix.as_slice()),
            None => (name == self.prefix).then_some(b""),
        }
    }

    fn map_to(&self, name: &[u8], to: &Self) -> Option<Vec<u8>> {
        let capture = self.capture(name)?;
        Some(match &to.suffix {
            Some(suffix) => [to.prefix.as_slice(), capture, suffix.as_slice()].concat(),
            None => to.prefix.clone(),
        })
    }
}

/// The remote-tracking ref a new branch is cut from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BaseRef {
    /// The remote that owns the ref.
    pub(crate) remote: String,
    /// The target branch name on that remote.
    pub(crate) branch: String,
}

impl BaseRef {
    /// Returns the short remote-tracking ref name, for example `origin/main`.
    #[must_use]
    pub(crate) fn reference(&self) -> String {
        format!("{}/{}", self.remote, self.branch)
    }
}

/// The start point a genuinely new branch will be cut from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NewBranchBase {
    /// The commit the branch starts at.
    pub(crate) commit: String,
    /// The source whose identity must still match before creation.
    pub(crate) origin: StartOrigin,
    /// Git's captured output from an explicit `--fetch`, when one ran.
    pub(crate) fetch_output: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StartOrigin {
    InvokingHead,
    LocalBranch(String),
    RemoteTracking(BaseRef),
    Revision(String),
}

impl StartOrigin {
    pub(crate) fn reference(&self) -> String {
        match self {
            Self::InvokingHead => "HEAD".into(),
            Self::LocalBranch(branch) => format!("refs/heads/{branch}"),
            Self::RemoteTracking(base) => format!("refs/remotes/{}", base.reference()),
            Self::Revision(spec) => spec.clone(),
        }
    }
}

impl NewBranchBase {
    pub(crate) fn parent(&self) -> Option<&str> {
        match &self.origin {
            StartOrigin::LocalBranch(branch) => Some(branch),
            _ => None,
        }
    }

    pub(crate) fn base_ref(&self) -> Option<&BaseRef> {
        match &self.origin {
            StartOrigin::RemoteTracking(base) => Some(base),
            _ => None,
        }
    }
}

/// Fetches exactly the one base ref, leaving every other remote-tracking ref alone.
///
/// # Errors
/// Returns an error, including Git's captured output, when the fetch fails.
fn fetch_base_ref(cwd: &Path, base: &BaseRef) -> Result<String> {
    let refspec = format!(
        "+refs/heads/{branch}:refs/remotes/{remote}/{branch}",
        branch = base.branch,
        remote = base.remote,
    );
    let process = GitProcess::new(
        cwd,
        [
            "fetch",
            "--no-tags",
            "--no-prune",
            "--no-recurse-submodules",
            "--refmap=",
            "--",
            &base.remote,
            &refspec,
        ],
    );
    run_lifecycle_git(
        cwd,
        process,
        &format!("fetch of {}", base.reference()),
        LifecycleOutput::Captured,
    )
}

/// Publishes a branch with an ordinary fast-forward-safe push.
///
/// # Errors
/// Returns an error when Git rejects or cannot execute the push.
fn push(cwd: &Path, plan: &PushPlan, inherit: bool) -> Result<()> {
    let refspec = format!("{}:{}", plan.branch, plan.branch);
    if inherit {
        let output = if plan.set_upstream {
            GitProcess::new(cwd, ["push", "-u", &plan.remote, &refspec]).streamed()
        } else {
            GitProcess::new(cwd, ["push", &plan.remote, &refspec]).streamed()
        }
        .context("failed to start git push")?;
        if output.status.success() {
            Ok(())
        } else {
            bail!("git push failed with {}", output.status)
        }
    } else {
        let output = if plan.set_upstream {
            run_git(cwd, ["push", "-u", &plan.remote, &refspec])
        } else {
            run_git(cwd, ["push", &plan.remote, &refspec])
        }
        .context("failed to start git push")?;
        ensure_success(&output, "git push")
    }
}

/// Resolves the stable Git administrative directory for one worktree.
///
/// # Errors
///
/// Returns an error when Git cannot resolve the worktree's administrative directory.
fn worktree_identity(cwd: &Path) -> Result<PathBuf> {
    let git_dir = git_path_stdout(cwd, ["rev-parse", "--path-format=absolute", "--git-dir"])
        .context("failed to resolve the worktree's Git administrative directory")?;
    canonical_or_normalized(&git_dir)
}

fn head_commit_observed(cwd: &Path) -> Result<String> {
    git_stdout(cwd, ["rev-parse", "--verify", "HEAD"])
        .context("failed to resolve the invoking worktree's HEAD")
}

fn branch_commit_observed(cwd: &Path, branch: &str) -> Result<String> {
    git_stdout(
        cwd,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{branch}^{{commit}}"),
        ],
    )
    .with_context(|| format!("failed to resolve branch {branch:?}"))
}

/// Runs a lifecycle Git operation with one stdin and editor policy.
///
/// Output is always captured for the final diagnostic outcome. Displayed runs
/// additionally relay it to stderr while the child is active. Both modes inherit
/// stdin and neutralize `GIT_EDITOR`, so presentation cannot change whether Git
/// reads input or opens an editor. Continuation therefore reuses the commit
/// message Git already recorded.
fn run_lifecycle_git(
    cwd: &Path,
    process: GitProcess,
    operation: &str,
    output: LifecycleOutput,
) -> Result<String> {
    let process = process.suppress_editor();
    let execution = match output {
        LifecycleOutput::Captured => process
            .captured_inheriting_stdin()
            .map_err(anyhow::Error::from),
        LifecycleOutput::Displayed => process.streamed(),
    }
    .with_context(|| {
        format!(
            "failed to start git {operation} in repository {}",
            cwd.display()
        )
    })?;
    let transcript = combined_output(&execution);
    if execution.status.success() {
        return Ok(transcript);
    }
    if transcript.is_empty() || output == LifecycleOutput::Displayed {
        bail!(
            "git {operation} failed with {} in repository {}",
            execution.status,
            cwd.display()
        );
    }
    bail!(
        "git {operation} failed with {} in repository {}\n{transcript}",
        execution.status,
        cwd.display()
    );
}

/// Joins a captured command's streams into one stable transcript.
///
/// Git redraws counters such as `Rebasing (1/3)` with carriage returns, which a
/// pipe preserves verbatim. Only each line's final revision survives, so the
/// transcript reads the way it would have on a terminal.
fn combined_output(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    [stdout.trim_end(), stderr.trim_end()]
        .into_iter()
        .filter(|stream| !stream.is_empty())
        .flat_map(|stream| stream.lines())
        .map(|line| {
            let line = line.trim_end_matches('\r');
            line.rsplit('\r').next().unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn restack_action(id: &str) -> String {
    format!("pando restack {id}")
}

fn restack_sequence_matches(
    cwd: &Path,
    state: &Path,
    proof: &RestackProof<'_>,
    observed_head: &str,
) -> bool {
    let (Some(done), Some(todo)) = (
        read_restack_picks(&state.join("done")),
        read_restack_picks(&state.join("git-rebase-todo")),
    ) else {
        return false;
    };
    let Ok(expected) = git_stdout(
        cwd,
        [
            "rev-list",
            "--reverse",
            "--topo-order",
            "--no-merges",
            &format!("{}..{}", proof.upstream, proof.original_tip),
            "--",
        ],
    ) else {
        return false;
    };
    // The pinned upstream is an ancestor of the original topic, so Git's
    // ordinary flat replay is exactly this ordered range of non-merge commits.
    let expected: Vec<_> = expected.lines().collect();
    if done.is_empty()
        || done.len() + todo.len() != expected.len()
        || !restack_picks_match(cwd, done.iter().chain(&todo), &expected)
    {
        return false;
    }
    // Git moves the conflicted pick into `done` before attempting it. Neither
    // the remaining todo nor `done` alone identifies that exact boundary.
    let (completed, stopped) = expected.split_at(done.len() - 1);
    fs::read_to_string(state.join("stopped-sha")).is_ok_and(|sha| sha.trim() == stopped[0])
        && branch_commit_observed(cwd, "REBASE_HEAD").is_ok_and(|sha| sha == stopped[0])
        && restack_progress_matches(cwd, state, completed, proof.target_tip, observed_head)
}

fn read_restack_picks(path: &Path) -> Option<Vec<String>> {
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    // Subjects can be non-UTF-8 and are not part of an instruction's identity.
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(|line| line.trim_start_matches([' ', '\t']))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut words = line.split([' ', '\t']).filter(|word| !word.is_empty());
            if !matches!(words.next(), Some("pick" | "p")) {
                return None;
            }
            let oid = words.next()?;
            (oid.len() >= 4 && oid.bytes().all(|byte| byte.is_ascii_hexdigit()))
                .then(|| oid.to_ascii_lowercase())
        })
        .collect()
}

fn restack_picks_match<'a>(
    cwd: &Path,
    picks: impl Iterator<Item = &'a String>,
    expected: &[&str],
) -> bool {
    let (mut abbreviated, mut full) = (String::new(), Vec::new());
    for (pick, oid) in picks.zip(expected.iter().copied()) {
        if pick == oid {
            continue;
        }
        if !oid.starts_with(pick) {
            return false;
        }
        abbreviated.push_str(pick);
        abbreviated.push('\n');
        full.push(oid);
    }
    if full.is_empty() {
        return true;
    }
    // A short prefix that fits the expected commit might also resolve to
    // another object. Ask Git to resolve all abbreviations in one batch.
    GitProcess::new(
        cwd,
        [
            "-c",
            "core.warnAmbiguousRefs=true",
            "cat-file",
            "--batch-check=%(objectname)",
        ],
    )
    .piped(
        abbreviated.into_bytes(),
        &PipedContexts {
            start: "failed to start git cat-file for restack picks",
            open_input: "failed to open git cat-file input",
            write_input: "failed to write git cat-file input",
            writer_panicked: "git cat-file input writer panicked",
            await_output: "failed to read git cat-file output",
        },
    )
    .is_ok_and(|output| {
        output.status.success()
            && output.stderr.is_empty()
            && String::from_utf8_lossy(&output.stdout).lines().eq(full)
    })
}

fn restack_progress_matches(
    cwd: &Path,
    state: &Path,
    completed: &[&str],
    target_tip: &str,
    head: &str,
) -> bool {
    let rewritten = match fs::read_to_string(state.join("rewritten-list")) {
        Ok(rewritten) => rewritten,
        Err(error) if error.kind() == io::ErrorKind::NotFound && completed.is_empty() => {
            String::new()
        }
        Err(_) => return false,
    };
    if completed.is_empty() {
        return head == target_tip && rewritten.is_empty();
    }
    let Ok(history) = git_stdout(
        cwd,
        [
            "rev-list",
            "--reverse",
            "--first-parent",
            "--parents",
            &format!("{target_tip}..{head}"),
            "--",
        ],
    ) else {
        return false;
    };
    let mut rewrites = rewritten.lines();
    let mut commits = history.lines();
    let mut previous = target_tip;
    // Each completed pick must produce the next commit on HEAD's chain.
    // A skip or a drop by an older restack is not proof.
    for &original in completed {
        let Some(((old, new), (commit, parent))) = rewrites
            .next()
            .and_then(|line| line.split_once(' '))
            .zip(commits.next().and_then(|line| line.split_once(' ')))
        else {
            return false;
        };
        if old != original || new != commit || parent != previous {
            return false;
        }
        previous = commit;
    }
    previous == head && rewrites.next().is_none() && commits.next().is_none()
}

fn latest_reflog_matches(
    cwd: &Path,
    reference: &str,
    commit: &str,
    matches: impl FnOnce(&str) -> bool,
) -> bool {
    reflog_excerpt(cwd, reference, "-1", "--format=%H%x00%gs").is_some_and(|entry| {
        entry
            .split_once('\0')
            .is_some_and(|(oid, message)| oid == commit && matches(message))
    })
}

fn reflog_excerpt(cwd: &Path, reference: &str, limit: &str, format: &str) -> Option<String> {
    git_stdout(
        cwd,
        [
            "reflog",
            "show",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--date=raw",
            limit,
            format,
            reference,
            "--",
        ],
    )
    .ok()
}

pub(crate) struct ChildReplayCut<'a> {
    pub(crate) head: &'a str,
    pub(crate) recorded: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub(crate) struct RecordedCutAncestry {
    pub(crate) in_proposed: bool,
    pub(crate) in_child: bool,
}

fn observe_child_cuts(
    graph: &str,
    proposed: &str,
    children: &[ChildReplayCut<'_>],
) -> Vec<Option<RecordedCutAncestry>> {
    fn parse(line: &str) -> (&str, &str) {
        line.split_once(' ').unwrap_or((line, ""))
    }
    // Git's topological order puts every child before all of its parents.
    let mut proposed_ancestors = HashSet::from([proposed]);
    let mut parents = HashMap::new();
    for (oid, links) in graph.lines().map(parse) {
        parents.insert(oid, links);
        if proposed_ancestors.contains(oid) {
            proposed_ancestors.extend(links.split_whitespace());
        }
    }
    let mut proposed_descendants = HashSet::from([proposed]);
    for (oid, links) in graph.lines().rev().map(parse) {
        if links
            .split_whitespace()
            .any(|parent| proposed_descendants.contains(parent))
        {
            proposed_descendants.insert(oid);
        }
    }
    let mut divergent = HashMap::new();
    children
        .iter()
        .map(|child| {
            if child.recorded == Some(proposed) || !proposed_descendants.contains(child.head) {
                return None;
            }
            let in_proposed = child
                .recorded
                .is_some_and(|cut| proposed_ancestors.contains(cut));
            let in_child = in_proposed
                || child.recorded.is_some_and(|cut| {
                    // Missing/pruned objects lie outside the observed history. Search
                    // only the part of this child's history outside the proposed cut.
                    parents.contains_key(cut)
                        && *divergent.entry((child.head, cut)).or_insert_with(|| {
                            let mut pending = vec![child.head];
                            let mut visited = HashSet::new();
                            while let Some(oid) = pending.pop() {
                                if oid == cut {
                                    return true;
                                }
                                if !proposed_ancestors.contains(oid) && visited.insert(oid) {
                                    if let Some(links) = parents.get(oid) {
                                        pending.extend(links.split_whitespace());
                                    }
                                }
                            }
                            false
                        })
                });
            Some(RecordedCutAncestry {
                in_proposed,
                in_child,
            })
        })
        .collect()
}

fn ancestry_observed(cwd: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    let output = run_git(cwd, ["merge-base", "--is-ancestor", ancestor, descendant])
        .context("failed to inspect commit ancestry")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git merge-base --is-ancestor failed: {}",
            stderr_detail(&output)
        ),
    }
}

fn staged_changes_present(cwd: &Path) -> Result<bool> {
    let output = run_git(cwd, ["diff", "--cached", "--quiet"])
        .context("failed to inspect staged changes")?;
    match output.status.code() {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!(
            "git diff --cached --quiet failed: {}",
            stderr_detail(&output)
        ),
    }
}

fn staged_patch(cwd: &Path, target: Option<&str>) -> Result<String> {
    match target {
        Some(target) => git_stdout(
            cwd,
            [
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
                target,
            ],
        ),
        None => git_stdout(
            cwd,
            [
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
            ],
        ),
    }
}

fn staged_statistics(cwd: &Path, target: Option<&str>) -> Result<String> {
    match target {
        Some(target) => git_stdout(
            cwd,
            [
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
                "--stat",
                target,
            ],
        ),
        None => git_stdout(
            cwd,
            [
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
                "--stat",
            ],
        ),
    }
}

fn range_commit_count(cwd: &Path, ancestor: &str, descendant: &str) -> Result<usize> {
    let range = format!("{ancestor}..{descendant}");
    git_stdout(cwd, ["rev-list", "--count", &range])
        .with_context(|| format!("failed to count commits in {range}"))?
        .trim()
        .parse()
        .with_context(|| format!("git rev-list --count {range} returned a non-numeric count"))
}

fn range_commit_messages(cwd: &Path, ancestor: &str, descendant: &str) -> Result<Vec<String>> {
    let range = format!("{ancestor}..{descendant}");
    // %x00 terminates each record so a multi-line body cannot be mistaken for
    // a record boundary the way a newline separator would be.
    let raw = git_stdout(cwd, ["log", "--reverse", "--format=%B%x00", &range])
        .with_context(|| format!("failed to read commit messages in {range}"))?;
    Ok(raw
        .split('\0')
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_owned)
        .collect())
}

fn range_patch(
    cwd: &Path,
    ancestor: &str,
    descendant: &str,
    extra: Option<&str>,
) -> Result<String> {
    stable_diff(cwd, &format!("{ancestor}..{descendant}"), extra)
}

fn stable_diff(cwd: &Path, range: &str, extra: Option<&str>) -> Result<String> {
    let output = run_git(
        cwd,
        [
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            extra.unwrap_or("--patch"),
            range,
        ],
    )
    .with_context(|| format!("failed to diff {range}"))?;
    if !output.status.success() {
        bail!("git diff {range} failed: {}", stderr_detail(&output));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Moves the current branch to `commit` while leaving the index and worktree alone.
///
/// This is how a squash collapses history: the tree is already correct, so only
/// the branch pointer moves and every change becomes staged.
///
/// # Errors
///
/// Returns an error when Git cannot move the branch.
/// Creates a commit from the current index, returning Git's captured output.
///
/// Unlike [`commit`], the message arrives on stdin rather than the command
/// line, so an arbitrarily long generated body cannot run into `ARG_MAX`.
///
/// # Errors
///
/// Returns an error when Git cannot create the commit.
///
/// # Panics
///
/// Panics if the child's piped stdin is unavailable, which cannot happen for a
/// process spawned with `Stdio::piped`.
fn commit_message_stdin_impl(cwd: &Path, message: &str) -> Result<String> {
    let output = GitProcess::new(cwd, ["commit", "--cleanup=verbatim", "--file", "-"])
        .suppress_editor()
        .piped(
            message.as_bytes().to_vec(),
            &PipedContexts {
                start: "failed to start git commit",
                open_input: "failed to open git commit input",
                write_input: "failed to send the commit message to git commit",
                writer_panicked: "git commit input writer panicked",
                await_output: "failed to await git commit",
            },
        )?;
    let transcript = combined_output(&output);
    if output.status.success() {
        return Ok(transcript);
    }
    if transcript.is_empty() {
        bail!("git commit failed with {}", output.status);
    }
    bail!("git commit failed with {}\n{transcript}", output.status)
}

fn recent_subjects_observed(cwd: &Path) -> Result<Vec<String>> {
    let output =
        run_git(cwd, ["log", "-10", "--format=%s"]).context("failed to read recent commits")?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect());
    }
    let verify = run_git(cwd, ["rev-parse", "--verify", "HEAD"])?;
    if !verify.status.success() {
        return Ok(Vec::new());
    }
    bail!("git log failed: {}", stderr_detail(&output))
}

/// Commits using the supplied message while streaming Git and hook output.
///
/// # Errors
///
/// Returns an error when Git cannot create the commit.
fn commit_impl(cwd: &Path, message: &str) -> Result<()> {
    let output = GitProcess::new(cwd, ["commit", "-m", message])
        .streamed_ephemeral()
        .context("failed to start git commit")?;
    if output.status.success() {
        Ok(())
    } else {
        bail!("git commit failed with {}", output.status)
    }
}

fn status_observed(cwd: &Path) -> Result<StatusSnapshot> {
    let output = GitProcess::new(cwd, ["status", "--porcelain=v1", "-z"])
        .captured()
        .context("failed to start git status")?;
    if !output.status.success() {
        bail!("git status failed");
    }
    parse_status_porcelain(&output.stdout)
}

fn parse_status_porcelain(raw: &[u8]) -> Result<StatusSnapshot> {
    let mut records = raw.split(|byte| *byte == 0).peekable();
    let mut entries = Vec::new();
    while let Some(record) = records.next() {
        if record.is_empty() {
            if records.peek().is_none() {
                break;
            }
            bail!("git status returned an empty porcelain record");
        }
        if record.len() < 4 || record[2] != b' ' {
            bail!("git status returned a malformed porcelain record");
        }
        let code = [record[0], record[1]];
        let original_path = if code.into_iter().any(|byte| matches!(byte, b'R' | b'C')) {
            let path = records
                .next()
                .filter(|path| !path.is_empty())
                .context("git status omitted the original path for a rename or copy")?;
            Some(OsString::from_vec(path.to_vec()))
        } else {
            None
        };
        entries.push(StatusEntry {
            code,
            path: OsString::from_vec(record[3..].to_vec()),
            original_path,
        });
    }
    Ok(StatusSnapshot { entries })
}

/// Reports whether Git ignores an existing, untracked path.
///
/// # Errors
///
/// Returns an error when Git cannot inspect ignore rules.
fn is_ignored(cwd: &Path, path: &Path) -> Result<bool> {
    check_ignored(cwd, path, false)
}

/// Reports whether Git would ignore a path that may not exist yet.
///
/// # Errors
///
/// Returns an error when Git cannot inspect ignore rules.
fn would_be_ignored(cwd: &Path, path: &Path) -> Result<bool> {
    check_ignored(cwd, path, true)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct IncludedPath {
    pub(crate) path: PathBuf,
    pub(crate) directory: bool,
}

fn included_candidates<'a>(cwd: &Path, listing: &'a [u8]) -> Vec<(&'a [u8], bool)> {
    let candidates: Vec<(&[u8], bool)> = listing
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let directory = entry.ends_with(b"/");
            let path = entry.strip_suffix(b"/").unwrap_or(entry);
            let contains_git = directory && cwd.join(OsStr::from_bytes(path)).join(".git").exists();
            let contains_git_component = path
                .split(|byte| *byte == b'/')
                .any(|component| component == b".git");
            (!contains_git_component && !contains_git).then_some((path, directory))
        })
        .collect();
    let roots: Vec<Vec<u8>> = candidates
        .iter()
        .filter(|(_, directory)| *directory)
        .map(|(path, _)| path.to_vec())
        .collect();
    let mut candidates: Vec<_> = candidates
        .into_iter()
        .filter(|(path, directory)| {
            !roots.iter().any(|root| {
                path.starts_with(root)
                    && path.get(root.len()) == Some(&b'/')
                    && (*directory || root.as_slice() != *path)
            })
        })
        .collect();
    candidates.sort_by(|left, right| left.0.cmp(right.0).then_with(|| right.1.cmp(&left.1)));
    candidates.dedup_by(|left, right| left.0 == right.0);
    candidates
}

fn included_ignored_files(cwd: &Path, include_file: &Path) -> Result<Vec<IncludedPath>> {
    let listing = GitProcess::new(
        cwd,
        [
            OsStr::new("ls-files"),
            OsStr::new("-z"),
            OsStr::new("--others"),
            OsStr::new("--ignored"),
            OsStr::new("--directory"),
            OsStr::new("--exclude-from"),
            include_file.as_os_str(),
        ],
    )
    .captured()
    .context("failed to list files selected by the include file")?;
    ensure_success(&listing, "git ls-files")?;
    let candidates = included_candidates(cwd, &listing.stdout);
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let files: Vec<_> = candidates
        .iter()
        .filter(|(_, directory)| !directory)
        .map(|(path, _)| *path)
        .collect();
    let ignored_files = ignored_include_files(cwd, &files)?;
    let mut selected: Vec<(Vec<u8>, bool)> = candidates
        .iter()
        .filter(|(path, directory)| !directory && ignored_files.contains(*path))
        .map(|(path, _)| (path.to_vec(), false))
        .collect();
    let directories: Vec<_> = candidates
        .iter()
        .filter(|(_, directory)| *directory)
        .map(|(path, _)| *path)
        .collect();
    selected.extend(classify_include_directories(
        cwd,
        include_file,
        &directories,
    )?);
    selected.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| right.1.cmp(&left.1)));
    selected.dedup_by(|left, right| left.0 == right.0);
    Ok(selected
        .into_iter()
        .map(|(path, directory)| IncludedPath {
            path: PathBuf::from(OsString::from_vec(path)),
            directory,
        })
        .collect())
}

fn ignored_include_files(cwd: &Path, files: &[&[u8]]) -> Result<BTreeSet<Vec<u8>>> {
    if files.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut input = Vec::new();
    for path in files {
        input.extend_from_slice(path);
        input.push(0);
    }
    let output = GitProcess::new(cwd, ["check-ignore", "-z", "--stdin"]).piped(
        input,
        &PipedContexts {
            start: "failed to start git check-ignore",
            open_input: "failed to open git check-ignore input",
            write_input: "failed to write git check-ignore input",
            writer_panicked: "git check-ignore input writer panicked",
            await_output: "failed to read git check-ignore output",
        },
    )?;
    match output.status.code() {
        Some(0) => Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(<[u8]>::to_vec)
            .collect()),
        Some(1) => Ok(BTreeSet::new()),
        _ => bail!("git check-ignore failed: {}", stderr_detail(&output)),
    }
}

fn classify_include_directories(
    cwd: &Path,
    include_file: &Path,
    directories: &[&[u8]],
) -> Result<Vec<(Vec<u8>, bool)>> {
    let ignored_directories = ignored_include_directories(cwd, directories)?;
    let ignored_candidates: Vec<_> = directories
        .iter()
        .filter(|path| {
            let mut path_with_slash = path.to_vec();
            path_with_slash.push(b'/');
            ignored_directories.contains(&path_with_slash)
        })
        .copied()
        .collect();
    let not_ignored_as_units = include_directory_contents(cwd, &ignored_candidates)?;
    let mut selected: Vec<_> = ignored_candidates
        .iter()
        .filter(|path| !not_ignored_as_units.contains(**path))
        .map(|path| (path.to_vec(), true))
        .collect();
    let fallback: Vec<_> = directories
        .iter()
        .filter(|path| {
            let mut path_with_slash = path.to_vec();
            path_with_slash.push(b'/');
            !ignored_directories.contains(&path_with_slash) || not_ignored_as_units.contains(**path)
        })
        .copied()
        .collect();
    for batch in fallback.chunks(32) {
        let mut args = vec![
            OsString::from("ls-files"),
            OsString::from("-z"),
            OsString::from("--others"),
            OsString::from("--ignored"),
            OsString::from("--exclude-from"),
            include_file.as_os_str().to_owned(),
            OsString::from("--"),
        ];
        for candidate in batch {
            let mut pathspec = b":(literal)".to_vec();
            pathspec.extend_from_slice(candidate);
            args.push(OsString::from_vec(pathspec));
        }
        let output = GitProcess::new(cwd, args)
            .captured()
            .context("failed to list selected files in nonignored directories")?;
        ensure_success(&output, "git ls-files")?;
        let files: Vec<Vec<u8>> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty() && !entry.ends_with(b"/"))
            .filter(|entry| {
                !entry
                    .split(|byte| *byte == b'/')
                    .any(|component| component == b".git")
            })
            .map(<[u8]>::to_vec)
            .collect();
        let file_refs: Vec<_> = files.iter().map(Vec::as_slice).collect();
        let actually_ignored = ignored_include_files(cwd, &file_refs)?;
        selected.extend(
            files
                .into_iter()
                .filter(|path| actually_ignored.contains(path))
                .map(|path| (path, false)),
        );
    }
    Ok(selected)
}

fn include_directory_contents(cwd: &Path, directories: &[&[u8]]) -> Result<BTreeSet<Vec<u8>>> {
    let mut not_ignored_as_units = BTreeSet::new();
    for batch in directories.chunks(32) {
        let mut args = vec![
            OsString::from("ls-files"),
            OsString::from("-z"),
            OsString::from("--cached"),
            OsString::from("--others"),
            OsString::from("--exclude-standard"),
            OsString::from("--directory"),
            OsString::from("--"),
        ];
        for candidate in batch {
            let mut pathspec = b":(literal)".to_vec();
            pathspec.extend_from_slice(candidate);
            args.push(OsString::from_vec(pathspec));
        }
        let output = GitProcess::new(cwd, args)
            .captured()
            .context("failed to check whether selected directories are wholly ignored")?;
        ensure_success(&output, "git ls-files")?;
        for entry in output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
        {
            let path = entry.strip_suffix(b"/").unwrap_or(entry);
            for candidate in batch {
                let mut candidate_prefix = candidate.to_vec();
                candidate_prefix.push(b'/');
                let mut path_prefix = path.to_vec();
                path_prefix.push(b'/');
                if path == *candidate
                    || path.starts_with(&candidate_prefix)
                    || candidate.starts_with(&path_prefix)
                {
                    not_ignored_as_units.insert(candidate.to_vec());
                }
            }
        }
    }
    Ok(not_ignored_as_units)
}

fn ignored_include_directories(cwd: &Path, directories: &[&[u8]]) -> Result<BTreeSet<Vec<u8>>> {
    if directories.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut input = Vec::new();
    for path in directories {
        input.extend_from_slice(path);
        input.extend_from_slice(b"/\0");
    }
    let output = GitProcess::new(cwd, ["check-ignore", "-z", "--stdin"]).piped(
        input,
        &PipedContexts {
            start: "failed to start git check-ignore for directories",
            open_input: "failed to open git check-ignore directory input",
            write_input: "failed to write git check-ignore directory input",
            writer_panicked: "git check-ignore directory input writer panicked",
            await_output: "failed to read git check-ignore directory output",
        },
    )?;
    match output.status.code() {
        Some(0) => Ok(output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .map(<[u8]>::to_vec)
            .collect()),
        Some(1) => Ok(BTreeSet::new()),
        _ => bail!(
            "git check-ignore failed for selected directories: {}",
            stderr_detail(&output)
        ),
    }
}

fn check_ignored(cwd: &Path, path: &Path, no_index: bool) -> Result<bool> {
    let mut args = vec![OsStr::new("check-ignore"), OsStr::new("--quiet")];
    if no_index {
        args.push(OsStr::new("--no-index"));
    }
    args.push(path.as_os_str());
    let output = GitProcess::new(cwd, args)
        .captured()
        .context("failed to ask Git whether the path is ignored")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "git check-ignore failed for {}: {}",
            path.display(),
            stderr_detail(&output)
        ),
    }
}

fn run_worktree_add(cwd: &Path, args: Vec<&OsStr>, branch: &str, destination: &Path) -> Result<()> {
    let output = GitProcess::new(cwd, args).captured().with_context(|| {
        format!(
            "failed to start Git while creating worktree for {branch:?} at {}",
            destination.display()
        )
    })?;
    if output.status.success() {
        Ok(())
    } else {
        bail!(
            "Git failed to create worktree for {branch:?} at {}: {}",
            destination.display(),
            stderr_detail(&output)
        )
    }
}

fn open_stderr() -> Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .open("/dev/stderr")
        .map_err(Into::into)
}

fn relay_git_output(
    mut output: fs::File,
    receiver: &mpsc::Receiver<Vec<u8>>,
    terminal_width: Option<usize>,
) -> RelayResult {
    let mut writable = true;
    let mut layout = terminal_width.map(TerminalLayout::new);
    while let Ok(bytes) = receiver.recv() {
        if let Some(layout) = layout.as_mut() {
            layout.observe(&bytes);
        }
        if writable
            && output
                .write_all(&bytes)
                .and_then(|()| output.flush())
                .is_err()
        {
            writable = false;
        }
    }
    let (rows, ends_with_newline) = layout.map_or((0, false), TerminalLayout::finish);
    RelayResult {
        rows,
        ends_with_newline,
        writable,
    }
}

fn clear_relayed_output(relay: &RelayResult) {
    if !relay.writable || relay.rows == 0 {
        return;
    }
    let terminal = console::Term::stderr();
    if relay.ends_with_newline {
        let _ = terminal.clear_last_lines(relay.rows);
    } else if terminal.clear_line().is_ok() {
        let _ = terminal.clear_last_lines(relay.rows.saturating_sub(1));
    }
}

fn terminal_rows_for_line(line: &[u8], width: usize) -> usize {
    if line.is_empty() {
        return 1;
    }
    let mut rows = 1usize;
    let mut column = 0usize;
    for segment in line.split(|byte| *byte == b'\r') {
        let text = String::from_utf8_lossy(segment);
        let segment_width = console::measure_text_width(&text);
        if segment_width == 0 {
            continue;
        }
        let occupied = column.saturating_add(segment_width);
        rows = rows.max(occupied.saturating_add(width - 1) / width);
        column = occupied % width;
    }
    rows
}

fn capture_git_stream(
    mut stream: impl Read,
    mut relay: Option<SyncSender<Vec<u8>>>,
) -> io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        if relay
            .as_ref()
            .is_some_and(|output| output.send(buffer[..count].to_vec()).is_err())
        {
            relay = None;
        }
        captured.extend_from_slice(&buffer[..count]);
    }
    Ok(captured)
}

fn git_stdout<const N: usize>(cwd: &Path, args: [&str; N]) -> Result<String> {
    let operation = format!("git {}", args.join(" "));
    let output = run_git(cwd, args).with_context(|| format!("failed to start {operation}"))?;
    ensure_success(&output, &operation)?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_path_stdout<const N: usize>(cwd: &Path, args: [&str; N]) -> Result<PathBuf> {
    let operation = format!("git {}", args.join(" "));
    let output = run_git(cwd, args).with_context(|| format!("failed to start {operation}"))?;
    ensure_success(&output, &operation)?;
    let mut bytes = output.stdout;
    if bytes.pop() != Some(b'\n') {
        bail!("{operation} returned a path without a record terminator");
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn current_record(worktrees: &[Worktree], cwd: &Path) -> Option<usize> {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    worktrees
        .iter()
        .enumerate()
        .filter_map(|(index, worktree)| {
            let path = worktree
                .path
                .canonicalize()
                .unwrap_or_else(|_| worktree.path.clone());
            cwd.starts_with(&path)
                .then(|| (index, path.components().count()))
        })
        .max_by_key(|(_, depth)| *depth)
        .map(|(index, _)| index)
}

fn inspect_accessibility(worktree: &Worktree) -> Option<Condition> {
    if worktree.is_bare() {
        return Some(Condition::Clean);
    }
    match fs::metadata(&worktree.path) {
        Ok(metadata) if metadata.is_dir() => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Condition::Missing),
        Ok(_) | Err(_) => Some(Condition::Inaccessible),
    }
}

fn inspect_condition(worktree: &Worktree) -> Condition {
    if let Some(condition) = inspect_accessibility(worktree) {
        return condition;
    }

    match run_git(
        &worktree.path,
        ["status", "--porcelain", "--untracked-files=normal"],
    ) {
        Ok(output) if output.status.success() && output.stdout.is_empty() => Condition::Clean,
        Ok(output) if output.status.success() => Condition::Dirty,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Condition::Missing,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            Condition::Inaccessible
        }
        Ok(_) | Err(_) => Condition::Unknown,
    }
}

fn run_git<const N: usize>(cwd: &Path, args: [&str; N]) -> std::io::Result<Output> {
    GitProcess::new(cwd, args).captured()
}

fn stderr_detail(output: &Output) -> String {
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if detail.is_empty() {
        output.status.to_string()
    } else {
        detail
    }
}

fn ensure_success(output: &Output, operation: &str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    bail!("{operation} failed: {}", stderr_detail(output));
}

/// Canonicalizes the longest existing path prefix while preserving missing suffixes.
///
/// # Errors
///
/// Returns an error when no existing ancestor or canonical path can be resolved.
fn canonical_or_normalized(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return path.canonicalize().map_err(Into::into);
    }
    let mut missing = Vec::<OsString>::new();
    let mut ancestor = path;
    while !ancestor.exists() {
        let name = ancestor
            .file_name()
            .context("configured path has no existing ancestor")?;
        missing.push(name.to_os_string());
        ancestor = ancestor
            .parent()
            .context("configured path has no existing ancestor")?;
    }
    let mut normalized = ancestor.canonicalize()?;
    for component in missing.iter().rev() {
        normalized.push(component);
    }
    Ok(normalized)
}

/// Parses NUL-delimited `git worktree list --porcelain -z` output.
///
/// # Errors
///
/// Returns an error for malformed or empty Git output.
fn parse_porcelain(bytes: &[u8]) -> Result<Vec<Worktree>> {
    let mut records = Vec::new();
    let mut current: Option<Worktree> = None;

    for field in bytes.split(|byte| *byte == 0) {
        if field.is_empty() {
            if let Some(record) = current.take() {
                records.push(record);
            }
            continue;
        }
        if let Some(path) = field.strip_prefix(b"worktree ") {
            if let Some(record) = current.take() {
                records.push(record);
            }
            current = Some(Worktree {
                path: PathBuf::from(OsString::from_vec(path.to_vec())),
                head: None,
                last_commit_at: None,
                kind: WorktreeKind::Unknown,
                locked: None,
                prunable: None,
                current: false,
                condition: Condition::Unknown,
            });
            continue;
        }
        let Some(record) = current.as_mut() else {
            bail!("invalid Git worktree output: attribute before worktree record");
        };
        if let Some(value) = field.strip_prefix(b"HEAD ") {
            record.head = Some(String::from_utf8_lossy(value).into_owned());
        } else if let Some(value) = field.strip_prefix(b"branch ") {
            let branch = String::from_utf8_lossy(value);
            record.kind = WorktreeKind::Branch(
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&branch)
                    .to_owned(),
            );
        } else if field == b"detached" {
            record.kind = WorktreeKind::Detached;
        } else if field == b"bare" {
            record.kind = WorktreeKind::Bare;
        } else if field == b"locked" {
            record.locked = Some(String::new());
        } else if let Some(value) = field.strip_prefix(b"locked ") {
            record.locked = Some(String::from_utf8_lossy(value).into_owned());
        } else if field == b"prunable" {
            record.prunable = Some(String::new());
        } else if let Some(value) = field.strip_prefix(b"prunable ") {
            record.prunable = Some(String::from_utf8_lossy(value).into_owned());
        }
    }
    if let Some(record) = current {
        records.push(record);
    }
    if records.is_empty() {
        bail!("Git returned no worktree records");
    }
    Ok(records)
}

#[cfg(test)]
pub(crate) fn initialize_test_repository_with_commit(cwd: &Path) -> Result<()> {
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.name", "Pando Test"][..],
        &["config", "user.email", "pando@example.invalid"][..],
        &["config", "commit.gpgsign", "false"][..],
    ] {
        let output = GitProcess::new(cwd, args)
            .captured()
            .context("failed to initialize test Git repository")?;
        if !output.status.success() {
            bail!(
                "failed to initialize test Git repository: {}",
                stderr_detail(&output)
            );
        }
    }

    fs::write(cwd.join("tracked"), "topic\n").context("failed to write test repository fixture")?;
    for args in [&["add", "tracked"][..], &["commit", "-m", "topic"][..]] {
        let output = GitProcess::new(cwd, args)
            .captured()
            .context("failed to create test Git commit")?;
        if !output.status.success() {
            bail!(
                "failed to create test Git commit: {}",
                stderr_detail(&output)
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, os::unix::ffi::OsStrExt};

    use super::{
        TerminalLayout, parse_branch_parents, parse_branch_refs, parse_commit_batch,
        parse_committer_timestamp, parse_completion_branch_names, parse_porcelain,
        parse_remote_branch_refs, parse_status_porcelain, terminal_rows_for_line,
    };
    use crate::WorktreeKind;

    #[test]
    fn terminal_layout_counts_wrapping_and_carriage_returns() {
        assert_eq!(terminal_rows_for_line(b"1234", 4), 1);
        assert_eq!(terminal_rows_for_line(b"12345", 4), 2);
        assert_eq!(terminal_rows_for_line(b"1234\r1", 4), 1);

        let mut layout = TerminalLayout::new(4);
        layout.observe(b"12345\n12\r34");
        assert_eq!(layout.finish(), (3, false));
    }

    #[test]
    fn parses_branch_parents_with_dotted_names_and_half_written_records() {
        let sha1 = "1234567890abcdef1234567890abcdef12345678";
        let sha256 = "a".repeat(64);
        let input = format!(
            concat!(
                "branch.Team/topic.v2.pando-parent-tip\n{0}\0",
                "branch.Team/topic.v2.pando-parent\nstack/api.v1\0",
                "branch.tip-only.pando-parent-tip\n{0}\0",
                "branch.parent-only.pando-parent\nmain\0",
                "branch.bad-tip.pando-parent\nmain\0",
                "branch.bad-tip.pando-parent-tip\nnot-an-oid\0",
                "branch.valueless.pando-parent\0",
                "branch.mixed-order.pando-parent\nold\0",
                "branch.mixed-order.pando-parent-tip\n{1}\0",
                "branch.mixed-order.pando-parent\nnew\0",
            ),
            sha1, sha256
        );
        let mut bytes = input.into_bytes();
        bytes.extend_from_slice(b"branch.non-utf8-parent.pando-parent\n\xff\0");
        let parents = parse_branch_parents(&bytes);
        assert_eq!(parents.len(), 6);
        assert_eq!(parents["Team/topic.v2"].branch, "stack/api.v1");
        assert_eq!(parents["Team/topic.v2"].tip.as_deref(), Some(sha1));
        assert!(!parents.contains_key("tip-only"));
        assert_eq!(parents["parent-only"].branch, "main");
        assert_eq!(parents["parent-only"].tip, None);
        assert_eq!(parents["bad-tip"].tip, None);
        assert_eq!(parents["valueless"].branch, "");
        assert_eq!(parents["non-utf8-parent"].branch, "");
        assert_eq!(parents["mixed-order"].branch, "new");
        assert_eq!(parents["mixed-order"].tip.as_deref(), Some(sha256.as_str()));
    }

    #[test]
    fn parses_nul_delimited_branch_refs() {
        let input = b"aaaa\0feature/a\0fork/team\0\nbbbb\0main\0.\0\ncccc\0trunk\0\0\n";

        let (records, excluded) = parse_branch_refs(input);

        assert_eq!(excluded, Vec::<String>::new());
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].branch, "feature/a");
        assert_eq!(records[0].head, "aaaa");
        assert_eq!(
            records[0].upstream,
            Some(super::BranchUpstream::Remote("fork/team".into()))
        );
        assert_eq!(records[1].upstream, Some(super::BranchUpstream::Local));
        assert_eq!(records[2].upstream, None);
    }

    #[test]
    fn parses_completion_branch_names_without_symbolic_remote_heads() {
        let input = b"refs/heads/main\0\0\nrefs/heads/topic\0\0\nrefs/remotes/origin/HEAD\0refs/remotes/origin/main\0\nrefs/remotes/origin/topic\0\0\n";

        let names = parse_completion_branch_names(input);

        assert_eq!(names.local, ["main", "topic"]);
        assert_eq!(names.remote, ["origin/topic"]);
    }

    #[test]
    fn excludes_non_utf8_branch_names_without_dropping_them_silently() {
        let mut input = b"aaaa\0".to_vec();
        input.extend_from_slice(&[0xFF, 0xFE]);
        input.extend_from_slice(b"\0\0\n");

        let (records, excluded) = parse_branch_refs(&input);

        assert_eq!(records, []);
        assert_eq!(excluded.len(), 1);
    }

    #[test]
    fn status_snapshot_preserves_byte_paths_and_change_distinctions() {
        let mut input = b"M  staged\0 M unstaged\0?? untracked\0R  renamed\0original".to_vec();
        input.extend_from_slice(&[0xFF, 0]);

        let status = parse_status_porcelain(&input).unwrap();

        assert_eq!(status.entries.len(), 4);
        assert!(status.entries[0].is_staged());
        assert!(!status.entries[0].is_unstaged());
        assert!(status.entries[1].is_unstaged());
        assert!(status.entries[2].is_untracked());
        assert_eq!(status.entries[3].path.as_bytes(), b"renamed");
        assert_eq!(
            status.entries[3]
                .original_path
                .as_deref()
                .unwrap()
                .as_bytes(),
            b"original\xff"
        );
    }

    #[test]
    fn status_snapshot_rejects_a_rename_without_its_original_path() {
        let error = parse_status_porcelain(b"R  renamed\0").unwrap_err();

        assert!(error.to_string().contains("omitted the original path"));
    }

    #[test]
    fn parses_optional_porcelain_attributes() {
        let input = b"worktree /repo\0HEAD abc\0branch refs/heads/main\0locked reason\0\0worktree /bare\0bare\0prunable\0\0";
        let records = parse_porcelain(input).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].kind, WorktreeKind::Branch("main".to_owned()));
        assert_eq!(records[0].locked.as_deref(), Some("reason"));
        assert_eq!(records[1].kind, WorktreeKind::Bare);
        assert_eq!(records[1].prunable.as_deref(), Some(""));
    }

    #[test]
    fn parses_committer_timestamp_instead_of_author_timestamp() {
        let commit = b"tree abc\nauthor Test <test@example.com> 1 +0000\ncommitter Test <test@example.com> 1704164645 -0500\n\nmessage\n";
        let timestamp = parse_committer_timestamp(commit).unwrap();

        assert_eq!(timestamp.to_rfc3339(), "2024-01-01T22:04:05-05:00");
    }

    #[test]
    fn ignores_committer_like_text_outside_commit_headers() {
        let commit = b"tree abc\nauthor Test <test@example.com> 1 +0000\n\ncommitter Test <test@example.com> 1704164645 -0500\n";

        assert_eq!(parse_committer_timestamp(commit), None);
    }

    #[test]
    fn batch_parser_keeps_missing_objects_unresolved() {
        let missing = "1111111111111111111111111111111111111111".to_owned();
        let commit_id = "2222222222222222222222222222222222222222".to_owned();
        let commit = b"tree abc\ncommitter Test <test@example.com> 1704164645 +0000\n\nmessage\n";
        let output = [
            format!("{missing} missing\n").into_bytes(),
            format!("{commit_id} commit {}\n", commit.len()).into_bytes(),
            commit.to_vec(),
            b"\n".to_vec(),
        ]
        .concat();
        let heads = BTreeSet::from([missing.clone(), commit_id.clone()]);

        let parsed = parse_commit_batch(&output, &heads).unwrap();

        assert!(!parsed.contains_key(&missing));
        assert_eq!(parsed[&commit_id].to_rfc3339(), "2024-01-02T03:04:05+00:00");
    }

    #[test]
    fn remote_branch_refs_are_parsed_and_symbolic_refs_excluded() {
        // `<objectname>\0<refname>\0<symref>\0` per record. `origin/HEAD` carries
        // a symref target and must be excluded as a branch while still pinning
        // the remote's default branch.
        let bytes = b"aaaa\0refs/remotes/origin/main\0\0\nbbbb\0refs/remotes/origin/HEAD\0refs/remotes/origin/main\0\ncccc\0refs/remotes/upstream/dev\0\0\n";

        let (records, origin_head) = parse_remote_branch_refs(bytes);

        assert_eq!(records.len(), 2);
        assert_eq!(records[0].branch, "origin/main");
        assert_eq!(records[0].head, "aaaa");
        assert_eq!(records[1].branch, "upstream/dev");
        assert_eq!(records[1].head, "cccc");
        assert_eq!(origin_head.as_deref(), Some("main"));
    }

    #[test]
    fn non_utf8_remote_branch_refs_are_dropped() {
        let bytes = b"aaaa\0refs/remotes/origin/good\0\0\nbbbb\0refs/remotes/origin/ba\xffd\0\0\n";

        let (records, origin_head) = parse_remote_branch_refs(bytes);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].branch, "origin/good");
        assert_eq!(records[0].head, "aaaa");
        assert_eq!(origin_head, None);
    }
}
