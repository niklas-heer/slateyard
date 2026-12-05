//! Command-line flags and the resolved daemon configuration.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use slateyard_client::paths::{default_data_dir, default_socket_path};
use slateyard_workbench::{DEFAULT_T3_PROGRAM, DEFAULT_TMUX_SOCKET};

use crate::error::DaemonError;

/// Default interval between lease expiry sweeps, in milliseconds.
pub const DEFAULT_SWEEP_INTERVAL_MS: u64 = 1_000;

/// Database file name inside the data directory.
pub const DATABASE_FILE: &str = "slateyard.db";

/// Managed worktrees directory name inside the data directory.
pub const WORKTREES_DIR: &str = "worktrees";

/// Actor used for human requests when neither the request nor `USER` names one.
pub const FALLBACK_ACTOR: &str = "human";

/// File name of the confined Lua worker executable.
pub const LUA_WORKER_BINARY: &str = "slateyard-lua-worker";

/// Flags accepted by `slateyard-daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "slateyard-daemon",
    version,
    about = "Local Slateyard daemon owning the board database, leases, worktrees, and runners"
)]
pub struct DaemonArgs {
    /// Unix socket to listen on [default: `SLATEYARD_SOCKET`, then
    /// `$XDG_RUNTIME_DIR/slateyard/daemon.sock`, then `$HOME/.local/share/slateyard/daemon.sock`]
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// `SQLite` database file [default: `<data dir>/slateyard.db`]
    #[arg(long, value_name = "PATH")]
    pub db: Option<PathBuf>,
    /// Directory holding managed worktrees [default: `<data dir>/worktrees`]
    #[arg(long, value_name = "PATH")]
    pub worktrees_root: Option<PathBuf>,
    /// Dedicated tmux server socket name (`tmux -L <name>`)
    #[arg(long, value_name = "NAME", default_value = DEFAULT_TMUX_SOCKET)]
    pub tmux_socket: String,
    /// Configuration file for the dedicated tmux server (`tmux -f <path>`)
    #[arg(long, value_name = "PATH")]
    pub tmux_config: Option<PathBuf>,
    /// T3 Code command-line interface used by `--runner t3` [default: `t3` on `PATH`]
    #[arg(long, value_name = "PATH")]
    pub t3_bin: Option<PathBuf>,
    /// T3 Code data directory passed to `t3 --base-dir` [default: T3 Code's own]
    #[arg(long, value_name = "PATH")]
    pub t3_base_dir: Option<PathBuf>,
    /// Milliseconds between lease expiry sweeps
    #[arg(
        long,
        value_name = "MS",
        default_value_t = DEFAULT_SWEEP_INTERVAL_MS,
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub sweep_interval_ms: u64,
    /// Confined Lua worker executable [default: `slateyard-lua-worker` next to this daemon,
    /// then on `PATH`]
    #[arg(long, value_name = "PATH")]
    pub lua_worker: Option<PathBuf>,
    /// Latchrun runtime directory holding its `service.sock` [default:
    /// `LATCHRUN_RUNTIME_DIR`, then `/tmp/latchrun-<uid>`]
    #[arg(long, value_name = "PATH")]
    pub latchrun_runtime_dir: Option<PathBuf>,
}

/// Fully resolved daemon configuration with absolute paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonConfig {
    /// Unix socket the daemon listens on.
    pub socket_path: PathBuf,
    /// `SQLite` database file.
    pub db_path: PathBuf,
    /// Root directory of managed worktrees.
    pub worktrees_root: PathBuf,
    /// Directory for lease proofs of runner sessions that have no worktree.
    pub proofs_dir: PathBuf,
    /// Dedicated tmux server socket name.
    pub tmux_socket: String,
    /// Optional tmux configuration file.
    pub tmux_config: Option<PathBuf>,
    /// `t3` executable (a bare name is looked up on `PATH`).
    pub t3_program: PathBuf,
    /// Optional T3 Code data directory.
    pub t3_base_dir: Option<PathBuf>,
    /// Interval between lease expiry sweeps.
    pub sweep_interval: Duration,
    /// Actor used for requests that do not name one.
    pub default_actor: String,
    /// Confined Lua worker executable.
    pub lua_worker: PathBuf,
    /// Latchrun runtime directory.
    pub latchrun_runtime_dir: PathBuf,
}

impl DaemonArgs {
    /// Resolve defaults and make every path absolute.
    ///
    /// # Errors
    /// Returns [`DaemonError::Config`] if a path cannot be made absolute or the sweep interval
    /// is zero.
    pub fn resolve(self) -> Result<DaemonConfig, DaemonError> {
        if self.sweep_interval_ms == 0 {
            return Err(DaemonError::Config(
                "--sweep-interval-ms must be at least 1".to_owned(),
            ));
        }
        let socket_path = absolute(&self.socket.unwrap_or_else(default_socket_path))?;
        let db_path = absolute(
            &self
                .db
                .unwrap_or_else(|| default_data_dir().join(DATABASE_FILE)),
        )?;
        let worktrees_root = absolute(
            &self
                .worktrees_root
                .unwrap_or_else(|| default_data_dir().join(WORKTREES_DIR)),
        )?;
        let tmux_config = self.tmux_config.as_deref().map(absolute).transpose()?;
        // A bare program name stays a `PATH` lookup; anything with a directory is resolved.
        let t3_program = match self.t3_bin {
            Some(path) if path.components().count() > 1 => absolute(&path)?,
            Some(path) => path,
            None => PathBuf::from(DEFAULT_T3_PROGRAM),
        };
        let t3_base_dir = self.t3_base_dir.as_deref().map(absolute).transpose()?;
        let lua_worker = match self.lua_worker {
            Some(path) => absolute(&path)?,
            None => default_lua_worker(),
        };
        Ok(DaemonConfig {
            proofs_dir: proofs_dir_for(&db_path),
            socket_path,
            db_path,
            worktrees_root,
            tmux_socket: self.tmux_socket,
            tmux_config,
            t3_program,
            t3_base_dir,
            sweep_interval: Duration::from_millis(self.sweep_interval_ms),
            default_actor: default_actor(std::env::var_os("USER")),
            lua_worker,
            latchrun_runtime_dir: match self.latchrun_runtime_dir {
                Some(path) => absolute(&path)?,
                None => slateyard_latchrun::default_runtime_dir(),
            },
        })
    }
}

/// Proofs live next to the database they belong to: `<db dir>/<db stem>-proofs`.
fn proofs_dir_for(db_path: &Path) -> PathBuf {
    let stem = db_path
        .file_stem()
        .map_or_else(|| OsString::from("slateyard"), ToOwned::to_owned);
    let mut name = stem;
    name.push("-proofs");
    db_path.with_file_name(name)
}

/// The Lua worker next to the running daemon, else the first one on `PATH`, else the bare
/// name (which `doctor` then reports as missing).
///
/// The worker runs with a cleared environment, so the path is resolved here rather than by
/// the child's own `PATH` lookup.
#[must_use]
pub fn default_lua_worker() -> PathBuf {
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(LUA_WORKER_BINARY)))
        .filter(|candidate| candidate.is_file());
    sibling
        .or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join(LUA_WORKER_BINARY))
                    .find(|candidate| candidate.is_absolute() && candidate.is_file())
            })
        })
        .unwrap_or_else(|| PathBuf::from(LUA_WORKER_BINARY))
}

/// The login name from `USER` when it is a non-blank string, else [`FALLBACK_ACTOR`].
#[must_use]
pub fn default_actor(user: Option<OsString>) -> String {
    user.and_then(|value| value.into_string().ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| FALLBACK_ACTOR.to_owned())
}

fn absolute(path: &Path) -> Result<PathBuf, DaemonError> {
    if path.as_os_str().is_empty() {
        return Err(DaemonError::Config("paths must not be empty".to_owned()));
    }
    std::path::absolute(path)
        .map_err(|error| DaemonError::Config(format!("cannot resolve {}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn grammar_is_consistent() {
        DaemonArgs::command().debug_assert();
    }

    #[test]
    fn explicit_flags_are_used_verbatim() {
        let args = DaemonArgs::try_parse_from([
            "slateyard-daemon",
            "--socket",
            "/run/sy/daemon.sock",
            "--db",
            "/data/board.db",
            "--worktrees-root",
            "/data/wt",
            "--tmux-socket",
            "test",
            "--tmux-config",
            "/dev/null",
            "--sweep-interval-ms",
            "50",
            "--lua-worker",
            "/opt/sy/worker",
            "--t3-bin",
            "/opt/t3/bin/t3",
            "--t3-base-dir",
            "/data/t3",
        ])
        .expect("parse");
        let config = args.resolve().expect("resolve");
        assert_eq!(config.socket_path, PathBuf::from("/run/sy/daemon.sock"));
        assert_eq!(config.db_path, PathBuf::from("/data/board.db"));
        assert_eq!(config.worktrees_root, PathBuf::from("/data/wt"));
        assert_eq!(config.proofs_dir, PathBuf::from("/data/board-proofs"));
        assert_eq!(config.tmux_socket, "test");
        assert_eq!(config.tmux_config, Some(PathBuf::from("/dev/null")));
        assert_eq!(config.sweep_interval, Duration::from_millis(50));
        assert_eq!(config.lua_worker, PathBuf::from("/opt/sy/worker"));
        assert_eq!(config.t3_program, PathBuf::from("/opt/t3/bin/t3"));
        assert_eq!(config.t3_base_dir, Some(PathBuf::from("/data/t3")));
    }

    #[test]
    fn defaults_match_the_client() {
        let config = DaemonArgs::try_parse_from(["slateyard-daemon"])
            .expect("parse")
            .resolve()
            .expect("resolve");
        assert_eq!(
            config.socket_path,
            std::path::absolute(default_socket_path()).expect("absolute")
        );
        let data_dir = std::path::absolute(default_data_dir()).expect("absolute");
        assert_eq!(config.db_path, data_dir.join(DATABASE_FILE));
        assert_eq!(config.worktrees_root, data_dir.join(WORKTREES_DIR));
        assert_eq!(config.tmux_socket, DEFAULT_TMUX_SOCKET);
        assert_eq!(config.t3_program, PathBuf::from(DEFAULT_T3_PROGRAM));
        assert_eq!(config.t3_base_dir, None);
        assert_eq!(
            config.sweep_interval,
            Duration::from_millis(DEFAULT_SWEEP_INTERVAL_MS)
        );
    }

    #[test]
    fn zero_sweep_interval_is_rejected() {
        assert!(
            DaemonArgs::try_parse_from(["slateyard-daemon", "--sweep-interval-ms", "0"]).is_err()
        );
    }

    #[test]
    fn default_actor_falls_back_to_human() {
        assert_eq!(default_actor(Some("ada".into())), "ada");
        assert_eq!(default_actor(Some("  ".into())), FALLBACK_ACTOR);
        assert_eq!(default_actor(None), FALLBACK_ACTOR);
    }
}
