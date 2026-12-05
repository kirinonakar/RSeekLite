#![windows_subsystem = "windows"]

#[cfg(target_env = "msvc")]
mod delay_load;

fn main() {
    rseeklite::launch();
}
