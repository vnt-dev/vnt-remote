// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let _sentry = vnt_crash::init(env!("CARGO_BIN_NAME"));
    vnt_remote_lib::run()
}
