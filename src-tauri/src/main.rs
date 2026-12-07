// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    queryfolio_lib::exec_disclaimed::exec_if_requested();
    queryfolio_lib::run()
}
