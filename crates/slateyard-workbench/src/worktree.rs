//! Per-attempt Git worktree provisioning, inspection, and safe cleanup.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use slateyard_model::{AttemptId, LeaseProof, RepoConfig, ThreadNumber, WorktreeBinding};

use crate::error::WorkbenchError;

/// File name of the lease proof inside a linked worktree's Git directory.
pub const PROOF_FILE_NAME: &str = "slateyard-proof";

/// File name of the repository-local configuration.
pub const REPO_CONFIG_FILE_NAME: &str = ".slateyard.toml";

const MAX_BOARD_COMPONENT_CHARS: usize = 64;
const MAX_STDERR_CHARS: usize = 4_096;

/// Environment variables that would redirect Git away from the directory we name.
const GIT_REDIRECT_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// Everything needed to provision the worktree for one lease attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeProvisionSpec {
    /// Repository checkout that owns the new worktree.
    pub repo_root: PathBuf,
    /// Git common directory registered for the board; must match `repo_root`.
    pub git_common_dir: PathBuf,
    /// Board name; sanitized before it becomes a path component.
    pub board_name: String,
    /// Board-local thread number.
    pub thread_number: ThreadNumber,
    /// Unique attempt ULID.
    pub attempt_id: AttemptId,
    /// Commit-ish the worktree starts from.
    pub base_commit: String,
    /// Lease proof written into the worktree's Git directory.
    pub proof: LeaseProof,
}

/// Observed state of a worktree directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInspection {
    /// Whether the directory exists.
    pub exists: bool,
    /// Whether it has staged, unstaged, or untracked changes.
    pub is_dirty: bool,
    /// Commit `HEAD` points at, if the directory exists and has one.
    pub head_commit: Option<String>,
    /// Checked-out branch, or `None` when missing or detached.
    pub branch: Option<String>,
}

/// Provisions and removes Slateyard-managed worktrees below one root directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeManager {
    worktrees_root: PathBuf,
}

impl WorktreeManager {
    /// Create a manager for worktrees below `worktrees_root`.
    #[must_use]
    pub fn new(worktrees_root: impl Into<PathBuf>) -> Self {
        Self {
            worktrees_root: worktrees_root.into(),
        }
    }

    /// Return the managed root directory.
    #[must_use]
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Resolve `$XDG_DATA_HOME/slateyard/worktrees`, falling back to
    /// `$HOME/.local/share/slateyard/worktrees`.
    ///
    /// Empty or relative values are ignored, as the XDG specification requires.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::InvalidInput`] if neither variable holds an
    /// absolute path.
    pub fn default_worktrees_root() -> Result<PathBuf, WorkbenchError> {
        worktrees_root_from(env::var_os("XDG_DATA_HOME"), env::var_os("HOME"))
    }

    /// Return the canonical Git common directory of the repository at `repo_path`.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::MissingRepository`] if `repo_path` is not inside
    /// a Git repository, or [`WorkbenchError::Spawn`] if Git cannot run.
    pub fn resolve_git_common_dir(repo_path: &Path) -> Result<PathBuf, WorkbenchError> {
        let raw = repository_query(repo_path, &["rev-parse", "--git-common-dir"])?;
        canonicalize(&repo_path.join(raw))
    }

    /// Return the full commit ID of `HEAD` in the repository at `repo_path`.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::MissingRepository`] if `repo_path` is not a Git
    /// repository with at least one commit.
    pub fn resolve_head_commit(repo_path: &Path) -> Result<String, WorkbenchError> {
        repository_query(repo_path, &["rev-parse", "--verify", "HEAD^{commit}"])
    }

    /// Create the worktree and branch for one attempt, write its lease proof, and
    /// run the repository's setup command.
    ///
    /// All input is validated before anything is created. If a step after
    /// `git worktree add` fails, the worktree is preserved for reconciliation.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] describing the failed validation, Git command,
    /// file operation, or setup command.
    pub fn provision(
        &self,
        spec: &WorktreeProvisionSpec,
    ) -> Result<WorktreeBinding, WorkbenchError> {
        let board = sanitize_board_name(&spec.board_name)?;
        let attempt = validate_attempt_id(&spec.attempt_id)?;
        if spec.proof.attempt_id != spec.attempt_id
            || spec.proof.thread_number != spec.thread_number
        {
            return Err(WorkbenchError::InvalidInput(
                "lease proof does not belong to the requested thread and attempt".to_owned(),
            ));
        }

        let common_dir = Self::resolve_git_common_dir(&spec.repo_root)?;
        let expected = canonicalize(&spec.git_common_dir)?;
        if common_dir != expected {
            return Err(WorkbenchError::RepositoryMismatch {
                path: spec.repo_root.clone(),
                expected,
                actual: common_dir,
            });
        }
        let base_commit = resolve_commit(&spec.repo_root, &spec.base_commit)?;
        let setup = Self::load_repo_config(&spec.repo_root)?
            .and_then(|config| config.worktree.setup)
            .unwrap_or_default();

        let board_dir = self.worktrees_root.join(board);
        fs::create_dir_all(&board_dir)
            .map_err(|source| WorkbenchError::io("create directory", &board_dir, source))?;
        let leaf = format!("{}-{attempt}", spec.thread_number);
        // Canonical and absolute: `git -C` would resolve a relative path against the repository.
        let path = canonicalize(&board_dir)?.join(&leaf);
        if path.symlink_metadata().is_ok() {
            return Err(WorkbenchError::WorktreeExists { path });
        }
        let branch = format!("slateyard/{leaf}");
        let binding = WorktreeBinding {
            path: utf8_path(&path)?,
            branch,
            base_commit,
            git_common_dir: utf8_path(&common_dir)?,
        };

        git_checked(
            &spec.repo_root,
            "worktree add",
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new(&binding.branch),
                path.as_os_str(),
                OsStr::new(&binding.base_commit),
            ],
        )?;

        // Setup runs repository-controlled code, so it runs before the proof exists: neither
        // the script nor its captured stderr can read or leak the lease token.
        run_setup(&setup, &path, &binding)?;
        write_proof(&Self::proof_path_for_worktree(&path)?, &spec.proof)?;
        Ok(binding)
    }

    /// Return where the lease proof of the worktree containing `worktree_path` lives.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::MissingRepository`] if the path is not inside a
    /// Git worktree.
    pub fn proof_path_for_worktree(worktree_path: &Path) -> Result<PathBuf, WorkbenchError> {
        let git_dir = repository_query(worktree_path, &["rev-parse", "--git-dir"])?;
        Ok(canonicalize(&worktree_path.join(git_dir))?.join(PROOF_FILE_NAME))
    }

    /// Read the lease proof of the worktree containing `worktree_path`.
    ///
    /// Returns `Ok(None)` when the worktree has no proof file.
    ///
    /// # Errors
    /// Returns a [`WorkbenchError`] if the path is not a Git worktree or the proof
    /// file cannot be read or parsed.
    pub fn read_proof(worktree_path: &Path) -> Result<Option<LeaseProof>, WorkbenchError> {
        let proof_path = Self::proof_path_for_worktree(worktree_path)?;
        let Some(bytes) = read_optional(&proof_path)? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| WorkbenchError::Proof {
                path: proof_path,
                source,
            })
    }

    /// Report whether a worktree exists, is dirty, and what it has checked out.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::MissingRepository`] if the path exists but is not
    /// the top level of a Git working tree.
    pub fn inspect_worktree(worktree_path: &Path) -> Result<WorktreeInspection, WorkbenchError> {
        let exists = worktree_path
            .try_exists()
            .map_err(|source| WorkbenchError::io("inspect", worktree_path, source))?;
        if !exists {
            return Ok(WorktreeInspection {
                exists: false,
                is_dirty: false,
                head_commit: None,
                branch: None,
            });
        }
        require_top_level(&canonicalize(worktree_path)?)?;
        let is_dirty = !porcelain_status(worktree_path)?.is_empty();

        let head = git(
            worktree_path,
            &os_args(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]),
        )?;
        let head_commit = head.status.success().then(|| stdout_line(&head));

        let symbolic = git(
            worktree_path,
            &os_args(&["symbolic-ref", "--quiet", "HEAD"]),
        )?;
        let branch = symbolic.status.success().then(|| {
            let name = stdout_line(&symbolic);
            name.strip_prefix("refs/heads/")
                .map(str::to_owned)
                .unwrap_or(name)
        });

        Ok(WorktreeInspection {
            exists: true,
            is_dirty,
            head_commit,
            branch,
        })
    }

    /// Remove a managed worktree if nothing would be lost. The branch is kept.
    ///
    /// Git is never invoked with `--force`. Files matched by ignore rules are not
    /// considered work and are removed together with the worktree. The caller is
    /// responsible for first verifying that the attempt's processes have exited.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::OutsideManagedRoot`],
    /// [`WorkbenchError::DirtyWorktree`], [`WorkbenchError::UnpreservedCommits`],
    /// or [`WorkbenchError::RepositoryMismatch`] when removal is unsafe, and other
    /// variants if the path cannot be inspected or Git refuses.
    pub fn remove_if_safe(
        &self,
        worktree_path: &Path,
        repo_root: &Path,
    ) -> Result<(), WorkbenchError> {
        let path = canonicalize(worktree_path)?;
        let root = canonicalize(&self.worktrees_root)?;
        if path == root || !path.starts_with(&root) {
            return Err(WorkbenchError::OutsideManagedRoot { path, root });
        }
        require_top_level(&path)?;

        let expected = Self::resolve_git_common_dir(repo_root)?;
        let actual = Self::resolve_git_common_dir(&path)?;
        if expected != actual {
            return Err(WorkbenchError::RepositoryMismatch {
                path,
                expected,
                actual,
            });
        }

        let changes = porcelain_status(&path)?;
        if !changes.is_empty() {
            return Err(WorkbenchError::DirtyWorktree { path, changes });
        }
        require_preserved_head(&path)?;

        git_checked(
            repo_root,
            "worktree remove",
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                path.as_os_str(),
            ],
        )?;
        Ok(())
    }

    /// Load `.slateyard.toml` from `repo_root`, returning `Ok(None)` if absent.
    ///
    /// # Errors
    /// Returns [`WorkbenchError::Io`] if the file cannot be read, or
    /// [`WorkbenchError::Config`] if it is malformed.
    pub fn load_repo_config(repo_root: &Path) -> Result<Option<RepoConfig>, WorkbenchError> {
        let path = repo_root.join(REPO_CONFIG_FILE_NAME);
        let Some(bytes) = read_optional(&path)? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes).map_err(|error| {
            WorkbenchError::io(
                "decode",
                &path,
                io::Error::new(io::ErrorKind::InvalidData, error),
            )
        })?;
        toml::from_str(&text)
            .map(Some)
            .map_err(|source| WorkbenchError::Config {
                path,
                source: Box::new(source),
            })
    }
}

fn worktrees_root_from(
    xdg_data_home: Option<OsString>,
    home: Option<OsString>,
) -> Result<PathBuf, WorkbenchError> {
    let absolute = |value: OsString| Some(PathBuf::from(value)).filter(|path| path.is_absolute());
    xdg_data_home
        .and_then(absolute)
        .or_else(|| {
            home.and_then(absolute)
                .map(|path| path.join(".local").join("share"))
        })
        .map(|data| data.join("slateyard").join("worktrees"))
        .ok_or_else(|| {
            WorkbenchError::InvalidInput(
                "neither XDG_DATA_HOME nor HOME holds an absolute path".to_owned(),
            )
        })
}

/// Reduce a board name to ASCII letters, digits, `-`, and `_`.
///
/// Used for both worktree directories and tmux session names, neither of which
/// may receive separators, dots, or whitespace.
pub fn sanitize_board_name(name: &str) -> Result<String, WorkbenchError> {
    let sanitized: String = name
        .trim()
        .chars()
        .map(|c| if is_safe_char(c) { c } else { '-' })
        .take(MAX_BOARD_COMPONENT_CHARS)
        .collect();
    if sanitized.chars().any(|c| c.is_ascii_alphanumeric()) {
        Ok(sanitized)
    } else {
        Err(WorkbenchError::InvalidInput(format!(
            "board name {name:?} has no ASCII letters or digits"
        )))
    }
}

/// Attempt IDs keep paths unique, so unsafe ones are rejected rather than rewritten.
pub fn validate_attempt_id(attempt_id: &AttemptId) -> Result<&str, WorkbenchError> {
    let raw = attempt_id.as_str();
    if !raw.is_empty() && raw.chars().all(is_safe_char) {
        Ok(raw)
    } else {
        Err(WorkbenchError::InvalidInput(format!(
            "attempt id {raw:?} may only contain ASCII letters, digits, '-', and '_'"
        )))
    }
}

const fn is_safe_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

pub fn utf8_path(path: &Path) -> Result<String, WorkbenchError> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        WorkbenchError::InvalidInput(format!("path is not valid UTF-8: {}", path.display()))
    })
}

fn canonicalize(path: &Path) -> Result<PathBuf, WorkbenchError> {
    fs::canonicalize(path).map_err(|source| WorkbenchError::io("resolve path", path, source))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, WorkbenchError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(WorkbenchError::io("read", path, source)),
    }
}

/// Write the proof with `0600` permissions and move it into place atomically.
fn write_proof(path: &Path, proof: &LeaseProof) -> Result<(), WorkbenchError> {
    let bytes = serde_json::to_vec(proof).map_err(|source| WorkbenchError::Proof {
        path: path.to_path_buf(),
        source,
    })?;
    let staging = path.with_extension("tmp");
    let write = || -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staging)?;
        // The creation mode is filtered by the umask, so set it explicitly too.
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&staging, path)
    };
    write().map_err(|source| WorkbenchError::io("write lease proof", path, source))
}

fn run_setup(
    setup: &[String],
    worktree: &Path,
    binding: &WorktreeBinding,
) -> Result<(), WorkbenchError> {
    let Some((program, args)) = setup.split_first() else {
        return Ok(());
    };
    // A relative path such as `./bootstrap` refers to the new worktree; a bare
    // name is looked up on `PATH`.
    let executable = if program.contains('/') {
        worktree.join(program)
    } else {
        PathBuf::from(program)
    };
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for name in GIT_REDIRECT_VARS {
        command.env_remove(name);
    }
    let (status, stderr) = match command.output() {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => (output.status.code(), stderr_tail(&output)),
        Err(error) => (None, format!("could not start: {error}")),
    };
    Err(WorkbenchError::SetupFailed {
        program: program.clone(),
        status,
        stderr,
        binding: Box::new(binding.clone()),
    })
}

fn os_args<'a>(args: &[&'a str]) -> Vec<&'a OsStr> {
    args.iter().map(|arg| OsStr::new(*arg)).collect()
}

fn git(dir: &Path, args: &[&OsStr]) -> Result<Output, WorkbenchError> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(args).stdin(Stdio::null());
    for name in GIT_REDIRECT_VARS {
        command.env_remove(name);
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
    command.output().map_err(|source| WorkbenchError::Spawn {
        program: "git".to_owned(),
        source,
    })
}

fn git_checked(dir: &Path, operation: &str, args: &[&OsStr]) -> Result<Output, WorkbenchError> {
    let output = git(dir, args)?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(WorkbenchError::Git {
            operation: operation.to_owned(),
            status: output.status.code(),
            stderr: stderr_tail(&output),
        })
    }
}

/// Run a query whose failure means "this is not a usable repository".
fn repository_query(dir: &Path, args: &[&str]) -> Result<String, WorkbenchError> {
    let output = git(dir, &os_args(args))?;
    if output.status.success() {
        Ok(stdout_line(&output))
    } else {
        Err(WorkbenchError::MissingRepository {
            path: dir.to_path_buf(),
            detail: stderr_tail(&output),
        })
    }
}

fn resolve_commit(repo_root: &Path, revision: &str) -> Result<String, WorkbenchError> {
    let spec = format!("{revision}^{{commit}}");
    let output = git(
        repo_root,
        &os_args(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ]),
    )?;
    if output.status.success() {
        Ok(stdout_line(&output))
    } else {
        Err(WorkbenchError::InvalidInput(format!(
            "base commit {revision:?} does not name a commit"
        )))
    }
}

/// Reject directories that merely sit inside some enclosing repository.
fn require_top_level(canonical_path: &Path) -> Result<(), WorkbenchError> {
    let top = repository_query(canonical_path, &["rev-parse", "--show-toplevel"])?;
    if canonicalize(Path::new(&top))? == canonical_path {
        Ok(())
    } else {
        Err(WorkbenchError::MissingRepository {
            path: canonical_path.to_path_buf(),
            detail: format!("not a worktree root; the enclosing worktree is {top}"),
        })
    }
}

fn porcelain_status(worktree: &Path) -> Result<String, WorkbenchError> {
    // Explicit flags so user configuration cannot hide untracked files or submodules.
    let output = git_checked(
        worktree,
        "status",
        &os_args(&[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ]),
    )?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}

/// A detached `HEAD` must stay reachable from some ref once the worktree is gone.
fn require_preserved_head(worktree: &Path) -> Result<(), WorkbenchError> {
    let symbolic = git(worktree, &os_args(&["symbolic-ref", "--quiet", "HEAD"]))?;
    if symbolic.status.success() {
        return Ok(());
    }
    let head = repository_query(worktree, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let contains = format!("--contains={head}");
    let refs = git_checked(
        worktree,
        "for-each-ref",
        &os_args(&["for-each-ref", "--count=1", &contains]),
    )?;
    if refs.stdout.is_empty() {
        Err(WorkbenchError::UnpreservedCommits {
            path: worktree.to_path_buf(),
            head,
        })
    } else {
        Ok(())
    }
}

fn stdout_line(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\n', '\r'])
        .to_owned()
}

fn stderr_tail(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    let mut tail: Vec<char> = text.trim().chars().rev().take(MAX_STDERR_CHARS).collect();
    tail.reverse();
    tail.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(xdg: Option<&str>, home: Option<&str>) -> Option<PathBuf> {
        worktrees_root_from(xdg.map(OsString::from), home.map(OsString::from)).ok()
    }

    #[test]
    fn default_root_prefers_absolute_xdg_data_home() {
        assert_eq!(
            root(Some("/data"), Some("/home/a")),
            Some(PathBuf::from("/data/slateyard/worktrees"))
        );
        let fallback = Some(PathBuf::from("/home/a/.local/share/slateyard/worktrees"));
        assert_eq!(root(None, Some("/home/a")), fallback);
        assert_eq!(root(Some(""), Some("/home/a")), fallback);
        assert_eq!(root(Some("relative"), Some("/home/a")), fallback);
        assert_eq!(root(None, None), None);
        assert_eq!(root(None, Some("")), None);
    }

    #[test]
    fn board_names_cannot_escape_the_root() {
        for name in [
            "../../etc",
            "a/b",
            "my board",
            "x..y",
            ".hidden",
            "tab\there",
        ] {
            let safe = sanitize_board_name(name).unwrap();
            assert!(safe.chars().all(is_safe_char), "{name:?} became {safe:?}");
        }
        for name in ["", "   ", "..", "/", "---"] {
            assert!(sanitize_board_name(name).is_err(), "{name:?} was accepted");
        }
    }

    #[test]
    fn attempt_ids_with_path_characters_are_rejected() {
        for raw in ["../x", "a/b", "a b", "a.b", "a:b"] {
            let id = AttemptId::new(raw).unwrap();
            assert!(validate_attempt_id(&id).is_err(), "{raw:?} was accepted");
        }
    }
}
