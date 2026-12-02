//! Memory map. `TEL_SLOT=app` or `TEL_SLOT=golden` links the logger into a boot loader slot
//! (see `crates/tel-boot`); without it the program takes the whole flash, as the bench
//! programs do.

fn main() {
    let (origin, length) = match std::env::var("TEL_SLOT").as_deref() {
        Ok("app") => (tel_boot::APP_BASE, tel_boot::APP_LEN - tel_boot::FOOTER_LEN as u32),
        Ok("golden") => (tel_boot::GOLDEN_BASE, tel_boot::GOLDEN_LEN - tel_boot::FOOTER_LEN as u32),
        Ok(other) => panic!("TEL_SLOT must be app or golden, not {other}"),
        Err(_) => (tel_boot::BOOT_BASE, 256 * 1024),
    };
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let map = format!(
        "MEMORY\n{{\n  FLASH : ORIGIN = {origin:#010x}, LENGTH = {length}\n  RAM : ORIGIN = 0x20000000, LENGTH = 272K\n}}\n"
    );
    std::fs::write(out.join("memory.x"), map).unwrap();
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-env-changed=TEL_SLOT");
    println!("cargo:rerun-if-changed=build.rs");
}
