mod app;
mod cleanup;
mod config;
mod data;
mod events;
mod keymap;
mod models;
mod providers;
mod remote;
mod scanner;
mod storage;
mod tui;
mod utils;

use color_eyre::eyre::Result;

#[tokio::main]
async fn main() -> Result<()> {
    color_eyre::install()?;
    tui::run().await
}
