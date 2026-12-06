//! Socket setup, the accept loop, framing, the expiry sweeper, and graceful shutdown.

use std::fs::{self, File, Permissions};
use std::future::Future;
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use slateyard_api::{ApiError, PROTOCOL_VERSION, Request, RequestEnvelope, ResponseEnvelope};
use slateyard_core::{BoardStore, SystemClock};
use slateyard_latchrun::{LatchrunClient, UnixLatchrunClient};
use slateyard_model::{Clock, SystemIdSource};
use slateyard_workbench::{T3Backend, TmuxBackend, WorktreeManager};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use crate::config::DaemonConfig;
use crate::error::{DaemonError, internal, invalid};
use crate::service::{LatchrunHandle, Service, ServiceParts};
use crate::store::StoreActor;

/// Largest request line accepted, excluding the terminating newline.
pub const MAX_REQUEST_BYTES: usize = 16 * 1024 * 1024;

/// How long in-flight requests may finish after a shutdown request.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Pause after a failed `accept`, for example when out of file descriptors.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

/// A started daemon: recovered, bound, and ready to [`serve`](Self::serve).
#[derive(Debug)]
pub struct Daemon {
    listener: UnixListener,
    socket_path: PathBuf,
    service: Arc<Service>,
    store_thread: std::thread::JoinHandle<()>,
    shutdown: watch::Sender<bool>,
    sweep_interval: Duration,
    _lock: File,
}

impl Daemon {
    /// Lock the database, open and recover it, and bind the socket.
    ///
    /// # Errors
    /// Returns [`DaemonError::AlreadyRunning`] or [`DaemonError::DatabaseLocked`] when another
    /// daemon is active, and other variants when a path or the database is unusable.
    pub async fn start(config: DaemonConfig) -> Result<Self, DaemonError> {
        let latchrun = UnixLatchrunClient::new(&config.latchrun_runtime_dir);
        Self::start_with_latchrun(config, Arc::new(latchrun)).await
    }

    /// [`Daemon::start`] with an injected Latchrun client, for example a
    /// [`slateyard_latchrun::MockLatchrunClient`] in tests.
    ///
    /// # Errors
    /// See [`Daemon::start`].
    pub async fn start_with_latchrun(
        config: DaemonConfig,
        latchrun: Arc<dyn LatchrunClient + Send + Sync>,
    ) -> Result<Self, DaemonError> {
        let socket_dir = parent(&config.socket_path)?;
        create_private_dir(socket_dir)?;
        create_private_dir(parent(&config.db_path)?)?;
        let lock = lock_database(&config.db_path)?;
        prepare_socket(&config.socket_path)?;

        let db_path = config.db_path.clone();
        let clock = Arc::new(SystemClock::new());
        let store_clock: Arc<dyn Clock> = Arc::<SystemClock>::clone(&clock);
        let store = tokio::task::spawn_blocking(move || {
            BoardStore::open(&db_path, store_clock, Arc::new(SystemIdSource))
        })
        .await
        .map_err(|error| DaemonError::Internal(format!("database open task failed: {error}")))?
        .map_err(|source| DaemonError::Store {
            path: config.db_path.clone(),
            source,
        })?;
        let actor = StoreActor::spawn(store, &config.db_path)?;
        let (shutdown, shutdown_rx) = watch::channel(false);
        let mut tmux = TmuxBackend::with_socket_name(&config.tmux_socket);
        if let Some(path) = &config.tmux_config {
            tmux = tmux.config_file(path);
        }
        let mut t3 = T3Backend::new().with_program(&config.t3_program);
        if let Some(base_dir) = &config.t3_base_dir {
            t3 = t3.with_base_dir(base_dir);
        }
        let service = Arc::new(Service::new(ServiceParts {
            store: actor.handle,
            cursor: actor.cursor,
            shutdown: shutdown_rx,
            worktrees: WorktreeManager::new(&config.worktrees_root),
            tmux,
            t3,
            proofs_dir: config.proofs_dir.clone(),
            socket_path: config.socket_path.clone(),
            default_actor: config.default_actor.clone(),
            db_path: config.db_path.clone(),
            clock,
            lua_worker: config.lua_worker.clone(),
            latchrun: LatchrunHandle::new(latchrun),
        }));
        service
            .recover()
            .await
            .map_err(|error| DaemonError::Store {
                path: config.db_path.clone(),
                source: slateyard_core::CoreError::Internal(format!(
                    "startup recovery failed: {}",
                    error.message
                )),
            })?;
        service
            .seed_catalog()
            .await
            .map_err(|error| DaemonError::Store {
                path: config.db_path.clone(),
                source: slateyard_core::CoreError::Internal(format!(
                    "seeding the built-in scripts failed: {}",
                    error.message
                )),
            })?;

        let listener = UnixListener::bind(&config.socket_path)
            .map_err(|source| DaemonError::io("bind", &config.socket_path, source))?;
        fs::set_permissions(&config.socket_path, Permissions::from_mode(0o600))
            .map_err(|source| DaemonError::io("restrict", &config.socket_path, source))?;
        tracing::info!(
            socket = %config.socket_path.display(),
            db = %config.db_path.display(),
            tmux_socket = %config.tmux_socket,
            lua_worker = %config.lua_worker.display(),
            "slateyard daemon listening"
        );
        Ok(Self {
            listener,
            socket_path: config.socket_path,
            service,
            store_thread: actor.thread,
            shutdown,
            sweep_interval: config.sweep_interval,
            _lock: lock,
        })
    }

    /// Socket path the daemon listens on.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Serve requests until a `shutdown` request arrives or `stop` completes. Running tmux
    /// sessions are left alone.
    ///
    /// # Errors
    /// Returns an error if the store thread cannot be joined.
    pub async fn serve(self, stop: impl Future<Output = ()>) -> Result<(), DaemonError> {
        let Self {
            listener,
            socket_path,
            service,
            store_thread,
            shutdown,
            sweep_interval,
            _lock,
        } = self;
        let mut stopping = shutdown.subscribe();
        let sweeper = tokio::spawn(sweep_loop(
            Arc::clone(&service),
            sweep_interval,
            shutdown.subscribe(),
        ));
        let mut hooks = tokio::spawn(hook_loop(Arc::clone(&service), shutdown.subscribe()));
        let mut scheduler = tokio::spawn(schedule_loop(
            Arc::clone(&service),
            sweep_interval,
            shutdown.subscribe(),
        ));
        let mut connections = JoinSet::new();
        tokio::pin!(stop);
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        connections.spawn(serve_connection(
                            stream,
                            Arc::clone(&service),
                            shutdown.clone(),
                        ));
                    }
                    Err(error) => {
                        tracing::warn!(%error, "accept failed");
                        tokio::time::sleep(ACCEPT_BACKOFF).await;
                    }
                },
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                _ = stopping.changed() => break,
                () = &mut stop => {
                    shutdown.send_replace(true);
                    break;
                }
            }
        }
        tracing::info!("slateyard daemon shutting down");
        shutdown.send_replace(true);
        drop(listener);
        if let Err(error) = fs::remove_file(&socket_path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "cannot remove the socket file");
        }
        let drained = tokio::time::timeout(SHUTDOWN_GRACE, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        }
        if let Err(error) = sweeper.await {
            tracing::warn!(%error, "sweeper task failed");
        }
        // A hook run in flight finishes within its worker timeout; give up after the grace.
        match tokio::time::timeout(SHUTDOWN_GRACE, &mut hooks).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "hook dispatcher task failed"),
            Err(_) => {
                hooks.abort();
                let _ = hooks.await;
            }
        }
        // A scheduled script in flight finishes within its worker timeout too.
        match tokio::time::timeout(SHUTDOWN_GRACE, &mut scheduler).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "scheduler task failed"),
            Err(_) => {
                scheduler.abort();
                let _ = scheduler.await;
            }
        }
        // Dropping the last handle ends the store thread, which closes the database.
        drop(service);
        tokio::task::spawn_blocking(move || store_thread.join())
            .await
            .map_err(|error| DaemonError::Internal(format!("join task failed: {error}")))?
            .map_err(|_| DaemonError::Internal("the store thread panicked".to_owned()))?;
        Ok(())
    }
}

async fn sweep_loop(
    service: Arc<Service>,
    interval: Duration,
    mut stopping: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(error) = service.sweep().await {
                    tracing::warn!(error = %error.message, "expiry sweep failed");
                }
            }
            _ = stopping.changed() => return,
        }
        if *stopping.borrow() {
            return;
        }
    }
}

/// Fire due schedules and run their scripts every `interval`, until shutdown.
async fn schedule_loop(
    service: Arc<Service>,
    interval: Duration,
    mut stopping: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(error) = service.tick_schedules().await {
                    tracing::warn!(error = %error.message, "schedule tick failed");
                }
            }
            _ = stopping.changed() => return,
        }
        if *stopping.borrow() {
            return;
        }
    }
}

/// Run hooks for new events whenever the event cursor moves, until shutdown.
async fn hook_loop(service: Arc<Service>, mut stopping: watch::Receiver<bool>) {
    let mut cursor = service.cursor_feed();
    loop {
        if *stopping.borrow() {
            return;
        }
        cursor.borrow_and_update();
        if let Err(error) = service.dispatch_hooks().await {
            tracing::warn!(error = %error.message, "hook dispatch failed");
        }
        tokio::select! {
            changed = cursor.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = stopping.changed() => return,
        }
    }
}

/// Answer newline-delimited requests on one connection until the peer hangs up.
async fn serve_connection(
    stream: UnixStream,
    service: Arc<Service>,
    shutdown: watch::Sender<bool>,
) {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => return,
            Err(error) => {
                // The stream cannot be resynchronized after a framing error.
                let _ = write_frame(&mut write, &ResponseEnvelope::err(error)).await;
                return;
            }
        };
        let (response, stop) = respond(&service, &frame).await;
        if let Err(error) = write_frame(&mut write, &response).await {
            tracing::debug!(%error, "cannot write response");
            return;
        }
        if stop {
            shutdown.send_replace(true);
            return;
        }
    }
}

/// Read one request line. `Ok(None)` means the peer closed the connection.
async fn read_frame<R>(reader: &mut R) -> Result<Option<Vec<u8>>, ApiError>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    let limit = u64::try_from(MAX_REQUEST_BYTES)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut frame = Vec::new();
    let read = reader
        .take(limit)
        .read_until(b'\n', &mut frame)
        .await
        .map_err(|error| internal(format!("cannot read the request: {error}")))?;
    if read == 0 {
        return Ok(None);
    }
    if frame.last() == Some(&b'\n') {
        frame.pop();
    } else if frame.len() > MAX_REQUEST_BYTES {
        return Err(invalid(format!(
            "request exceeds {MAX_REQUEST_BYTES} bytes"
        )));
    }
    Ok(Some(frame))
}

/// Decode, check the protocol version, and dispatch. The flag asks the caller to stop the
/// daemon after replying.
async fn respond(service: &Service, frame: &[u8]) -> (ResponseEnvelope, bool) {
    let value: serde_json::Value = match serde_json::from_slice(frame) {
        Ok(value) => value,
        Err(error) => {
            return (
                ResponseEnvelope::err(invalid(format!("the request is not valid JSON: {error}"))),
                false,
            );
        }
    };
    let version = value.get("version").and_then(serde_json::Value::as_u64);
    if version != Some(u64::from(PROTOCOL_VERSION)) {
        let found = version.map_or_else(|| "none".to_owned(), |version| version.to_string());
        return (
            ResponseEnvelope::err(invalid(format!(
                "unsupported protocol version {found}; this daemon speaks {PROTOCOL_VERSION}"
            ))),
            false,
        );
    }
    let envelope: RequestEnvelope = match serde_json::from_value(value) {
        Ok(envelope) => envelope,
        Err(error) => {
            return (
                ResponseEnvelope::err(invalid(format!("invalid request: {error}"))),
                false,
            );
        }
    };
    let shutdown = matches!(envelope.request, Request::Shutdown);
    let response = match service.handle(envelope).await {
        Ok(response) => ResponseEnvelope::ok(response),
        Err(error) => ResponseEnvelope::err(error),
    };
    let stop = shutdown && response.result.is_ok();
    (response, stop)
}

async fn write_frame<W>(writer: &mut W, response: &ResponseEnvelope) -> io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut line = serde_json::to_vec(response).or_else(|error| {
        serde_json::to_vec(&ResponseEnvelope::err(internal(format!(
            "cannot encode the response: {error}"
        ))))
    })?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await
}

fn parent(path: &Path) -> Result<&Path, DaemonError> {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| DaemonError::Config(format!("{} has no parent directory", path.display())))
}

/// Create a directory (and missing parents) readable only by this user. Existing
/// directories keep their permissions.
fn create_private_dir(dir: &Path) -> Result<(), DaemonError> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|source| DaemonError::io("create directory", dir, source))
}

/// Hold an exclusive lock next to the database for the daemon's lifetime, so two daemons
/// never serve one database. The kernel releases it if the process dies.
fn lock_database(db_path: &Path) -> Result<File, DaemonError> {
    let mut name = db_path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let lock_path = db_path.with_file_name(name);
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .map_err(|source| DaemonError::io("open lock file", &lock_path, source))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(DaemonError::DatabaseLocked {
            db: db_path.to_path_buf(),
            lock: lock_path,
        }),
        Err(fs::TryLockError::Error(source)) => Err(DaemonError::io("lock", &lock_path, source)),
    }
}

/// Fail if a daemon answers on `path`; remove the socket file a dead daemon left behind.
fn prepare_socket(path: &Path) -> Result<(), DaemonError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(DaemonError::io("inspect", path, source)),
    };
    if !metadata.file_type().is_socket() {
        return Err(DaemonError::NotASocket {
            path: path.to_path_buf(),
        });
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(DaemonError::AlreadyRunning {
            path: path.to_path_buf(),
        }),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            tracing::info!(socket = %path.display(), "removing stale socket");
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(source) => Err(DaemonError::io("remove stale socket", path, source)),
            }
        }
        Err(source) => Err(DaemonError::io("probe", path, source)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_are_split_on_newlines_and_bounded() {
        let input: &[u8] = b"{\"a\":1}\n{\"b\":2}";
        let mut reader = BufReader::new(input);
        assert_eq!(
            read_frame(&mut reader).await.expect("first"),
            Some(b"{\"a\":1}".to_vec())
        );
        assert_eq!(
            read_frame(&mut reader).await.expect("second"),
            Some(b"{\"b\":2}".to_vec())
        );
        assert_eq!(read_frame(&mut reader).await.expect("eof"), None);

        let oversized = vec![b'x'; MAX_REQUEST_BYTES.saturating_add(2)];
        let mut reader = BufReader::new(oversized.as_slice());
        let error = read_frame(&mut reader).await.expect_err("too large");
        assert_eq!(error.code, slateyard_model::ErrorCode::InvalidInput);
    }

    #[test]
    fn stale_sockets_are_removed_and_live_ones_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("d.sock");
        prepare_socket(&path).expect("absent socket is fine");

        let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        assert!(matches!(
            prepare_socket(&path),
            Err(DaemonError::AlreadyRunning { .. })
        ));
        drop(listener);
        prepare_socket(&path).expect("stale socket is removed");
        assert!(!path.exists());

        fs::write(&path, b"not a socket").expect("write");
        assert!(matches!(
            prepare_socket(&path),
            Err(DaemonError::NotASocket { .. })
        ));
    }

    #[test]
    fn database_lock_is_exclusive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("board.db");
        let held = lock_database(&db).expect("first lock");
        assert!(matches!(
            lock_database(&db),
            Err(DaemonError::DatabaseLocked { .. })
        ));
        drop(held);
        lock_database(&db).expect("lock after release");
    }
}
