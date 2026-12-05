//! Everything a command resolves from flags, environment, and the current directory.

use std::path::PathBuf;

use slateyard_client::{
    SlateyardClient, default_socket_path, discover_lease_proof, find_repo_config,
    parse_lease_proof, read_lease_proof,
};
use slateyard_model::{ErrorCode, LeaseProof, RepoConfig};

use crate::cli::GlobalArgs;
use crate::error::CliError;
use crate::git;

/// Environment variable naming the actor.
pub const AGENT_ENV: &str = "SLATEYARD_AGENT";
/// Environment variable naming the board, exported into managed runner sessions.
pub const BOARD_ENV: &str = "SLATEYARD_BOARD";
/// Environment variable naming the current thread.
pub const THREAD_ENV: &str = "SLATEYARD_THREAD";

/// Channel used when neither a flag nor the repository configuration names one.
pub const FALLBACK_CHANNEL: &str = "general";

/// A lease proof and how it was obtained.
#[derive(Debug)]
pub struct FoundProof {
    /// The proof.
    pub proof: LeaseProof,
    /// `true` when it was picked up from the environment or worktree rather than `--proof`.
    pub discovered: bool,
}

/// Invocation context.
#[derive(Debug)]
pub struct Context {
    /// Global flags.
    pub global: GlobalArgs,
    /// Current working directory.
    pub cwd: PathBuf,
}

impl Context {
    /// Capture the current directory.
    pub fn new(global: GlobalArgs) -> Result<Self, CliError> {
        let cwd = std::env::current_dir().map_err(|error| {
            CliError::new(
                ErrorCode::Io,
                format!("cannot read the current directory: {error}"),
            )
        })?;
        Ok(Self { global, cwd })
    }

    /// Actor named by `--agent` or `SLATEYARD_AGENT`. Never falls back to the login name.
    pub fn explicit_agent(&self) -> Result<Option<String>, CliError> {
        if let Some(agent) = &self.global.agent {
            if agent.trim().is_empty() {
                return Err(CliError::invalid("--agent must not be empty"));
            }
            return Ok(Some(agent.clone()));
        }
        env_text(AGENT_ENV)
    }

    /// Client configured from the global flags.
    pub fn client(&self, actor: Option<String>) -> SlateyardClient {
        self.client_with_auto_start(actor, !self.global.no_auto_start)
    }

    /// Client with an explicit auto-start choice.
    pub fn client_with_auto_start(
        &self,
        actor: Option<String>,
        auto_start: bool,
    ) -> SlateyardClient {
        let socket = self
            .global
            .socket
            .clone()
            .unwrap_or_else(default_socket_path);
        SlateyardClient::with_auto_start(socket, auto_start)
            .with_actor(actor)
            .with_request_id(self.global.request_id.clone())
    }

    /// Nearest `.slateyard.toml`.
    pub fn repo_config(&self) -> Result<Option<(PathBuf, RepoConfig)>, CliError> {
        Ok(find_repo_config(&self.cwd)?)
    }

    /// The board a command applies to. Fails when nothing identifies one.
    pub fn board(
        &self,
        client: &SlateyardClient,
        proof: Option<&LeaseProof>,
    ) -> Result<String, CliError> {
        self.optional_board(client, proof)?.ok_or_else(|| {
            CliError::invalid(
                "no board selected: pass --board <name>, or run `slateyard init` in this \
                 repository",
            )
        })
    }

    /// Resolve the board from `--board`, `SLATEYARD_BOARD`, `.slateyard.toml`, the lease proof,
    /// or the Git repository, in that order. The last two cover worktrees without a committed
    /// config file.
    pub fn optional_board(
        &self,
        client: &SlateyardClient,
        proof: Option<&LeaseProof>,
    ) -> Result<Option<String>, CliError> {
        if let Some(board) = &self.global.board {
            return Ok(Some(board.clone()));
        }
        if let Some(board) = env_text(BOARD_ENV)? {
            return Ok(Some(board));
        }
        if let Some((_, config)) = self.repo_config()? {
            return Ok(Some(config.board));
        }
        let discovered = match proof {
            Some(proof) => Some(proof.clone()),
            None => discover_lease_proof(&self.cwd)?,
        };
        if let Some(proof) = &discovered
            && let Some(board) = client
                .list_boards()?
                .into_iter()
                .find(|board| board.id == proof.board_id)
        {
            return Ok(Some(board.name));
        }
        let Some(repo) = git::discover(&self.cwd)? else {
            return Ok(None);
        };
        let mut matching = client.list_boards()?.into_iter().filter(|board| {
            board
                .git_common_dir
                .as_deref()
                .is_some_and(|dir| repo.common_dir.as_os_str() == dir)
        });
        match (matching.next(), matching.next()) {
            (Some(board), None) => Ok(Some(board.name)),
            (Some(_), Some(_)) => Err(CliError::invalid(
                "several boards use this repository: pass --board <name>",
            )),
            (None, _) => Ok(None),
        }
    }

    /// Default channel for new threads on `board`.
    pub fn default_channel(&self, board: &str) -> Result<String, CliError> {
        Ok(self
            .repo_config()?
            .filter(|(_, config)| config.board == board)
            .and_then(|(_, config)| config.default_channel)
            .unwrap_or_else(|| FALLBACK_CHANNEL.to_owned()))
    }

    /// Parse the value of `--proof`: inline JSON when it starts with `{`, otherwise a file path.
    pub fn proof_argument(&self, value: &str) -> Result<LeaseProof, CliError> {
        if value.trim_start().starts_with('{') {
            Ok(parse_lease_proof(value)?)
        } else {
            Ok(read_lease_proof(&self.cwd.join(value))?)
        }
    }

    /// The proof from `--proof`, or else the one discovered for this worktree.
    pub fn find_proof(&self, argument: Option<&str>) -> Result<Option<FoundProof>, CliError> {
        if let Some(value) = argument {
            return Ok(Some(FoundProof {
                proof: self.proof_argument(value)?,
                discovered: false,
            }));
        }
        Ok(discover_lease_proof(&self.cwd)?.map(|proof| FoundProof {
            proof,
            discovered: true,
        }))
    }

    /// Whether a discovered proof belongs to the board named with `--board`, if one was named.
    pub fn proof_fits_board_flag(
        &self,
        client: &SlateyardClient,
        proof: &LeaseProof,
    ) -> Result<bool, CliError> {
        let Some(name) = &self.global.board else {
            return Ok(true);
        };
        Ok(client
            .list_boards()?
            .iter()
            .any(|board| &board.name == name && board.id == proof.board_id))
    }
}

/// A non-blank environment variable, if set.
pub fn env_text(name: &str) -> Result<Option<String>, CliError> {
    match std::env::var(name) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(CliError::invalid(format!("{name} is not valid UTF-8")))
        }
    }
}
