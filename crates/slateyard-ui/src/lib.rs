//! Slateyard Dioxus desktop UI.
//!
//! The crate splits into a display-independent layer and a thin Dioxus layer:
//!
//! - [`state`], [`activity`], [`automations`], [`lease`], [`cards`], [`format`], [`attach`],
//!   [`notify`], [`stats`], and [`live`] hold all data loading, filtering, countdown,
//!   notification, and formatting logic. They are plain Rust and are unit
//!   tested without a display server.
//! - [`views`] renders that state with Dioxus `rsx!` and wires user actions back to the
//!   daemon through [`slateyard_client::SlateyardClient`].
//!
//! The app shows every project at once. Shared project chips and a search box narrow each
//! view at render time; nothing locks the window to one project.
//!
//! The app holds no state of record. Every view renders the latest daemon snapshot, and every
//! write goes to the daemon before the next snapshot shows its effect.

pub mod activity;
pub mod attach;
pub mod automations;
pub mod cards;
pub mod format;
pub mod lease;
pub mod live;
pub mod notify;
pub mod state;
pub mod stats;
pub mod styles;
pub mod views;

pub use views::{App, AppConfig};
