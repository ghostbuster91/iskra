fn main() {
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    pkg_config::Config::new()
        .probe("libghostty-vt")
        .expect("libghostty-vt must be discoverable via pkg-config");
}
