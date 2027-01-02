fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    // `src/ffi.rs` is written by hand against the headers of 1.1. Another major version lays
    // structs out and numbers options differently, and nothing would say so until the terminal
    // misbehaved.
    pkg_config::Config::new()
        .range_version("1.1.0".."2.0.0")
        .probe("libghostty-vt")
        .expect("libghostty-vt 1.x (1.1 or later) must be discoverable via pkg-config");
}
