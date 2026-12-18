//! Exports the compile target triple, which `crate::TARGET` and the QEMU manifest lookup read, and embeds the VZ
//! helper's manifest, which exists only once a helper is released: `OUT_DIR/vz-helper-manifest.toml` is empty until
//! then.

use std::path::Path;

const VZ_HELPER_MANIFEST: &str = "vz-helper-manifest.toml";

fn main() {
    let target = std::env::var("TARGET").expect("cargo sets TARGET for build scripts");
    println!("cargo:rustc-env=DEVVM_TARGET={target}");

    let out = std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for build scripts");
    let text = match std::fs::read_to_string(VZ_HELPER_MANIFEST) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => panic!("cannot read {VZ_HELPER_MANIFEST}: {e}"),
    };
    std::fs::write(Path::new(&out).join(VZ_HELPER_MANIFEST), text).expect("the embedded VZ helper manifest");
    // A path that does not exist would rerun this script on every build; the directory notices the manifest appear.
    println!("cargo:rerun-if-changed=.");
}
