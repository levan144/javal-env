//! `javal-env-app`: the Javal Env desktop window.

// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    javal_env_app::run();
}
