//! Starts Graph Dracula, see Cargo.toml.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> impl std::process::Termination {
    app::main()
}
