//! Boards, channels, and card schemas.

use rusqlite::{Connection, params};
use serde_json::json;
use slateyard_model::{
    BUILTIN_CARD_TYPES, Board, BoardId, CardSchema, Channel, ChannelId, SchemaId,
};

use super::BoardStore;
use super::rows::{
    self, NewEvent, SCHEMA_COLUMNS, TxEnv, board_by_name, find_board, find_channel, insert_event,
    schema_by_id, schema_from_raw, schema_from_row,
};
use crate::error::{CoreError, CoreResult};
use crate::schemas::check_schema_document;
use crate::types::{AddSchema, BoardInit, CreateChannel, InitBoard, WriteContext};

/// Default channel created with every board.
pub const DEFAULT_CHANNEL: &str = "general";

const MAX_NAME_BYTES: usize = 64;

/// Validate board, channel, and card type names: 1–64 bytes of `[A-Za-z0-9._-]`.
pub fn validate_name(kind: &str, name: &str) -> CoreResult<()> {
    let valid_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if name.is_empty() || name.len() > MAX_NAME_BYTES || !valid_chars {
        return Err(CoreError::invalid(format!(
            "{kind} name `{name}` must be 1-{MAX_NAME_BYTES} characters of letters, digits, `.`, `_`, or `-`"
        )));
    }
    Ok(())
}

/// Validate thread labels: 1–64 bytes, no whitespace or control characters.
pub fn validate_label(label: &str) -> CoreResult<()> {
    if label.is_empty()
        || label.len() > MAX_NAME_BYTES
        || label.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(CoreError::invalid(format!(
            "label `{label}` must be 1-{MAX_NAME_BYTES} bytes without whitespace"
        )));
    }
    Ok(())
}

fn insert_channel(
    conn: &Connection,
    env: &TxEnv<'_>,
    board: &Board,
    name: &str,
    default_schema_id: Option<SchemaId>,
) -> CoreResult<Channel> {
    if let Some(schema_id) = &default_schema_id {
        let visible = schema_by_id(conn, schema_id)?
            .is_some_and(|s| s.board_id.as_ref().is_none_or(|b| b == &board.id));
        if !visible {
            return Err(CoreError::not_found("schema", schema_id.as_str()));
        }
    }
    let channel = Channel {
        id: ChannelId::new(env.ids.next_ulid())?,
        board_id: board.id.clone(),
        name: name.to_owned(),
        default_schema_id,
        created_at_ms: env.now.utc_ms,
    };
    conn.execute(
        "INSERT INTO channels (id, board_id, name, default_schema_id, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            channel.id.as_str(),
            board.id.as_str(),
            channel.name,
            channel.default_schema_id.as_ref().map(SchemaId::as_str),
            channel.created_at_ms,
        ],
    )?;
    insert_event(
        conn,
        &env.now,
        &NewEvent {
            kind: "channel.created",
            board_id: Some(&board.id),
            channel_name: Some(&channel.name),
            thread_number: None,
            actor: env.actor,
            entity_id: channel.id.as_str(),
            causal_id: None,
            payload: json!({ "channel_id": channel.id, "name": channel.name }),
        },
    )?;
    Ok(channel)
}

impl BoardStore {
    /// Create a board with its default channel, or return the existing board.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for invalid names.
    pub fn init_board(&mut self, ctx: &WriteContext, input: &InitBoard) -> CoreResult<BoardInit> {
        validate_name("board", &input.name)?;
        let channel_name = input
            .default_channel
            .clone()
            .unwrap_or_else(|| DEFAULT_CHANNEL.to_owned());
        validate_name("channel", &channel_name)?;
        self.write(ctx, "init_board", input, |tx, env| {
            if let Some(board) = find_board(tx, &input.name)? {
                let default_channel = match find_channel(tx, &board.id, &channel_name)? {
                    Some(channel) => channel,
                    None => insert_channel(tx, env, &board, &channel_name, None)?,
                };
                return Ok(BoardInit {
                    board,
                    default_channel,
                    created: false,
                });
            }
            let board = Board {
                id: BoardId::new(env.ids.next_ulid())?,
                name: input.name.clone(),
                repo_root: input.repo_root.clone(),
                git_common_dir: input.git_common_dir.clone(),
                created_at_ms: env.now.utc_ms,
            };
            tx.execute(
                "INSERT INTO boards (id, name, repo_root, git_common_dir, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    board.id.as_str(),
                    board.name,
                    board.repo_root,
                    board.git_common_dir,
                    board.created_at_ms,
                ],
            )?;
            insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "board.created",
                    board_id: Some(&board.id),
                    channel_name: None,
                    thread_number: None,
                    actor: env.actor,
                    entity_id: board.id.as_str(),
                    causal_id: None,
                    payload: json!({ "name": board.name, "repo_root": board.repo_root }),
                },
            )?;
            let default_channel = insert_channel(tx, env, &board, &channel_name, None)?;
            Ok(BoardInit {
                board,
                default_channel,
                created: true,
            })
        })
    }

    /// List all boards in creation order.
    ///
    /// # Errors
    /// Returns a storage error.
    pub fn list_boards(&self) -> CoreResult<Vec<Board>> {
        self.read(|conn, _| rows::list_boards(conn))
    }

    /// Look up a board by name.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] if no board has that name.
    pub fn get_board_by_name(&self, name: &str) -> CoreResult<Board> {
        self.read(|conn, _| board_by_name(conn, name))
    }

    /// Add a channel to a board.
    ///
    /// # Errors
    /// Returns [`CoreError::AlreadyExists`] if the channel exists, or
    /// [`CoreError::NotFound`] for an unknown board or default schema.
    pub fn create_channel(
        &mut self,
        ctx: &WriteContext,
        input: &CreateChannel,
    ) -> CoreResult<Channel> {
        validate_name("channel", &input.name)?;
        self.write(ctx, "create_channel", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            if find_channel(tx, &board.id, &input.name)?.is_some() {
                return Err(CoreError::AlreadyExists {
                    entity: "channel",
                    key: input.name.clone(),
                });
            }
            insert_channel(
                tx,
                env,
                &board,
                &input.name,
                input.default_schema_id.clone(),
            )
        })
    }

    /// List a board's channels in creation order.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_channels(&self, board: &str) -> CoreResult<Vec<Channel>> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            rows::list_channels(conn, &board.id)
        })
    }

    /// Register a new immutable schema revision for a custom card type.
    ///
    /// The document is checked (bounds, local `$ref`s only, meta-schema, compilation) before
    /// the write lock is taken.
    ///
    /// # Errors
    /// Returns [`CoreError::InvalidInput`] for reserved or invalid card type names and
    /// schema errors from [`check_schema_document`].
    pub fn add_schema(&mut self, ctx: &WriteContext, input: &AddSchema) -> CoreResult<CardSchema> {
        validate_name("card type", &input.card_type)?;
        if BUILTIN_CARD_TYPES.contains(&input.card_type.as_str()) {
            return Err(CoreError::invalid(format!(
                "card type `{}` is built in and cannot be redefined",
                input.card_type
            )));
        }
        check_schema_document(&input.card_type, &input.schema)?;
        self.write(ctx, "add_schema", input, |tx, env| {
            let board = board_by_name(tx, &input.board)?;
            let latest: i64 = tx.query_row(
                "SELECT ifnull(max(revision), 0) FROM card_schemas
                 WHERE board_id = ?1 AND card_type = ?2",
                params![board.id.as_str(), input.card_type],
                |row| row.get(0),
            )?;
            let revision = u32::try_from(latest)
                .ok()
                .and_then(|r| r.checked_add(1))
                .ok_or_else(|| CoreError::internal("schema revision overflow"))?;
            let schema = CardSchema {
                id: SchemaId::new(env.ids.next_ulid())?,
                board_id: Some(board.id.clone()),
                card_type: input.card_type.clone(),
                revision,
                schema: input.schema.clone(),
                created_at_ms: env.now.utc_ms,
            };
            tx.execute(
                "INSERT INTO card_schemas (id, board_id, card_type, revision, schema_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    schema.id.as_str(),
                    board.id.as_str(),
                    schema.card_type,
                    schema.revision,
                    serde_json::to_string(&schema.schema)?,
                    schema.created_at_ms,
                ],
            )?;
            insert_event(
                tx,
                &env.now,
                &NewEvent {
                    kind: "schema.added",
                    board_id: Some(&board.id),
                    channel_name: None,
                    thread_number: None,
                    actor: env.actor,
                    entity_id: schema.id.as_str(),
                    causal_id: None,
                    payload: json!({
                        "schema_id": schema.id,
                        "card_type": schema.card_type,
                        "revision": schema.revision,
                    }),
                },
            )?;
            Ok(schema)
        })
    }

    /// List built-in schemas followed by the board's schema revisions.
    ///
    /// # Errors
    /// Returns [`CoreError::NotFound`] for an unknown board.
    pub fn list_schemas(&self, board: &str) -> CoreResult<Vec<CardSchema>> {
        self.read(|conn, _| {
            let board = board_by_name(conn, board)?;
            let mut stmt = conn.prepare(&format!(
                "SELECT {SCHEMA_COLUMNS} FROM card_schemas
                 WHERE board_id IS NULL OR board_id = ?1
                 ORDER BY board_id IS NOT NULL, card_type, revision"
            ))?;
            let raws = stmt
                .query_map([board.id.as_str()], schema_from_row)?
                .collect::<Result<Vec<_>, _>>()?;
            raws.into_iter().map(schema_from_raw).collect()
        })
    }
}
