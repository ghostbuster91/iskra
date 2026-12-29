//! `iskra-gui`: a themed multi-pane GPU client attached to `iskra-server`.
//!
//! The GUI itself is `iskra_gui::app::AppCore`, which knows no window system. This binary puts a
//! Wayland window around it (`wayland/`, ADR-0003). What any window shell would do the same way
//! is in `shell`.

mod shell;
mod wayland;

fn main() -> std::process::ExitCode {
    if iskra_version::requested() {
        println!(
            "{}",
            iskra_version::line("iskra-gui", iskra_proto::PROTOCOL_VERSION)
        );
        return std::process::ExitCode::SUCCESS;
    }

    wayland::run(shell::Startup::from_env())
}
