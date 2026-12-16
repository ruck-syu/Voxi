// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // SAFETY: configure the process before Tauri starts any worker threads.
    unsafe { voxi_tiny_native::configure_candle_threads() };
    voxi_lib::run()
}
