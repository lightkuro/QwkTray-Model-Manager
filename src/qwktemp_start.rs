//! QwkTemp.exe starts here: the helper is in bin/qwktemp.rs. Linux needs none, so there it's a program that does nothing
//! (and no package has it).
#![windows_subsystem = "windows"]

#[cfg(windows)]
#[path = "bin/qwktemp.rs"]
mod helper;

fn main() {
    #[cfg(windows)]
    helper::main();
}
