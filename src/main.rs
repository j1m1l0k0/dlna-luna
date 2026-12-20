//! Desktop entry point.
//!
//! Release builds use the Windows GUI subsystem so no console window appears.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

fn main() -> ExitCode {
    dlna_luna::app::run_desktop()
}
