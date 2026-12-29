//! Virtual keyboard and pointer for the Wayland smokes (Slice 9G). See `wlinput` for what it
//! does; it drives a Wayland compositor, so it does something on Linux only.

#[cfg(target_os = "linux")]
mod mutter;
#[cfg(target_os = "linux")]
mod wlinput;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    return wlinput::main();
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("iskra-wlinput: only for Wayland, on Linux");
        std::process::ExitCode::FAILURE
    }
}
