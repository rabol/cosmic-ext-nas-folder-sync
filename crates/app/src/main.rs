//! NAS Folder Sync – COSMIC desktop app.
//!
//! Manages shares and sync pairs (written to `config.toml`) and shows live status from the
//! `nas-folder-syncd` background service over D-Bus.

mod app;
mod daemon;
mod forms;
mod pages;
mod sidebar;

use cosmic::iced::{Limits, Size};

fn main() -> cosmic::iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,cosmic_ext_nas_folder_sync=info".into()),
        )
        .init();

    let flags = app::Flags {
        open_conflicts: std::env::args().any(|a| a == "--conflicts"),
    };
    let settings = cosmic::app::Settings::default()
        .size(Size::new(980.0, 720.0))
        .size_limits(Limits::NONE.min_width(420.0).min_height(360.0));
    cosmic::app::run::<app::App>(settings, flags)
}
