fn main() {
    println!("cargo:rerun-if-env-changed=CODEX_WS_PROXY_VERSION");
    let version = std::env::var("CODEX_WS_PROXY_VERSION")
        .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned());
    println!("cargo:rustc-env=CODEX_WS_PROXY_VERSION={version}");
}
