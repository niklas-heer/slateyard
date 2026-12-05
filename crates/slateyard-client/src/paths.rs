//! Default locations and walk-up discovery of repository configuration and lease proofs.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use slateyard_model::{LeaseProof, RepoConfig};

use crate::ClientError;

/// Environment variable overriding the daemon socket path.
pub const SOCKET_ENV: &str = "SLATEYARD_SOCKET";
/// Environment variable overriding the Slateyard data directory.
pub const DATA_DIR_ENV: &str = "SLATEYARD_DATA_DIR";
/// Environment variable pointing directly at a lease proof file.
pub const PROOF_PATH_ENV: &str = "SLATEYARD_PROOF_PATH";
/// Repository configuration file name.
pub const REPO_CONFIG_FILE: &str = ".slateyard.toml";
/// Lease proof file name inside a linked worktree's Git metadata directory.
pub const PROOF_FILE: &str = "slateyard-proof";

const SOCKET_FILE: &str = "daemon.sock";
/// Used when `HOME` is unset so that failures are loud instead of landing in a shared directory.
const MISSING_HOME: &str = "/nonexistent";
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_METADATA_BYTES: u64 = 64 * 1024;

/// Daemon socket path: `SLATEYARD_SOCKET`, then `$XDG_RUNTIME_DIR/slateyard/daemon.sock`,
/// then `$HOME/.local/share/slateyard/daemon.sock`.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    socket_path_from(|name| std::env::var_os(name))
}

/// Data directory: `SLATEYARD_DATA_DIR`, then `$XDG_DATA_HOME/slateyard`,
/// then `$HOME/.local/share/slateyard`.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    data_dir_from(|name| std::env::var_os(name))
}

fn socket_path_from(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(path) = env_path(&env, SOCKET_ENV) {
        return path;
    }
    if let Some(runtime) = env_absolute_path(&env, "XDG_RUNTIME_DIR") {
        return runtime.join("slateyard").join(SOCKET_FILE);
    }
    home_data_dir(&env).join(SOCKET_FILE)
}

fn data_dir_from(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(path) = env_path(&env, DATA_DIR_ENV) {
        return path;
    }
    if let Some(data_home) = env_absolute_path(&env, "XDG_DATA_HOME") {
        return data_home.join("slateyard");
    }
    home_data_dir(&env)
}

fn env_path(env: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    env(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The XDG base directory specification says relative values must be ignored.
fn env_absolute_path(env: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    env_path(env, name).filter(|path| path.is_absolute())
}

fn home_data_dir(env: &impl Fn(&str) -> Option<OsString>) -> PathBuf {
    env_path(env, "HOME")
        .unwrap_or_else(|| PathBuf::from(MISSING_HOME))
        .join(".local/share/slateyard")
}

/// Walk upward from `start_dir` looking for `.slateyard.toml`.
///
/// Returns the path of the configuration file together with its parsed contents.
///
/// # Errors
/// Returns an error if a configuration file exists but cannot be read or parsed.
pub fn find_repo_config(start_dir: &Path) -> Result<Option<(PathBuf, RepoConfig)>, ClientError> {
    let start = absolute(start_dir)?;
    for dir in start.ancestors() {
        let candidate = dir.join(REPO_CONFIG_FILE);
        let Some(metadata) = metadata_if_present(&candidate)? else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let text = read_bounded_text(&candidate, MAX_CONFIG_BYTES)?;
        let config =
            toml::from_str::<RepoConfig>(&text).map_err(|error| ClientError::InvalidConfig {
                path: candidate.clone(),
                message: error.to_string(),
            })?;
        return Ok(Some((candidate, config)));
    }
    Ok(None)
}

/// Discover the lease proof that applies to `start_dir`.
///
/// `SLATEYARD_PROOF_PATH` wins when set. Otherwise the nearest `.git` entry above `start_dir`
/// decides: the `slateyard-proof` file inside that Git directory is used if it exists. The walk
/// stops at the first repository boundary, so a nested repository never inherits an outer proof.
///
/// # Errors
/// Returns an error if an explicitly named proof file is missing, or if a discovered proof or
/// `.git` file cannot be read or parsed.
pub fn discover_lease_proof(start_dir: &Path) -> Result<Option<LeaseProof>, ClientError> {
    discover_lease_proof_with(start_dir, std::env::var_os(PROOF_PATH_ENV))
}

fn discover_lease_proof_with(
    start_dir: &Path,
    proof_path_override: Option<OsString>,
) -> Result<Option<LeaseProof>, ClientError> {
    if let Some(path) = proof_path_override.filter(|value| !value.is_empty()) {
        return read_lease_proof(Path::new(&path)).map(Some);
    }
    let start = absolute(start_dir)?;
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        let Some(metadata) = metadata_if_present(&dot_git)? else {
            continue;
        };
        let git_dir = if metadata.is_dir() {
            dot_git
        } else {
            linked_git_dir(dir, &dot_git)?
        };
        let proof = git_dir.join(PROOF_FILE);
        return match metadata_if_present(&proof)? {
            Some(_) => read_lease_proof(&proof).map(Some),
            None => Ok(None),
        };
    }
    Ok(None)
}

/// Read and parse a lease proof file.
///
/// # Errors
/// Returns an error if the file cannot be read or is not a JSON lease proof.
pub fn read_lease_proof(path: &Path) -> Result<LeaseProof, ClientError> {
    let text = read_bounded_text(path, MAX_METADATA_BYTES)?;
    parse_lease_proof_from(&text, &path.display().to_string())
}

/// Parse an inline JSON lease proof.
///
/// # Errors
/// Returns an error if `json` is not a JSON lease proof. The message never echoes the input,
/// because the input contains the lease token.
pub fn parse_lease_proof(json: &str) -> Result<LeaseProof, ClientError> {
    parse_lease_proof_from(json, "(inline JSON)")
}

fn parse_lease_proof_from(json: &str, origin: &str) -> Result<LeaseProof, ClientError> {
    serde_json::from_str(json).map_err(|error| ClientError::InvalidProof {
        origin: origin.to_owned(),
        message: format!(
            "not a JSON lease proof ({:?} error at line {}, column {})",
            error.classify(),
            error.line(),
            error.column()
        ),
    })
}

/// Resolve the `gitdir:` pointer stored in a linked worktree's `.git` file.
fn linked_git_dir(worktree: &Path, dot_git: &Path) -> Result<PathBuf, ClientError> {
    let text = read_bounded_text(dot_git, MAX_METADATA_BYTES)?;
    let target = text
        .strip_prefix("gitdir:")
        .map(|rest| rest.trim_end_matches(['\r', '\n']).trim_start())
        .filter(|rest| !rest.is_empty())
        .ok_or_else(|| ClientError::ReadFile {
            path: dot_git.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidData, "expected a `gitdir:` line"),
        })?;
    // `join` keeps absolute targets as they are and resolves relative ones.
    Ok(worktree.join(target))
}

fn absolute(path: &Path) -> Result<PathBuf, ClientError> {
    std::path::absolute(path).map_err(|source| ClientError::ReadFile {
        path: path.to_path_buf(),
        source,
    })
}

fn metadata_if_present(path: &Path) -> Result<Option<fs::Metadata>, ClientError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(ClientError::ReadFile {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn read_bounded_text(path: &Path, limit: u64) -> Result<String, ClientError> {
    let read = || -> io::Result<String> {
        if !fs::metadata(path)?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let mut text = String::new();
        fs::File::open(path)?
            .take(limit.saturating_add(1))
            .read_to_string(&mut text)?;
        if u64::try_from(text.len()).map_or(true, |length| length > limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("file is larger than {limit} bytes"),
            ));
        }
        Ok(text)
    };
    read().map_err(|source| ClientError::ReadFile {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use slateyard_model::ErrorCode;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), OsString::from(value)))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn proof_json(actor: &str) -> String {
        serde_json::json!({
            "instance_id": "instance",
            "board_id": "board",
            "thread_id": "thread",
            "thread_number": 42,
            "attempt_id": "attempt",
            "epoch": 3,
            "actor": actor,
            "token": "secret-token",
        })
        .to_string()
    }

    #[test]
    fn socket_path_precedence() {
        let all = [
            ("SLATEYARD_SOCKET", "/explicit.sock"),
            ("XDG_RUNTIME_DIR", "/run/user/1"),
            ("HOME", "/home/a"),
        ];
        assert_eq!(socket_path_from(env(&all)), Path::new("/explicit.sock"));
        assert_eq!(
            socket_path_from(env(&all[1..])),
            Path::new("/run/user/1/slateyard/daemon.sock")
        );
        assert_eq!(
            socket_path_from(env(&all[2..])),
            Path::new("/home/a/.local/share/slateyard/daemon.sock")
        );
        assert_eq!(
            socket_path_from(env(&[
                ("SLATEYARD_SOCKET", ""),
                ("XDG_RUNTIME_DIR", "relative"),
                ("HOME", "/home/a"),
            ])),
            Path::new("/home/a/.local/share/slateyard/daemon.sock")
        );
    }

    #[test]
    fn data_dir_precedence() {
        let all = [
            ("SLATEYARD_DATA_DIR", "/data"),
            ("XDG_DATA_HOME", "/xdg"),
            ("HOME", "/home/a"),
        ];
        assert_eq!(data_dir_from(env(&all)), Path::new("/data"));
        assert_eq!(data_dir_from(env(&all[1..])), Path::new("/xdg/slateyard"));
        assert_eq!(
            data_dir_from(env(&all[2..])),
            Path::new("/home/a/.local/share/slateyard")
        );
        assert_eq!(
            data_dir_from(env(&[])),
            Path::new("/nonexistent/.local/share/slateyard")
        );
    }

    #[test]
    fn finds_repo_config_by_walking_up() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("a/b/c");
        fs::create_dir_all(&nested).unwrap();
        fs::write(
            root.path().join(REPO_CONFIG_FILE),
            "board = \"app\"\ndefault_channel = \"backend\"\n\n[worktree]\nsetup = [\"make\"]\n",
        )
        .unwrap();

        let (path, config) = find_repo_config(&nested).unwrap().unwrap();
        assert_eq!(path, root.path().join(REPO_CONFIG_FILE));
        assert_eq!(config.board, "app");
        assert_eq!(config.default_channel.as_deref(), Some("backend"));
        assert_eq!(config.worktree.setup, Some(vec!["make".to_owned()]));

        fs::write(nested.join(REPO_CONFIG_FILE), "board = \"inner\"\n").unwrap();
        let (_, inner) = find_repo_config(&nested).unwrap().unwrap();
        assert_eq!(inner.board, "inner");
    }

    #[test]
    fn invalid_repo_config_is_invalid_input() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(REPO_CONFIG_FILE), "board = ").unwrap();
        let error = find_repo_config(root.path()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidInput);
    }

    #[test]
    fn discovers_proof_through_a_worktree_git_file() {
        let root = tempfile::tempdir().unwrap();
        let git_dir = root.path().join("main/.git/worktrees/42-attempt");
        let worktree = root.path().join("worktrees/42-attempt");
        let nested = worktree.join("src/deep");
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(git_dir.join(PROOF_FILE), proof_json("claude-1")).unwrap();

        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        let proof = discover_lease_proof_with(&nested, None).unwrap().unwrap();
        assert_eq!(proof.actor, "claude-1");
        assert_eq!(proof.thread_number.get(), 42);

        fs::write(
            worktree.join(".git"),
            "gitdir: ../../main/.git/worktrees/42-attempt\n",
        )
        .unwrap();
        let relative = discover_lease_proof_with(&nested, None).unwrap().unwrap();
        assert_eq!(relative, proof);
    }

    #[test]
    fn discovers_proof_in_a_git_directory_and_stops_at_repo_boundary() {
        let root = tempfile::tempdir().unwrap();
        let inner = root.path().join("inner");
        fs::create_dir_all(root.path().join(".git")).unwrap();
        fs::create_dir_all(&inner).unwrap();
        fs::write(
            root.path().join(".git").join(PROOF_FILE),
            proof_json("outer"),
        )
        .unwrap();
        let outer = discover_lease_proof_with(&inner, None).unwrap().unwrap();
        assert_eq!(outer.actor, "outer");

        fs::create_dir_all(inner.join(".git")).unwrap();
        assert_eq!(discover_lease_proof_with(&inner, None).unwrap(), None);
    }

    #[test]
    fn explicit_proof_path_wins_and_must_exist() {
        let root = tempfile::tempdir().unwrap();
        let explicit = root.path().join("proof.json");
        fs::write(&explicit, proof_json("from-env")).unwrap();
        let proof = discover_lease_proof_with(root.path(), Some(explicit.into_os_string()))
            .unwrap()
            .unwrap();
        assert_eq!(proof.actor, "from-env");

        let missing = root.path().join("missing").into_os_string();
        let error = discover_lease_proof_with(root.path(), Some(missing)).unwrap_err();
        assert_eq!(error.code(), ErrorCode::Io);
    }

    #[test]
    fn proof_parse_errors_never_echo_the_input() {
        let error = parse_lease_proof("\"secret-token\"").unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidInput);
        assert!(!error.to_string().contains("secret-token"));
    }
}
