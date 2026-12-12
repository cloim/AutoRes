//! Windowless entry point for the scheduled watcher, so the one-minute task never flashes a console.
#![windows_subsystem = "windows"]

fn main() {
    std::process::exit(autores::cli::main_with_args(std::env::args().collect()));
}
