fn main() {
    println!("cargo:rerun-if-changed=../../Cargo.toml");
    let manifest = include_str!("../../Cargo.toml");
    let version = manifest
        .lines()
        .find_map(|s| s.strip_prefix("version = "))
        .expect("server version");
    println!(
        "cargo:rustc-env=HEYA_SERVER_VERSION={}",
        version.trim_matches('"')
    );
}
