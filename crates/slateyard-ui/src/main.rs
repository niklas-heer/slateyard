//! Slateyard Dioxus desktop executable.
//!
//! Connects to the local daemon (starting it detached when nothing is listening) and opens the
//! desktop window. Closing the window only closes this client; the daemon, leases, hooks, and
//! runner sessions keep running.

use std::path::PathBuf;

use clap::Parser;
use dioxus::desktop::{Config, LogicalSize, WindowBuilder};
use slateyard_client::{SlateyardClient, default_socket_path};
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
    /// Actor label for replies and approvals (defaults to the daemon's operator, the local
    /// OS user, so Approve and Enable pass the operator check).
    #[arg(long, value_name = "NAME")]
    actor: Option<String>,
}

fn main() {
    let args = Args::parse();
    let socket = args.socket.unwrap_or_else(default_socket_path);
    let client = SlateyardClient::with_auto_start(socket, true).with_actor(args.actor.clone());
    let config = AppConfig {
        client,
        initial_project: args.board,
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
