//! Makes the shared ESP32-S3 linker scripts in `ld/` visible to the final link.
//! `.cargo/config.toml` enables esp-hal's `rwtext_hook.x`/`rwdata_hook.x`
//! includes and `wired_work_ram.x` for every Xtensa image built from this repo.
fn main() {
    let ld = concat!(env!("CARGO_MANIFEST_DIR"), "/../../ld");
    println!("cargo:rerun-if-changed={ld}");
    println!("cargo:rustc-link-search={ld}");
}
