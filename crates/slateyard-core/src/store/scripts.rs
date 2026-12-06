//! Lua script packages and their immutable revisions.

use std::fmt::Write as _;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use slateyard_model::{
    BoardId, LockedDependency, ScriptId, ScriptKind, ScriptPackage, ScriptRevision,
    ScriptRevisionId,
};

use super::BoardStore;
use super::boards::validate_name;
use super::rows::{NewEvent, TxEnv, board_by_name, insert_event};
use crate::error::{CoreError, CoreResult};
use crate::types::{PublishScript, ScriptBundle, ScriptDetail, WriteContext};

/// Largest accepted package source in bytes.
pub const MAX_SCRIPT_SOURCE_BYTES: usize = 256 * 1024;

/// Largest total source of a revision plus every library it locks, in bytes. It keeps every
/// published bundle well inside the worker's 8 MiB init frame.
pub const MAX_BUNDLE_SOURCE_BYTES: usize = 4 * 1024 * 1024;

/// Most locked dependencies one revision may carry.
const MAX_DEPENDENCIES: usize = 64;

/// The fields of a publish request that identify it for idempotency.
///
/// Locked dependencies are left out: the daemon resolves them from the latest libraries, so
/// an identical retry after a library update must still return the first revision.
#[derive(Serialize)]
struct PublishKey<'a> {
    board: &'a str,
    name: &'a str,
    kind: ScriptKind,
    source: &'a str,
}

impl<'a> From<&'a PublishScript> for PublishKey<'a> {
    fn from(input: &'a PublishScript) -> Self {
        Self {
            board: &input.board,
            name: &input.name,
            kind: input.kind,
            source: &input.source,
        }
    }
}

pub fn parse_script_kind(raw: &str) -> CoreResult<ScriptKind> {
    match raw {
        "runnable" => Ok(ScriptKind::Runnable),
        "library" => Ok(ScriptKind::Library),
        other => Err(CoreError::internal(format!(
            "unknown script kind `{other}`"
        ))),
    }
}

/// SHA-256 hex digest of the exact source bytes, matching `slateyard_lua::source_digest`.
#[must_use]
pub fn sha256_hex(source: &str) -> String {
    Sha256::digest(source.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            // Writing to a String cannot fail.
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

fn to_revision(value: i64) -> CoreResult<u32> {
    u32::try_from(value).map_err(|_| CoreError::internal("script revision out of range"))
}

const PACKAGE_COLUMNS: &str =
    "p.id, p.board_id, p.name, p.kind, p.latest_revision, p.created_at_ms";

type PackageRaw = (String, String, String, String, i64, i64);

fn package_from_row(row: &Row<'_>) -> rusqlite::Result<PackageRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

fn package_from_raw(raw: PackageRaw) -> CoreResult<ScriptPackage> {
    let (id, board_id, name, kind, latest, created_at_ms) = raw;
    Ok(ScriptPackage {
        id: ScriptId::new(id)?,
        board_id: BoardId::new(board_id)?,
        name,
        kind: parse_script_kind(&kind)?,
        latest_revision: to_revision(latest)?,
        created_at_ms,
    })
}

/// The package named `name` on a board, if published.
pub fn find_package(
    conn: &Connection,
    board_id: &BoardId,
    name: &str,
) -> CoreResult<Option<ScriptPackage>> {
    conn.query_row(
        &format!(
            "SELECT {PACKAGE_COLUMNS} FROM script_packages p WHERE p.board_id = ?1 AND p.name = ?2"
        ),
        params![board_id.as_str(), name],
        package_from_row,
    )
    .optional()?
    .map(package_from_raw)
    .transpose()
}

fn package_by_name(conn: &Connection, board_id: &BoardId, name: &str) -> CoreResult<ScriptPackage> {
    find_package(conn, board_id, name)?.ok_or_else(|| CoreError::not_found("script", name))
}

const REVISION_COLUMNS: &str = "r.id, r.script_id, p.name, r.revision, r.kind, r.digest, \
     r.source, r.dependencies_json, r.author, r.created_at_ms";

const REVISION_FROM: &str = "script_revisions r JOIN script_packages p ON p.id = r.script_id";

struct RevisionRaw {
    id: String,
    script_id: String,
    name: String,
    revision: i64,
    kind: String,
    digest: String,
    source: String,
    dependencies: String,
    author: String,
    created_at_ms: i64,
}

fn revision_from_row(row: &Row<'_>) -> rusqlite::Result<RevisionRaw> {
    Ok(RevisionRaw {
        id: row.get(0)?,
        script_id: row.get(1)?,
        name: row.get(2)?,
        revision: row.get(3)?,
        kind: row.get(4)?,
        digest: row.get(5)?,
        source: row.get(6)?,
        dependencies: row.get(7)?,
        author: row.get(8)?,
        created_at_ms: row.get(9)?,
    })
}

fn revision_from_raw(raw: RevisionRaw) -> CoreResult<ScriptRevision> {
    Ok(ScriptRevision {
        id: ScriptRevisionId::new(raw.id)?,
        script_id: ScriptId::new(raw.script_id)?,
        name: raw.name,
        revision: to_revision(raw.revision)?,
        kind: parse_script_kind(&raw.kind)?,
        digest: raw.digest,
        source: raw.source,
        dependencies: serde_json::from_str(&raw.dependencies)?,
        author: raw.author,
        created_at_ms: raw.created_at_ms,
    })
}

/// One revision of `package` (its latest when `revision` is `None`).
pub fn package_revision(
    conn: &Connection,
    package: &ScriptPackage,
    revision: Option<u32>,
) -> CoreResult<ScriptRevision> {
    let number = revision.unwrap_or(package.latest_revision);
    conn.query_row(
        &format!("SELECT {REVISION_COLUMNS} FROM {REVISION_FROM} WHERE r.script_id = ?1 AND r.revision = ?2"),
        params![package.id.as_str(), i64::from(number)],
        revision_from_row,
    )
    .optional()?
    .map(revision_from_raw)
    .transpose()?
    .ok_or_else(|| CoreError::not_found("script revision", format!("{}@{number}", package.name)))
}

/// A package and one of its revisions on a board.
pub fn script_detail(
    conn: &Connection,
    board_id: &BoardId,
    name: &str,
    revision: Option<u32>,
) -> CoreResult<ScriptDetail> {
    let package = package_by_name(conn, board_id, name)?;
    let revision = package_revision(conn, &package, revision)?;
    Ok(ScriptDetail { package, revision })
}

fn check_publish(input: &PublishScript) -> CoreResult<()> {
    validate_name("script", &input.name)?;
    if input.source.len() > MAX_SCRIPT_SOURCE_BYTES {
        return Err(CoreError::invalid(format!(
            "script source is {} bytes; the limit is {MAX_SCRIPT_SOURCE_BYTES} bytes",
            input.source.len()
        )));
    }
    let actual = sha256_hex(&input.source);
    if actual != input.digest {
        return Err(CoreError::invalid(format!(
            "script digest {} does not match its source (sha256 {actual})",
            input.digest
        )));
    }
    if input.dependencies.len() > MAX_DEPENDENCIES {
        return Err(CoreError::invalid(format!(
            "a script may lock at most {MAX_DEPENDENCIES} dependencies"
        )));
    }
    let sorted = input
        .dependencies
        .windows(2)
        .all(|pair| matches!(pair, [a, b] if a.name < b.name));
    if !sorted {
        return Err(CoreError::invalid(
            "locked dependencies must be sorted by name without duplicates",
        ));
    }
    Ok(())
}

/// Check one locked dependency against the published library revision it names and
/// return that revision's source size in bytes.
fn check_dependency(
    tx: &Transaction<'_>,
    board_id: &BoardId,
    owner: &str,
    dependency: &LockedDependency,
) -> CoreResult<usize> {
    if dependency.name == owner {
        return Err(CoreError::invalid(format!(
            "script `{owner}` cannot depend on itself"
        )));
    }
    let package = package_by_name(tx, board_id, &dependency.name)?;
    if package.kind != ScriptKind::Library {
        return Err(CoreError::invalid(format!(
            "`{owner}` requires `{}`, which is a runnable script; only libraries can be required",
            dependency.name
        )));
    }
    let locked = package_revision(tx, &package, Some(dependency.revision))?;
    if locked.digest != dependency.digest {
        return Err(CoreError::invalid(format!(
            "locked digest of `{}@{}` does not match the published revision",
            dependency.name, dependency.revision
        )));
    }
    Ok(locked.source.len())
}

/// Check every locked dependency and cap the source of the whole bundle.
fn check_dependencies(
    tx: &Transaction<'_>,
    board_id: &BoardId,
    input: &PublishScript,
) -> CoreResult<()> {
    let mut bundle_bytes = input.source.len();
    for dependency in &input.dependencies {
        let bytes = check_dependency(tx, board_id, &input.name, dependency)?;
        bundle_bytes = bundle_bytes.saturating_add(bytes);
    }
    if bundle_bytes > MAX_BUNDLE_SOURCE_BYTES {
        return Err(CoreError::invalid(format!(
            "`{}` and its locked libraries total {bundle_bytes} bytes of source; the limit is \
             {MAX_BUNDLE_SOURCE_BYTES} bytes",
            input.name
        )));
    }
    Ok(())
}

fn publish_in_tx(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &PublishScript,
) -> CoreResult<ScriptRevision> {
    let board = board_by_name(tx, &input.board)?;
    check_dependencies(tx, &board.id, input)?;
    let package = if let Some(package) = find_package(tx, &board.id, &input.name)? {
        if package.kind != input.kind {
            return Err(CoreError::invalid(format!(
                "script `{}` is published as a {}; a new revision cannot change its kind",
                input.name,
                package.kind.as_str()
            )));
        }
        package
    } else {
        let package = ScriptPackage {
            id: ScriptId::new(env.ids.next_ulid())?,
            board_id: board.id.clone(),
            name: input.name.clone(),
            kind: input.kind,
            latest_revision: 0,
            created_at_ms: env.now.utc_ms,
        };
        tx.execute(
            "INSERT INTO script_packages (id, board_id, name, kind, latest_revision, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)",
            params![
                package.id.as_str(),
                board.id.as_str(),
                package.name,
                package.kind.as_str(),
                package.created_at_ms,
            ],
        )?;
        package
    };
    let number = package
        .latest_revision
        .checked_add(1)
        .ok_or_else(|| CoreError::internal("script revision overflow"))?;
    let revision = ScriptRevision {
        id: ScriptRevisionId::new(env.ids.next_ulid())?,
        script_id: package.id.clone(),
        name: package.name.clone(),
        revision: number,
        kind: package.kind,
        digest: input.digest.clone(),
        source: input.source.clone(),
        dependencies: input.dependencies.clone(),
        author: env.actor.to_owned(),
        created_at_ms: env.now.utc_ms,
    };
    tx.execute(
        "INSERT INTO script_revisions (id, script_id, revision, kind, digest, source,
                                       dependencies_json, author, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            revision.id.as_str(),
            package.id.as_str(),
            i64::from(number),
            revision.kind.as_str(),
            revision.digest,
            revision.source,
            serde_json::to_string(&revision.dependencies)?,
            revision.author,
            revision.created_at_ms,
        ],
    )?;
    tx.execute(
        "UPDATE script_packages SET latest_revision = ?2 WHERE id = ?1",
        params![package.id.as_str(), i64::from(number)],
    )?;
    insert_event(
        tx,
        &env.now,
        &NewEvent {
            kind: "script.published",
            board_id: Some(&board.id),
            channel_name: None,
            thread_number: None,
            actor: env.actor,
            entity_id: revision.id.as_str(),
            causal_id: None,
            payload: json!({
                "script_id": package.id,
                "name": revision.name,
                "revision": number,
                "kind": revision.kind,
                "digest": revision.digest,
                "dependencies": revision.dependencies,
            }),
        },
    )?;
    Ok(revision)
}

impl BoardStore {
    /// Publish the next immutable revision of a package (`1`, `2`, ...).
    ///
    /// The store re-verifies the source digest and every locked dependency (it must be a
    /// published library revision with the recorded digest), caps the source of the
    /// revision and all its locked libraries at [`MAX_BUNDLE_SOURCE_BYTES`], and refuses to
    /// change a package's kind. Emits `script.published`.
    ///
    /// The idempotency fingerprint covers the board, name, kind, and source but not the
    /// resolved dependencies, so an identical retry returns the first revision even if a
    /// library was updated in between.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for a bad name, digest, kind change, dependency,
    /// or oversized bundle, and [`CoreError::NotFound`] for an unknown board or dependency.
    pub fn publish_script_revision(
        &mut self,
        ctx: &WriteContext,
        input: &PublishScript,
    ) -> CoreResult<ScriptRevision> {
        check_publish(input)?;
        self.write(
            ctx,
            "publish_script",
            &PublishKey::from(input),
            |tx, env| publish_in_tx(tx, env, input),
        )
    }

    /// The revision an earlier publish with `ctx`'s request ID created, if any.
    ///
    /// Only the board, name, kind, and source of `input` are compared, matching
    /// [`BoardStore::publish_script_revision`].
    ///
    /// # Errors
    /// Returns [`CoreError::RequestConflict`] if the request ID was used for a different
    /// request, or a storage error.
    pub fn publish_receipt(
        &self,
        ctx: &WriteContext,
        input: &PublishScript,
    ) -> CoreResult<Option<ScriptRevision>> {
        self.lookup_receipt(ctx, "publish_script", &PublishKey::from(input))
    }

    /// Packages published on a board, ordered by name.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_scripts(&self, board: &str) -> CoreResult<Vec<ScriptPackage>> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {PACKAGE_COLUMNS} FROM script_packages p WHERE p.board_id = ?1 ORDER BY p.name"
            ))?;
            let raws = stmt
                .query_map([board.id.as_str()], package_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter().map(package_from_raw).collect()
        })
    }

    /// One revision of a package (its latest when `revision` is `None`).
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, package, or revision.
    pub fn get_script_revision(
        &self,
        board: &str,
        name: &str,
        revision: Option<u32>,
    ) -> CoreResult<ScriptDetail> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            script_detail(conn, &board.id, name, revision)
        })
    }

    /// The latest revision of every package on a board, for resolving `require` at
    /// publish time.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn latest_script_revisions(&self, board: &str) -> CoreResult<Vec<ScriptRevision>> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {REVISION_COLUMNS} FROM {REVISION_FROM}
                 WHERE p.board_id = ?1 AND r.revision = p.latest_revision ORDER BY p.name"
            ))?;
            let raws = stmt
                .query_map([board.id.as_str()], revision_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter().map(revision_from_raw).collect()
        })
    }

    /// A revision together with the exact library revisions it was locked against, read
    /// from one snapshot. Callers verify every digest before running it.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, package, revision, or locked
    /// library.
    pub fn load_script_bundle(
        &self,
        board: &str,
        name: &str,
        revision: Option<u32>,
    ) -> CoreResult<ScriptBundle> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            let detail = script_detail(conn, &board.id, name, revision)?;
            let libraries = detail
                .revision
                .dependencies
                .iter()
                .map(|dependency| {
                    let package = package_by_name(conn, &board.id, &dependency.name)?;
                    package_revision(conn, &package, Some(dependency.revision))
                })
                .collect::<CoreResult<Vec<_>>>()?;
            Ok(ScriptBundle {
                package: detail.package,
                revision: detail.revision,
                libraries,
            })
        })
    }
}
