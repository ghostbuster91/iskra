//! `iskra-gui`: a themed multi-pane GPU client attached to `iskra-server`.
//!
//! The GUI itself is `iskra_gui::app::AppCore`, which knows no window system. This binary puts a
//! window around it: Wayland on Linux (`wayland/`, ADR-0003), AppKit on macOS (`macos/`,
//! ADR-0041). What the two do alike is in `shell`.

mod shell;

// Its key translation is plain data, tested wherever the tests run.
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(target_os = "linux")]
mod wayland;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("iskra-gui has a window shell for Linux (Wayland) and macOS only");

fn main() -> std::process::ExitCode {
    if iskra_version::requested() {
        println!(
            "{}",
            iskra_version::line("iskra-gui", iskra_proto::PROTOCOL_VERSION)
        );
        return std::process::ExitCode::SUCCESS;
    }

    let startup = shell::Startup::from_env();
    #[cfg(target_os = "linux")]
    return wayland::run(startup);
    #[cfg(target_os = "macos")]
    return macos::run(startup);
}
