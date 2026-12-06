//! Lua script packages and their immutable revisions.

use std::fmt::Write as _;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest as _, Sha256};
use slateyard_model::{
    Board, BoardId, LOCAL_SCRIPT_PREFIX, LockedDependency, STD_SCRIPT_PREFIX, ScriptId, ScriptKind,
    ScriptPackage, ScriptRevision, ScriptRevisionId,
};

use super::BoardStore;
use super::boards::validate_name;
use super::rows::{NewEvent, TxEnv, board_by_name, insert_event};
use crate::error::{CoreError, CoreResult};
use crate::types::{PublishScript, ScriptBundle, ScriptDetail, SeededScript, WriteContext};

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
    board: Option<&'a str>,
    name: &'a str,
    kind: ScriptKind,
    source: &'a str,
}

impl<'a> From<&'a PublishScript> for PublishKey<'a> {
    fn from(input: &'a PublishScript) -> Self {
        Self {
            board: input.board.as_deref(),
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

/// How a script is addressed: a bare workspace name or `local:<name>` in a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Address<'a> {
    /// A workspace-shared package.
    Workspace(&'a str),
    /// A package local to the project the caller runs in.
    Local(&'a str),
}

impl<'a> Address<'a> {
    /// Parse an address.
    pub fn parse(address: &'a str) -> Self {
        address
            .strip_prefix(LOCAL_SCRIPT_PREFIX)
            .map_or(Self::Workspace(address), Self::Local)
    }
}

/// Address of a package named `name` in `scope` (`None` for the workspace).
fn address_of(scope: Option<&BoardId>, name: &str) -> String {
    if scope.is_some() {
        format!("{LOCAL_SCRIPT_PREFIX}{name}")
    } else {
        name.to_owned()
    }
}

const PACKAGE_COLUMNS: &str =
    "p.id, p.board_id, b.name, p.name, p.kind, p.latest_revision, p.created_at_ms";

const PACKAGE_FROM: &str = "script_packages p LEFT JOIN boards b ON b.id = p.board_id";

type PackageRaw = (
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    i64,
    i64,
);

fn package_from_row(row: &Row<'_>) -> rusqlite::Result<PackageRaw> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn package_from_raw(raw: PackageRaw) -> CoreResult<ScriptPackage> {
    let (id, board_id, board, name, kind, latest, created_at_ms) = raw;
    Ok(ScriptPackage {
        id: ScriptId::new(id)?,
        board_id: board_id.map(BoardId::new).transpose()?,
        board,
        name,
        kind: parse_script_kind(&kind)?,
        latest_revision: to_revision(latest)?,
        created_at_ms,
    })
}

fn query_packages(
    conn: &Connection,
    where_clause: &str,
    params: impl rusqlite::Params,
) -> CoreResult<Vec<ScriptPackage>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {PACKAGE_COLUMNS} FROM {PACKAGE_FROM} WHERE {where_clause}"
    ))?;
    let raws = stmt
        .query_map(params, package_from_row)?
        .collect::<Result<Vec<_>, _>>()?;
    raws.into_iter().map(package_from_raw).collect()
}

/// The package named `name` in exactly one scope (`None` for the workspace), if published.
pub fn find_package(
    conn: &Connection,
    scope: Option<&BoardId>,
    name: &str,
) -> CoreResult<Option<ScriptPackage>> {
    Ok(query_packages(
        conn,
        "p.board_id IS ?1 AND p.name = ?2",
        params![scope.map(BoardId::as_str), name],
    )?
    .into_iter()
    .next())
}

/// The package an address names from a project context (`board`, or `None` outside any
/// project). A bare name only ever means a workspace package, and `local:<name>` only ever
/// means the project's own package, so neither can shadow the other.
pub fn resolve_package(
    conn: &Connection,
    board: Option<&BoardId>,
    address: &str,
) -> CoreResult<ScriptPackage> {
    match Address::parse(address) {
        Address::Workspace(name) => {
            if let Some(package) = find_package(conn, None, name)? {
                return Ok(package);
            }
            let hint = match board {
                Some(board) if find_package(conn, Some(board), name)?.is_some() => format!(
                    "{name} (no workspace package has this name; the project-local package is \
                     addressed as `{LOCAL_SCRIPT_PREFIX}{name}`)"
                ),
                _ => name.to_owned(),
            };
            Err(CoreError::not_found("script", hint))
        }
        Address::Local(name) => {
            let board = board.ok_or_else(|| {
                CoreError::invalid(format!(
                    "`{address}` names a project-local package; select a project to use it"
                ))
            })?;
            find_package(conn, Some(board), name)?
                .ok_or_else(|| CoreError::not_found("script", address))
        }
    }
}

const REVISION_COLUMNS: &str = "r.id, r.script_id, \
     CASE WHEN p.board_id IS NULL THEN p.name ELSE 'local:' || p.name END, r.revision, r.kind, \
     r.digest, r.source, r.dependencies_json, r.author, r.created_at_ms";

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
    .ok_or_else(|| {
        CoreError::not_found("script revision", format!("{}@{number}", package.address()))
    })
}

/// A package and its revision, looked up by the exact revision ID.
pub fn revision_by_id(conn: &Connection, id: &ScriptRevisionId) -> CoreResult<ScriptDetail> {
    let revision = conn
        .query_row(
            &format!("SELECT {REVISION_COLUMNS} FROM {REVISION_FROM} WHERE r.id = ?1"),
            [id.as_str()],
            revision_from_row,
        )
        .optional()?
        .map(revision_from_raw)
        .transpose()?
        .ok_or_else(|| CoreError::not_found("script revision", id.as_str()))?;
    let package = query_packages(conn, "p.id = ?1", [revision.script_id.as_str()])?
        .into_iter()
        .next()
        .ok_or_else(|| CoreError::not_found("script", revision.script_id.as_str()))?;
    Ok(ScriptDetail { package, revision })
}

/// A package and one of its revisions, addressed from a project context.
pub fn script_detail(
    conn: &Connection,
    board: Option<&BoardId>,
    address: &str,
    revision: Option<u32>,
) -> CoreResult<ScriptDetail> {
    let package = resolve_package(conn, board, address)?;
    let revision = package_revision(conn, &package, revision)?;
    Ok(ScriptDetail { package, revision })
}

/// The library revision a lock names, for a package owned by `scope`.
///
/// Locks carry the exact revision ID. Locks written before workspace packages existed have
/// none: they were always project-local, so they resolve inside the owner's project first.
pub fn resolve_lock(
    conn: &Connection,
    scope: Option<&BoardId>,
    lock: &LockedDependency,
) -> CoreResult<ScriptDetail> {
    let detail = if let Some(id) = &lock.revision_id {
        let detail = revision_by_id(conn, id)?;
        if detail.revision.name != lock.name {
            return Err(CoreError::invalid(format!(
                "locked revision {id} is `{}`, not `{}`",
                detail.revision.name, lock.name
            )));
        }
        detail
    } else {
        let legacy = match (scope, Address::parse(&lock.name)) {
            (Some(board), Address::Workspace(name)) => find_package(conn, Some(board), name)?,
            _ => None,
        };
        let package = match legacy {
            Some(package) => package,
            None => resolve_package(conn, scope, &lock.name)?,
        };
        let revision = package_revision(conn, &package, Some(lock.revision))?;
        ScriptDetail { package, revision }
    };
    if detail.revision.revision != lock.revision || detail.revision.digest != lock.digest {
        return Err(CoreError::invalid(format!(
            "locked digest of `{}@{}` does not match the published revision",
            lock.name, lock.revision
        )));
    }
    Ok(detail)
}

fn check_publish(input: &PublishScript, allow_reserved: bool) -> CoreResult<()> {
    validate_name("script", &input.name)?;
    if input.name.starts_with(STD_SCRIPT_PREFIX) != allow_reserved {
        return Err(CoreError::invalid(if allow_reserved {
            format!("built-in packages are named `{STD_SCRIPT_PREFIX}*`")
        } else {
            format!(
                "`{STD_SCRIPT_PREFIX}*` is reserved for the built-in starter packages; choose \
                 another name"
            )
        }));
    }
    if allow_reserved && input.board.is_some() {
        return Err(CoreError::invalid("built-in packages are workspace-shared"));
    }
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
    scope: Option<&BoardId>,
    owner: &str,
    dependency: &LockedDependency,
) -> CoreResult<usize> {
    if dependency.name == owner {
        return Err(CoreError::invalid(format!(
            "script `{owner}` cannot depend on itself"
        )));
    }
    if scope.is_none() && matches!(Address::parse(&dependency.name), Address::Local(_)) {
        return Err(CoreError::invalid(format!(
            "workspace package `{owner}` cannot require the project-local package `{}`",
            dependency.name
        )));
    }
    let locked = resolve_lock(tx, scope, dependency)?;
    if locked.package.kind != ScriptKind::Library {
        return Err(CoreError::invalid(format!(
            "`{owner}` requires `{}`, which is a runnable script; only libraries can be required",
            dependency.name
        )));
    }
    Ok(locked.revision.source.len())
}

/// Check every locked dependency and cap the source of the whole bundle.
fn check_dependencies(
    tx: &Transaction<'_>,
    scope: Option<&BoardId>,
    input: &PublishScript,
) -> CoreResult<()> {
    let owner = address_of(scope, &input.name);
    let mut bundle_bytes = input.source.len();
    for dependency in &input.dependencies {
        let bytes = check_dependency(tx, scope, &owner, dependency)?;
        bundle_bytes = bundle_bytes.saturating_add(bytes);
    }
    if bundle_bytes > MAX_BUNDLE_SOURCE_BYTES {
        return Err(CoreError::invalid(format!(
            "`{owner}` and its locked libraries total {bundle_bytes} bytes of source; the limit \
             is {MAX_BUNDLE_SOURCE_BYTES} bytes"
        )));
    }
    Ok(())
}

/// The package a publish adds a revision to: the existing one in that scope (whose kind must
/// match), or a new, empty one.
fn package_for_publish(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    board: Option<&Board>,
    input: &PublishScript,
) -> CoreResult<ScriptPackage> {
    let scope = board.map(|board| &board.id);
    if let Some(package) = find_package(tx, scope, &input.name)? {
        if package.kind != input.kind {
            return Err(CoreError::invalid(format!(
                "script `{}` is published as a {}; a new revision cannot change its kind",
                package.address(),
                package.kind.as_str()
            )));
        }
        return Ok(package);
    }
    let package = ScriptPackage {
        id: ScriptId::new(env.ids.next_ulid())?,
        board_id: scope.cloned(),
        board: board.map(|board| board.name.clone()),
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
            scope.map(BoardId::as_str),
            package.name,
            package.kind.as_str(),
            package.created_at_ms,
        ],
    )?;
    Ok(package)
}

fn publish_in_tx(
    tx: &Transaction<'_>,
    env: &TxEnv<'_>,
    input: &PublishScript,
) -> CoreResult<ScriptRevision> {
    let board = input
        .board
        .as_deref()
        .map(|name| board_by_name(tx, name))
        .transpose()?;
    let scope = board.as_ref().map(|board| &board.id);
    if scope.is_some() && find_package(tx, None, &input.name)?.is_some() {
        return Err(CoreError::AlreadyExists {
            entity: "workspace script (a project-local package cannot reuse its name)",
            key: input.name.clone(),
        });
    }
    check_dependencies(tx, scope, input)?;
    let package = package_for_publish(tx, env, board.as_ref(), input)?;
    let number = package
        .latest_revision
        .checked_add(1)
        .ok_or_else(|| CoreError::internal("script revision overflow"))?;
    let revision = ScriptRevision {
        id: ScriptRevisionId::new(env.ids.next_ulid())?,
        script_id: package.id.clone(),
        name: package.address(),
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
            board_id: scope,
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
                "workspace": scope.is_none(),
            }),
        },
    )?;
    Ok(revision)
}

/// A revision with its locked libraries, in the order of its dependencies.
fn bundle_of(conn: &Connection, detail: ScriptDetail) -> CoreResult<ScriptBundle> {
    let libraries = detail
        .revision
        .dependencies
        .iter()
        .map(|lock| resolve_lock(conn, detail.package.board_id.as_ref(), lock).map(|d| d.revision))
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(ScriptBundle {
        package: detail.package,
        revision: detail.revision,
        libraries,
    })
}

/// The board ID a project name selects, if any.
fn scope_of(conn: &Connection, board: Option<&str>) -> CoreResult<Option<BoardId>> {
    board
        .map(|name| board_by_name(conn, name).map(|board| board.id))
        .transpose()
}

impl BoardStore {
    /// Publish the next immutable revision of a package (`1`, `2`, ...).
    ///
    /// `input.board: None` publishes a workspace-shared package; `Some(project)` publishes a
    /// package local to that project, addressed as `local:<name>`. A project-local package
    /// may not reuse the name of a workspace package, and `std.*` names are reserved for the
    /// built-in starter packages.
    ///
    /// The store re-verifies the source digest and every locked dependency (it must be a
    /// published library revision with the recorded digest; a workspace package can never
    /// lock a project-local one), caps the source of the revision and all its locked
    /// libraries at [`MAX_BUNDLE_SOURCE_BYTES`], and refuses to change a package's kind.
    /// Emits `script.published`.
    ///
    /// The idempotency fingerprint covers the scope, name, kind, and source but not the
    /// resolved dependencies, so an identical retry returns the first revision even if a
    /// library was updated in between.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for a bad or reserved name, digest, kind change,
    /// dependency, or oversized bundle, [`CoreError::AlreadyExists`] when a project-local
    /// package would reuse a workspace name, and [`CoreError::NotFound`] for an unknown
    /// board or dependency.
    pub fn publish_script_revision(
        &mut self,
        ctx: &WriteContext,
        input: &PublishScript,
    ) -> CoreResult<ScriptRevision> {
        check_publish(input, false)?;
        self.write(
            ctx,
            "publish_script",
            &PublishKey::from(input),
            |tx, env| publish_in_tx(tx, env, input),
        )
    }

    /// Seed one built-in `std.*` workspace package as the system actor.
    ///
    /// Idempotent by digest: when the package's latest revision already has this exact
    /// source, nothing is written, so restarting the daemon never duplicates revisions.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] unless the package is a workspace `std.*` package
    /// with a matching digest, or the error of publishing it.
    pub fn seed_builtin_script(&mut self, input: &PublishScript) -> CoreResult<SeededScript> {
        check_publish(input, true)?;
        self.system_write(|tx, env| {
            if let Some(package) = find_package(tx, None, &input.name)?
                && package.latest_revision > 0
            {
                let latest = package_revision(tx, &package, None)?;
                if latest.digest == input.digest && package.kind == input.kind {
                    return Ok(SeededScript {
                        revision: latest,
                        published: false,
                    });
                }
            }
            Ok(SeededScript {
                revision: publish_in_tx(tx, env, input)?,
                published: true,
            })
        })
    }

    /// The revision an earlier publish with `ctx`'s request ID created, if any.
    ///
    /// Only the scope, name, kind, and source of `input` are compared, matching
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

    /// Packages visible from one project (workspace-shared plus its project-local ones), or
    /// every package when `board` is `None`. Workspace packages come first, then project
    /// packages by project name, each ordered by name.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_scripts(&self, board: Option<&str>) -> CoreResult<Vec<ScriptPackage>> {
        self.read(|conn, _| {
            let scope = scope_of(conn, board)?;
            query_packages(
                conn,
                "(?1 IS NULL OR p.board_id IS NULL OR p.board_id = ?1)
                 ORDER BY p.board_id IS NOT NULL, ifnull(b.name, ''), p.name",
                [scope.as_ref().map(BoardId::as_str)],
            )
        })
    }

    /// One revision of a package (its latest when `revision` is `None`), addressed from a
    /// project context (`board`) or from outside any project.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, package, or revision.
    pub fn get_script_revision(
        &self,
        board: Option<&str>,
        address: &str,
        revision: Option<u32>,
    ) -> CoreResult<ScriptDetail> {
        self.read(|conn, _| {
            let scope = scope_of(conn, board)?;
            script_detail(conn, scope.as_ref(), address, revision)
        })
    }

    /// The library revision a lock names, read from a package owned by `board` (`None` for
    /// a workspace package). A lock without a revision ID predates workspace packages, so a
    /// bare name resolves inside the owning project first. See [`resolve_lock`].
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board, package, or revision, and
    /// [`CoreError::InvalidInput`] when the published digest differs from the lock.
    pub fn resolve_script_lock(
        &self,
        board: Option<&str>,
        lock: &LockedDependency,
    ) -> CoreResult<ScriptDetail> {
        self.read(|conn, _| {
            let scope = scope_of(conn, board)?;
            resolve_lock(conn, scope.as_ref(), lock)
        })
    }

    /// One revision by its exact ID.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown revision.
    pub fn script_revision_by_id(&self, id: &ScriptRevisionId) -> CoreResult<ScriptDetail> {
        self.read(|conn, _| revision_by_id(conn, id))
    }

    /// The latest revision of every package visible from a project (or every package), for
    /// resolving `require` at publish time.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn latest_script_revisions(&self, board: Option<&str>) -> CoreResult<Vec<ScriptRevision>> {
        self.read(|conn, _| {
            let scope = scope_of(conn, board)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {REVISION_COLUMNS} FROM {REVISION_FROM}
                 WHERE (?1 IS NULL OR p.board_id IS NULL OR p.board_id = ?1)
                   AND r.revision = p.latest_revision
                 ORDER BY p.board_id IS NOT NULL, p.name"
            ))?;
            let raws = stmt
                .query_map([scope.as_ref().map(BoardId::as_str)], revision_from_row)?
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
        board: Option<&str>,
        address: &str,
        revision: Option<u32>,
    ) -> CoreResult<ScriptBundle> {
        self.read(|conn, _| {
            let scope = scope_of(conn, board)?;
            bundle_of(
                conn,
                script_detail(conn, scope.as_ref(), address, revision)?,
            )
        })
    }

    /// The bundle of an exact revision, as hooks and schedules pin it.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown revision or locked library.
    pub fn load_script_bundle_by_id(&self, id: &ScriptRevisionId) -> CoreResult<ScriptBundle> {
        self.read(|conn, _| bundle_of(conn, revision_by_id(conn, id)?))
    }
}
