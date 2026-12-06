//! Sandboxed Lua 5.4 evaluation producing a [`ScriptPlan`].
//!
//! Every run gets a fresh VM with only `string`, `table`, `math`, and `utf8`, no file,
//! process, network, or bytecode access, a heap cap, an instruction budget, a wall-clock
//! check, a mutation cap, and an output cap. Reads go through a [`SnapshotReader`]; writes
//! are only recorded as [`ProposedMutation`]s for the daemon to validate and commit.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use mlua::chunk::ChunkMode;
use mlua::serde::{DeserializeOptions, SerializeOptions};
use mlua::{
    Function, HookTriggers, Lua, LuaOptions, LuaSerdeExt as _, Scope, StdLib, Table, Value, VmState,
};
use serde::{Deserialize, Serialize};
use slateyard_model::{
    Board, Card, FleetThread, ProposedMutation, ScriptPlan, Thread, ThreadNumber, ThreadState,
};

use crate::{HOST_MODULE, LuaRuntimeError, REMOVED_GLOBALS};

/// VM instructions between instruction-hook callbacks.
const HOOK_INTERVAL: u32 = 10_000;

/// Registry key of the per-run `require` cache.
const LOADED_KEY: &str = "slateyard.loaded";

/// Read request served from the pinned board snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "query", rename_all = "snake_case")]
pub enum SnapshotQuery {
    /// One thread by board-local number.
    Thread {
        /// Thread number.
        id: ThreadNumber,
    },
    /// Threads matching every given filter.
    Threads {
        /// Channel name.
        channel: Option<String>,
        /// Lifecycle state.
        state: Option<ThreadState>,
        /// Attached label.
        label: Option<String>,
        /// External key (matches threads in any state).
        #[serde(default)]
        external_key: Option<String>,
    },
    /// Cards on one thread.
    Cards {
        /// Thread number.
        thread: ThreadNumber,
        /// Card type filter.
        card_type: Option<String>,
        /// Newest first instead of oldest first.
        order_newest: bool,
        /// Maximum number of cards.
        limit: Option<u32>,
    },
    /// Every registered project.
    Projects,
    /// Threads across every project, most recently updated first.
    FleetThreads {
        /// Lifecycle state.
        state: Option<ThreadState>,
        /// Maximum number of threads.
        limit: Option<u32>,
    },
}

/// Answer to a [`SnapshotQuery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", content = "value", rename_all = "snake_case")]
pub enum SnapshotReply {
    /// Thread lookup result (boxed to keep the reply enum small).
    Thread(Option<Box<Thread>>),
    /// Thread list.
    Threads(Vec<Thread>),
    /// Card list.
    Cards(Vec<Card>),
    /// Project list.
    Projects(Vec<Board>),
    /// Threads across projects.
    FleetThreads(Vec<FleetThread>),
    /// The query was understood but could not be answered; raised as a Lua error.
    Error(String),
}

/// Read-only access to the pinned board snapshot.
pub trait SnapshotReader {
    /// Answer one snapshot query.
    ///
    /// # Errors
    /// Returns an error when the host cannot answer at all; the run then stops.
    fn query(&self, query: SnapshotQuery) -> Result<SnapshotReply, LuaRuntimeError>;
}

/// Per-run resource limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionLimits {
    /// Lua heap cap in bytes.
    pub memory_bytes: usize,
    /// VM instruction budget.
    pub max_instructions: u64,
    /// Maximum number of proposed mutations.
    pub max_mutations: u32,
    /// Maximum size of the serialized plan in bytes.
    pub max_output_bytes: usize,
    /// Wall-clock timeout in milliseconds.
    pub timeout_ms: u64,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            memory_bytes: 16 * 1024 * 1024,
            max_instructions: 2_000_000,
            max_mutations: 50,
            max_output_bytes: 256 * 1024,
            timeout_ms: 5_000,
        }
    }
}

/// What started a script run, as `slateyard.context().trigger` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerContext {
    /// `manual`, `hook`, or `schedule`.
    pub kind: String,
    /// Hook or schedule name, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Kind of the triggering event (`card.posted`, `schedule.tick`, and so on), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<String>,
    /// Schedule mode (`project_fanout` or `workspace_digest`), for scheduled runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// Where and why a script runs, as `slateyard.context()` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptContext {
    /// Project the run acts on, or `None` for a workspace digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// What started the run.
    #[serde(default)]
    pub trigger: TriggerContext,
    /// Whether write functions are disabled (workspace digests).
    #[serde(default)]
    pub read_only: bool,
}

/// Everything one script run needs besides snapshot reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionContext {
    /// Actor the run acts as (`slateyard.actor()`).
    pub actor: String,
    /// Pinned civil time in UTC epoch milliseconds (`slateyard.now()`).
    pub now_ms: i64,
    /// Package name of the entry script.
    pub entry_name: String,
    /// Entry script source; must return a function.
    pub entry_source: String,
    /// Digest-locked library sources by package name.
    pub libraries: BTreeMap<String, String>,
    /// Argument passed to the entry function.
    pub input: serde_json::Value,
    /// Resource limits.
    pub limits: ExecutionLimits,
    /// Project, trigger, and read-only flag of the run.
    #[serde(default)]
    pub context: ScriptContext,
}

/// Mutable per-run state shared by the hook and host functions through Lua app data.
struct RunState {
    started: Instant,
    timeout: Duration,
    instructions: u64,
    limits: ExecutionLimits,
    mutations: Vec<ProposedMutation>,
    /// Sticky failure: once set, the run cannot recover, even through `pcall`.
    abort: Option<LuaRuntimeError>,
    loading: Vec<String>,
}

/// Run a script in a fresh sandboxed VM and return its plan.
///
/// # Errors
/// Returns a [`LuaRuntimeError`] when the script fails, exceeds a limit, or a snapshot
/// read fails. A failed run proposes nothing.
pub fn run_script(
    ctx: &ExecutionContext,
    reader: &dyn SnapshotReader,
) -> Result<ScriptPlan, LuaRuntimeError> {
    let lua = new_vm(ctx).map_err(|error| internal(&error))?;
    let outcome = lua.scope(|scope| {
        install_host(&lua, scope, ctx, reader)?;
        lua.set_memory_limit(ctx.limits.memory_bytes)?;
        let entry: Value = lua
            .load(ctx.entry_source.as_str())
            .set_name(format!("={}", ctx.entry_name))
            .set_mode(ChunkMode::Text)
            .eval()?;
        let Value::Function(entry) = entry else {
            return Err(mlua::Error::runtime(format!(
                "{} must return a function, got {}",
                ctx.entry_name,
                entry.type_name()
            )));
        };
        let input = lua.to_value_with(&ctx.input, serialize_options())?;
        let output: Value = entry.call(input)?;
        lua.from_value_with::<serde_json::Value>(output, DeserializeOptions::new())
            .map_err(|error| {
                mlua::Error::runtime(format!("result is not JSON-compatible: {error}"))
            })
    });
    let mut state = lua
        .remove_app_data::<RunState>()
        .ok_or_else(|| LuaRuntimeError::Worker {
            message: "sandbox run state disappeared".to_owned(),
        })?;
    if let Some(abort) = state.abort.take() {
        return Err(abort);
    }
    let result = outcome.map_err(|error| classify(&error, &state.limits))?;
    let plan = ScriptPlan {
        result,
        mutations: state.mutations,
    };
    let size = serde_json::to_vec(&plan)
        .map_err(|error| LuaRuntimeError::Script {
            message: format!("plan is not serializable: {error}"),
        })?
        .len();
    if size > state.limits.max_output_bytes {
        return Err(LuaRuntimeError::OutputTooLarge {
            limit: state.limits.max_output_bytes,
        });
    }
    Ok(plan)
}

fn new_vm(ctx: &ExecutionContext) -> mlua::Result<Lua> {
    let lua = Lua::new_with(
        StdLib::STRING | StdLib::TABLE | StdLib::MATH | StdLib::UTF8,
        LuaOptions::default(),
    )?;
    let globals = lua.globals();
    for name in REMOVED_GLOBALS {
        globals.raw_set(*name, Value::Nil)?;
    }
    let string: Table = globals.raw_get("string")?;
    string.raw_set("dump", Value::Nil)?;

    lua.set_app_data(RunState {
        started: Instant::now(),
        timeout: Duration::from_millis(ctx.limits.timeout_ms),
        instructions: 0,
        limits: ctx.limits.clone(),
        mutations: Vec::new(),
        abort: None,
        loading: Vec::new(),
    });
    let interval = u32::try_from(ctx.limits.max_instructions)
        .unwrap_or(HOOK_INTERVAL)
        .clamp(1, HOOK_INTERVAL);
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(interval),
        move |lua, _debug| {
            let Some(mut state) = lua.app_data_mut::<RunState>() else {
                return Ok(VmState::Continue);
            };
            state.instructions = state.instructions.saturating_add(u64::from(interval));
            if state.abort.is_none() {
                if state.instructions > state.limits.max_instructions {
                    state.abort = Some(LuaRuntimeError::InstructionBudget {
                        limit: state.limits.max_instructions,
                    });
                } else if state.started.elapsed() > state.timeout {
                    state.abort = Some(LuaRuntimeError::Timeout {
                        timeout_ms: state.limits.timeout_ms,
                    });
                }
            }
            state.abort.as_ref().map_or(Ok(VmState::Continue), |abort| {
                Err(mlua::Error::runtime(abort.to_string()))
            })
        },
    )?;
    install_protected_calls(&lua)?;
    Ok(lua)
}

/// Wrap `pcall`/`xpcall` so a sticky abort (budget, timeout, memory, mutation cap) cannot
/// be swallowed by the script.
fn install_protected_calls(lua: &Lua) -> mlua::Result<()> {
    let globals = lua.globals();
    let protected_call: Function = globals.raw_get("pcall")?;
    let handled_call: Function = globals.raw_get("xpcall")?;
    let aborted = lua.create_function(|lua, (ok, error): (bool, Value)| {
        let Some(mut state) = lua.app_data_mut::<RunState>() else {
            return Ok(false);
        };
        if !ok
            && state.abort.is_none()
            && let Value::String(message) = error
            && message.as_bytes().as_ref() == b"not enough memory"
        {
            state.abort = Some(LuaRuntimeError::MemoryLimit {
                limit: state.limits.memory_bytes,
            });
        }
        Ok(state.abort.is_some())
    })?;
    let wrappers: Table = lua
        .load(
            r#"
local raw_pcall, raw_xpcall, aborted = ...
local pack, unpack = table.pack, table.unpack
local function settle(results)
  if aborted(results[1], results[2]) then
    error(results[2], 0)
  end
  if not results[1] and type(results[2]) == "userdata" then
    results[2] = tostring(results[2])
  end
  return unpack(results, 1, results.n)
end
return {
  pcall = function(...) return settle(pack(raw_pcall(...))) end,
  xpcall = function(...) return settle(pack(raw_xpcall(...))) end,
}
"#,
        )
        .set_name("=sandbox")
        .call((protected_call, handled_call, aborted))?;
    globals.raw_set("pcall", wrappers.raw_get::<Function>("pcall")?)?;
    globals.raw_set("xpcall", wrappers.raw_get::<Function>("xpcall")?)?;
    Ok(())
}

fn install_host<'scope, 'env: 'scope>(
    lua: &Lua,
    scope: &'scope Scope<'scope, 'env>,
    ctx: &'env ExecutionContext,
    reader: &'env dyn SnapshotReader,
) -> mlua::Result<()> {
    let api = lua.create_table()?;
    install_reads(&api, scope, ctx, reader)?;
    install_fleet_reads(&api, scope, ctx, reader)?;
    install_writes(lua, &api)?;
    if ctx.context.read_only {
        disable_writes(lua, &api)?;
    }
    lua.globals().raw_set(HOST_MODULE, api.clone())?;
    install_require(lua, scope, ctx, api)
}

/// Snapshot reads: `thread`, `threads`, `cards`, `actor`, `now`.
fn install_reads<'scope, 'env: 'scope>(
    api: &Table,
    scope: &'scope Scope<'scope, 'env>,
    ctx: &'env ExecutionContext,
    reader: &'env dyn SnapshotReader,
) -> mlua::Result<()> {
    api.raw_set(
        "thread",
        scope.create_function(move |lua, id: u64| {
            match ask(
                lua,
                reader,
                SnapshotQuery::Thread {
                    id: thread_number(id)?,
                },
            )? {
                SnapshotReply::Thread(thread) => lua.to_value_with(&thread, serialize_options()),
                other => unexpected(&other),
            }
        })?,
    )?;
    api.raw_set(
        "threads",
        scope.create_function(move |lua, filter: Option<Table>| {
            let query = threads_query(filter)?;
            match ask(lua, reader, query)? {
                SnapshotReply::Threads(threads) => lua.to_value_with(&threads, serialize_options()),
                other => unexpected(&other),
            }
        })?,
    )?;
    api.raw_set(
        "cards",
        scope.create_function(move |lua, (id, filter): (u64, Option<Table>)| {
            let query = cards_query(thread_number(id)?, filter)?;
            match ask(lua, reader, query)? {
                SnapshotReply::Cards(cards) => lua.to_value_with(&cards, serialize_options()),
                other => unexpected(&other),
            }
        })?,
    )?;
    api.raw_set(
        "actor",
        scope.create_function(move |_, ()| Ok(ctx.actor.clone()))?,
    )?;
    api.raw_set("now", scope.create_function(move |_, ()| Ok(ctx.now_ms))?)
}

/// Context and workspace reads: `context`, `qualify`, `projects`, `fleet_threads`.
fn install_fleet_reads<'scope, 'env: 'scope>(
    api: &Table,
    scope: &'scope Scope<'scope, 'env>,
    ctx: &'env ExecutionContext,
    reader: &'env dyn SnapshotReader,
) -> mlua::Result<()> {
    api.raw_set(
        "context",
        scope.create_function(move |lua, ()| {
            let context = serde_json::json!({
                "project": ctx.context.project,
                "trigger": ctx.context.trigger,
                "actor": ctx.actor,
                "now_ms": ctx.now_ms,
                "read_only": ctx.context.read_only,
            });
            lua.to_value_with(&context, serialize_options())
        })?,
    )?;
    api.raw_set(
        "qualify",
        scope.create_function(move |_, (id, project): (u64, Option<String>)| {
            let number = thread_number(id)?;
            let project = project
                .or_else(|| ctx.context.project.clone())
                .ok_or_else(|| {
                    mlua::Error::runtime(
                        "slateyard.qualify: this run has no project; pass one as the second \
                         argument",
                    )
                })?;
            Ok(format!("{project}#{number}"))
        })?,
    )?;
    api.raw_set(
        "projects",
        scope.create_function(
            move |lua, ()| match ask(lua, reader, SnapshotQuery::Projects)? {
                SnapshotReply::Projects(projects) => {
                    let projects: Vec<_> = projects
                        .into_iter()
                        .map(|board| {
                            serde_json::json!({
                                "name": board.name,
                                "repo_root": board.repo_root,
                                "created_at_ms": board.created_at_ms,
                            })
                        })
                        .collect();
                    lua.to_value_with(&projects, serialize_options())
                }
                other => unexpected(&other),
            },
        )?,
    )?;
    api.raw_set(
        "fleet_threads",
        scope.create_function(move |lua, filter: Option<Table>| {
            let query = fleet_threads_query(filter)?;
            match ask(lua, reader, query)? {
                SnapshotReply::FleetThreads(threads) => {
                    let threads: Vec<_> = threads
                        .into_iter()
                        .map(|item| {
                            let mut thread = serde_json::to_value(&item.thread)
                                .unwrap_or(serde_json::Value::Null);
                            if let Some(fields) = thread.as_object_mut() {
                                fields.insert("project".to_owned(), item.board.into());
                            }
                            thread
                        })
                        .collect();
                    lua.to_value_with(&threads, serialize_options())
                }
                other => unexpected(&other),
            }
        })?,
    )
}

fn fleet_threads_query(filter: Option<Table>) -> mlua::Result<SnapshotQuery> {
    let Some(filter) = filter else {
        return Ok(SnapshotQuery::FleetThreads {
            state: None,
            limit: None,
        });
    };
    check_keys(&filter, "slateyard.fleet_threads", &["state", "limit"])?;
    let state: Option<String> = filter.raw_get("state")?;
    Ok(SnapshotQuery::FleetThreads {
        state: state.as_deref().map(parse_state).transpose()?,
        limit: filter.raw_get("limit")?,
    })
}

/// Names of the host functions that propose mutations.
const WRITE_FUNCTIONS: &[&str] = &["post", "label", "unlabel", "renew", "release"];

/// Replace every write function with one that fails: a read-only run (a workspace digest)
/// reports instead of acting.
fn disable_writes(lua: &Lua, api: &Table) -> mlua::Result<()> {
    for name in WRITE_FUNCTIONS {
        let message = format!(
            "slateyard.{name}: this run is read-only (a workspace digest reports, it does not \
             change projects); return the findings instead"
        );
        api.raw_set(
            *name,
            lua.create_function(move |_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::runtime(message.clone()))
            })?,
        )?;
    }
    Ok(())
}

fn threads_query(filter: Option<Table>) -> mlua::Result<SnapshotQuery> {
    let Some(filter) = filter else {
        return Ok(SnapshotQuery::Threads {
            channel: None,
            state: None,
            label: None,
            external_key: None,
        });
    };
    check_keys(
        &filter,
        "slateyard.threads",
        &["channel", "state", "label", "external_key"],
    )?;
    let state: Option<String> = filter.raw_get("state")?;
    Ok(SnapshotQuery::Threads {
        channel: filter.raw_get("channel")?,
        state: state.as_deref().map(parse_state).transpose()?,
        label: filter.raw_get("label")?,
        external_key: filter.raw_get("external_key")?,
    })
}

fn cards_query(thread: ThreadNumber, filter: Option<Table>) -> mlua::Result<SnapshotQuery> {
    let Some(filter) = filter else {
        return Ok(SnapshotQuery::Cards {
            thread,
            card_type: None,
            order_newest: false,
            limit: None,
        });
    };
    check_keys(&filter, "slateyard.cards", &["type", "order", "limit"])?;
    let order_newest = match filter.raw_get::<Option<String>>("order")?.as_deref() {
        None | Some("oldest") => false,
        Some("newest") => true,
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "slateyard.cards: order must be \"oldest\" or \"newest\", got {other:?}"
            )));
        }
    };
    Ok(SnapshotQuery::Cards {
        thread,
        card_type: filter.raw_get("type")?,
        order_newest,
        limit: filter.raw_get("limit")?,
    })
}

/// Proposed mutations: `post`, `label`, `unlabel`, `renew`, `release`.
fn install_writes(lua: &Lua, api: &Table) -> mlua::Result<()> {
    api.raw_set(
        "post",
        lua.create_function(|lua, (id, card_type, body): (u64, String, Table)| {
            if card_type.trim().is_empty() {
                return Err(mlua::Error::runtime(
                    "slateyard.post: card type must not be empty",
                ));
            }
            let data: serde_json::Value =
                lua.from_value_with(Value::Table(body), DeserializeOptions::new())?;
            propose(
                lua,
                ProposedMutation::PostCard {
                    thread: thread_number(id)?,
                    card_type,
                    data,
                },
            )
        })?,
    )?;
    api.raw_set(
        "label",
        lua.create_function(|lua, (id, label): (u64, String)| {
            let thread = thread_number(id)?;
            propose(
                lua,
                ProposedMutation::AddLabel {
                    thread,
                    label: label_name(label)?,
                },
            )
        })?,
    )?;
    api.raw_set(
        "unlabel",
        lua.create_function(|lua, (id, label): (u64, String)| {
            let thread = thread_number(id)?;
            propose(
                lua,
                ProposedMutation::RemoveLabel {
                    thread,
                    label: label_name(label)?,
                },
            )
        })?,
    )?;
    api.raw_set(
        "renew",
        lua.create_function(|lua, (id, ttl_secs): (u64, Option<u64>)| {
            propose(
                lua,
                ProposedMutation::RenewLease {
                    thread: thread_number(id)?,
                    ttl_secs,
                },
            )
        })?,
    )?;
    api.raw_set(
        "release",
        lua.create_function(|lua, (id, opts): (u64, Option<Table>)| {
            let (done, keep_session) = match opts {
                Some(opts) => {
                    check_keys(&opts, "slateyard.release", &["done", "keep_session"])?;
                    (
                        opts.raw_get::<Option<bool>>("done")?.unwrap_or(false),
                        opts.raw_get::<Option<bool>>("keep_session")?
                            .unwrap_or(false),
                    )
                }
                None => (false, false),
            };
            propose(
                lua,
                ProposedMutation::ReleaseLease {
                    thread: thread_number(id)?,
                    done,
                    keep_session,
                },
            )
        })?,
    )
}

/// `require(name)` serves the host API or a locked library, evaluated once per run.
fn install_require<'scope, 'env: 'scope>(
    lua: &Lua,
    scope: &'scope Scope<'scope, 'env>,
    ctx: &'env ExecutionContext,
    api: Table,
) -> mlua::Result<()> {
    lua.set_named_registry_value(LOADED_KEY, lua.create_table()?)?;
    let require = scope.create_function(move |lua, name: String| {
        if name == HOST_MODULE {
            return Ok(Value::Table(api.clone()));
        }
        let loaded: Table = lua.named_registry_value(LOADED_KEY)?;
        let cached: Value = loaded.raw_get(name.as_str())?;
        if !cached.is_nil() {
            return Ok(cached);
        }
        let Some(source) = ctx.libraries.get(&name) else {
            return Err(mlua::Error::runtime(format!(
                "require: no locked library named {name:?}"
            )));
        };
        let cycle = lua.app_data_mut::<RunState>().is_some_and(|mut state| {
            let cycle = state.loading.contains(&name);
            if !cycle {
                state.loading.push(name.clone());
            }
            cycle
        });
        if cycle {
            return Err(mlua::Error::runtime(format!(
                "require: {name:?} requires itself through other libraries"
            )));
        }
        let result: mlua::Result<Value> = lua
            .load(source.as_str())
            .set_name(format!("={name}"))
            .set_mode(ChunkMode::Text)
            .call(name.as_str());
        if let Some(mut state) = lua.app_data_mut::<RunState>() {
            state.loading.retain(|entry| entry != &name);
        }
        let module = match result? {
            Value::Nil => Value::Boolean(true),
            other => other,
        };
        loaded.raw_set(name.as_str(), module.clone())?;
        Ok(module)
    })?;
    lua.globals().raw_set("require", require)
}

fn ask(
    lua: &Lua,
    reader: &dyn SnapshotReader,
    query: SnapshotQuery,
) -> mlua::Result<SnapshotReply> {
    match reader.query(query) {
        Ok(SnapshotReply::Error(message)) => Err(mlua::Error::runtime(message)),
        Ok(reply) => Ok(reply),
        Err(error) => {
            let message = error.to_string();
            if let Some(mut state) = lua.app_data_mut::<RunState>() {
                state.abort.get_or_insert(error);
            }
            Err(mlua::Error::runtime(message))
        }
    }
}

fn unexpected(reply: &SnapshotReply) -> mlua::Result<Value> {
    Err(mlua::Error::runtime(format!(
        "snapshot returned an unexpected reply: {reply:?}"
    )))
}

fn propose(lua: &Lua, mutation: ProposedMutation) -> mlua::Result<()> {
    let mut state = lua
        .app_data_mut::<RunState>()
        .ok_or_else(|| mlua::Error::runtime("sandbox run state is missing"))?;
    let limit = state.limits.max_mutations;
    if state.mutations.len() < usize::try_from(limit).unwrap_or(usize::MAX) {
        state.mutations.push(mutation);
        return Ok(());
    }
    let error = LuaRuntimeError::MutationLimit { limit };
    let message = error.to_string();
    state.abort.get_or_insert(error);
    drop(state);
    Err(mlua::Error::runtime(message))
}

fn thread_number(id: u64) -> mlua::Result<ThreadNumber> {
    ThreadNumber::new(id).map_err(|error| mlua::Error::runtime(error.to_string()))
}

fn label_name(label: String) -> mlua::Result<String> {
    if label.trim().is_empty() {
        Err(mlua::Error::runtime("label name must not be empty"))
    } else {
        Ok(label)
    }
}

fn parse_state(state: &str) -> mlua::Result<ThreadState> {
    match state {
        "open" => Ok(ThreadState::Open),
        "done" => Ok(ThreadState::Done),
        "cancelled" => Ok(ThreadState::Cancelled),
        other => Err(mlua::Error::runtime(format!(
            "thread state must be \"open\", \"done\", or \"cancelled\", got {other:?}"
        ))),
    }
}

fn check_keys(table: &Table, function: &str, allowed: &[&str]) -> mlua::Result<()> {
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let known = match &key {
            Value::String(key) => allowed
                .iter()
                .any(|name| key.as_bytes().as_ref() == name.as_bytes()),
            _ => false,
        };
        if !known {
            return Err(mlua::Error::runtime(format!(
                "{function}: unknown option {}; expected one of {}",
                key.to_string()
                    .unwrap_or_else(|_| key.type_name().to_owned()),
                allowed.join(", ")
            )));
        }
    }
    Ok(())
}

const fn serialize_options() -> SerializeOptions {
    SerializeOptions::new()
        .serialize_none_to_null(false)
        .serialize_unit_to_null(false)
}

fn internal(error: &mlua::Error) -> LuaRuntimeError {
    LuaRuntimeError::Worker {
        message: format!("could not set up the Lua sandbox: {error}"),
    }
}

fn classify(error: &mlua::Error, limits: &ExecutionLimits) -> LuaRuntimeError {
    if is_memory_error(error) {
        return LuaRuntimeError::MemoryLimit {
            limit: limits.memory_bytes,
        };
    }
    LuaRuntimeError::Script {
        message: readable(error),
    }
}

fn is_memory_error(error: &mlua::Error) -> bool {
    match error {
        mlua::Error::MemoryError(_) => true,
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            is_memory_error(cause)
        }
        _ => false,
    }
}

/// First meaningful line of an error, without the traceback.
fn readable(error: &mlua::Error) -> String {
    match error {
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            readable(cause)
        }
        other => {
            let text = other.to_string();
            text.lines()
                .find(|line| !line.trim().is_empty() && !line.starts_with("stack traceback"))
                .unwrap_or("unknown error")
                .trim_start_matches("runtime error: ")
                .trim_start_matches("syntax error: ")
                .to_owned()
        }
    }
}
