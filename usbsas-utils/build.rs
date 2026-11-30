use std::{env, path::Path};

fn main() {
    // Default to the directory where cargo puts the binaries of this build.
    // OUT_DIR is <target dir>/[<triple>/]<profile>/build/usbsas-utils-<hash>/out,
    // so this follows CARGO_TARGET_DIR, --target and custom profiles.
    let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");
    let default_bin_path = Path::new(&out_dir)
        .ancestors()
        .nth(3)
        .expect("unexpected OUT_DIR layout")
        .to_str()
        .expect("non UTF-8 target directory")
        .to_owned()
        + "/";

    let bin_path = env::var("USBSAS_BIN_PATH").unwrap_or(default_bin_path);
    println!("cargo:rustc-env=USBSAS_BIN_PATH={bin_path}");
    println!("cargo:rerun-if-env-changed=USBSAS_BIN_PATH");

    println!("cargo:rerun-if-env-changed=USBSAS_CONFIG");
}
