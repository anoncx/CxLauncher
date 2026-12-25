#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

slint::include_modules!();

mod app;
mod auth;
mod cli;
mod client;
mod crash;
mod download;
#[cfg(test)]
mod e2e;
mod game;
mod hooks;
mod install;
mod mc;
mod mcp;
mod net;
mod paths;
mod share;
mod shortcut;
mod skin;
mod store;
mod sys;
mod update;

fn main() {
    if cli::parse(std::env::args().skip(1)).mcp {
        std::process::exit(mcp::relay::run());
    }
    if let Err(e) = app::run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
