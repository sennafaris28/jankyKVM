//! Windows: embed `jankykvm.manifest` (see there) with the MSVC linker's own
//! options, so no resource compiler or extra crate is needed.

fn main() {
    println!("cargo::rerun-if-changed=jankykvm.manifest");
    let is = |k: &str, v: &str| std::env::var(k).is_ok_and(|x| x == v);
    if is("CARGO_CFG_TARGET_OS", "windows") && is("CARGO_CFG_TARGET_ENV", "msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").expect("set by cargo");
        println!("cargo::rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo::rustc-link-arg-bins=/MANIFESTINPUT:{dir}/jankykvm.manifest");
    }
}
