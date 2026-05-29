mod app;
mod cleanup;
mod config;
mod keymap;
mod models;
mod providers;
mod remote;
mod scanner;
mod storage;
mod tui;
mod utils;

use color_eyre::eyre::Result;

fn main() -> Result<()> {
    color_eyre::install()?;
    tui::run()
}
