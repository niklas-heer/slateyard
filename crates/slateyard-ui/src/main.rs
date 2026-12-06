//! Slateyard Dioxus desktop executable.
//!
//! Connects to the local daemon (starting it detached when nothing is listening) and opens the
//! desktop window. Closing the window only closes this client; the daemon, leases, hooks, and
//! runner sessions keep running.

use std::path::PathBuf;

use clap::Parser;
use dioxus::desktop::{Config, LogicalSize, WindowBuilder};
use slateyard_client::{SlateyardClient, default_socket_path};
use slateyard_model::ThreadNumber;
use slateyard_ui::state::{Tab, ThreadRef};
use slateyard_ui::{App, AppConfig, styles};

/// Slateyard desktop workspace.
#[derive(Debug, Parser)]
#[command(name = "slateyard-ui", version, about = "Slateyard desktop workspace")]
struct Args {
    /// Daemon socket path (defaults to the standard Slateyard socket).
    #[arg(long, value_name = "PATH")]
    socket: Option<PathBuf>,
    /// Project to preselect in the project chips. Every project stays one click away.
    #[arg(long, alias = "project", value_name = "NAME")]
    board: Option<String>,
    /// Tab to open first (`overview`, `thread`, `attention`, `sessions`, `automations`, `stats`).
    #[arg(long, value_enum, default_value_t = TabArg::Overview)]
    tab: TabArg,
    /// Thread to open immediately, formatted as `project#number` (for example `api#1`).
    #[arg(long, value_name = "PROJECT#N", value_parser = parse_thread_ref)]
    thread: Option<ThreadRef>,
    /// Actor label for replies and approvals (defaults to the daemon's operator, the local
    /// OS user, so Approve and Enable pass the operator check).
    #[arg(long, value_name = "NAME")]
    actor: Option<String>,
}

/// Starting tab flag for `slateyard-ui`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum TabArg {
    Overview,
    Thread,
    Attention,
    Sessions,
    Automations,
    Stats,
}

impl From<TabArg> for Tab {
    fn from(arg: TabArg) -> Self {
        match arg {
            TabArg::Overview => Self::Overview,
            TabArg::Thread => Self::Thread,
            TabArg::Attention => Self::Attention,
            TabArg::Sessions => Self::Sessions,
            TabArg::Automations => Self::Automations,
            TabArg::Stats => Self::Stats,
        }
    }
}

fn parse_thread_ref(raw: &str) -> Result<ThreadRef, String> {
    let Some((board, number)) = raw.split_once('#') else {
        return Err("expected PROJECT#NUMBER, for example api#1".to_owned());
    };
    if board.is_empty() {
        return Err("project name cannot be empty".to_owned());
    }
    let parsed: u64 = number
        .parse()
        .map_err(|_| format!("invalid thread number `{number}`"))?;
    let number =
        ThreadNumber::new(parsed).map_err(|_| "thread number must be positive".to_owned())?;
    Ok(ThreadRef::new(board, number))
}

fn main() {
    let args = Args::parse();
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let client = SlateyardClient::with_auto_start(socket, true).with_actor(args.actor.clone());
    let config = AppConfig {
        client,
        initial_project: args.board,
        initial_tab: args.tab.into(),
        initial_thread: args.thread,
        actor: args.actor,
    };
    let window = WindowBuilder::new()
        .with_title("Slateyard")
        .with_inner_size(LogicalSize::new(1280.0, 840.0));
    let desktop = Config::new()
        .with_window(window)
        .with_menu(None)
        .with_disable_context_menu(true)
        .with_background_color(styles::BACKGROUND_RGBA)
        .with_custom_head(styles::head());
    dioxus::LaunchBuilder::desktop()
        .with_cfg(desktop)
        .with_context(config)
        .launch(App);
}
