//! Single-writer actor that owns the [`BoardStore`] on a dedicated thread.
//!
//! Every database operation is a short closure sent over a bounded channel and executed
//! in order on one blocking thread. Git, tmux, and socket I/O never run on that thread, so
//! no `SQLite` transaction is ever held open across external I/O. After each job the actor
//! publishes the event cursor on a [`watch`] channel, which `wait` subscribers use instead
//! of polling.

use std::path::Path;
use std::thread::JoinHandle;

use slateyard_api::ApiError;
use slateyard_core::{BoardStore, CoreResult};
use slateyard_model::EventSeq;
use tokio::sync::{mpsc, oneshot, watch};

use crate::error::{DaemonError, core_error, unavailable};

/// Pending jobs the actor queues before callers wait for capacity.
const QUEUE_DEPTH: usize = 256;

type Job = Box<dyn FnOnce(&mut BoardStore) + Send>;

/// Cloneable handle that submits jobs to the store actor.
#[derive(Debug, Clone)]
pub struct StoreHandle {
    jobs: mpsc::Sender<Job>,
}

/// The running actor: its handle, the cursor feed, and the thread to join on shutdown.
#[derive(Debug)]
pub struct StoreActor {
    /// Handle for submitting jobs.
    pub handle: StoreHandle,
    /// Latest event cursor, updated whenever a job advances it.
    pub cursor: watch::Receiver<EventSeq>,
    /// Actor thread; it ends once every [`StoreHandle`] is dropped.
    pub thread: JoinHandle<()>,
}

impl StoreActor {
    /// Move `store` onto a dedicated thread.
    ///
    /// # Errors
    /// Returns an error if the cursor cannot be read or the thread cannot be spawned.
    pub fn spawn(store: BoardStore, db_path: &Path) -> Result<Self, DaemonError> {
        let initial = store.cursor().map_err(|source| DaemonError::Store {
            path: db_path.to_path_buf(),
            source,
        })?;
        let (jobs, mut queue) = mpsc::channel::<Job>(QUEUE_DEPTH);
        let (cursor_tx, cursor) = watch::channel(initial);
        let thread = std::thread::Builder::new()
            .name("slateyard-store".to_owned())
            .spawn(move || {
                let mut store = store;
                while let Some(job) = queue.blocking_recv() {
                    job(&mut store);
                    publish_cursor(&store, &cursor_tx);
                }
            })
            .map_err(|source| {
                DaemonError::io("spawn store thread for", "slateyard-store", source)
            })?;
        Ok(Self {
            handle: StoreHandle { jobs },
            cursor,
            thread,
        })
    }
}

fn publish_cursor(store: &BoardStore, cursor: &watch::Sender<EventSeq>) {
    match store.cursor() {
        Ok(latest) => {
            cursor.send_if_modified(|current| {
                if latest > *current {
                    *current = latest;
                    true
                } else {
                    false
                }
            });
        }
        Err(error) => tracing::warn!(%error, "cannot read the event cursor"),
    }
}

impl StoreHandle {
    /// Run `job` on the store thread and return its value.
    ///
    /// # Errors
    /// Returns [`slateyard_model::ErrorCode::Unavailable`] if the actor has stopped.
    pub async fn call<T, F>(&self, job: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&mut BoardStore) -> T + Send + 'static,
    {
        let (reply, answer) = oneshot::channel();
        let boxed: Job = Box::new(move |store| {
            // The caller may have gone away (for example a dropped connection).
            let _ = reply.send(job(store));
        });
        self.jobs
            .send(boxed)
            .await
            .map_err(|_| unavailable("the board store"))?;
        answer.await.map_err(|_| unavailable("the board store"))
    }

    /// Run a fallible store operation and convert its error into a wire error.
    ///
    /// # Errors
    /// Returns the store error, or `Unavailable` if the actor has stopped.
    pub async fn run<T, F>(&self, job: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce(&mut BoardStore) -> CoreResult<T> + Send + 'static,
    {
        self.call(job).await?.map_err(|error| core_error(&error))
    }
}
