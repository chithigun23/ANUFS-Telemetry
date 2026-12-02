//! The boot loader's memory map: the first sector of flash only.

fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default());
    let map = "MEMORY\n{\n  FLASH : ORIGIN = 0x08000000, LENGTH = 8K\n  RAM : ORIGIN = 0x20000000, LENGTH = 272K\n}\n";
    if std::fs::write(out.join("memory.x"), map).is_ok() {
        println!("cargo:rustc-link-search={}", out.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
}
