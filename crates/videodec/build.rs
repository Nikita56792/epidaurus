//! Optional Fraunhofer VVdeC (H.266/VVC): bindings are generated when its
//! headers are found (Homebrew `vvdec`, or REALGAME_VVDEC_PREFIX); otherwise
//! VVC falls back to FFmpeg's native decoder.
use std::env;
use std::path::{Path, PathBuf};

fn main() {
    // Compile native Apple Silicon Metal Dolby Vision Profile 5 RPU renderer.
    println!("cargo:rerun-if-changed=metal/dovi_metal.mm");
    cc::Build::new()
        .file("metal/dovi_metal.mm")
        .cpp(true)
        .flag("-ObjC++")
        .flag("-fobjc-arc")
        .flag("-std=c++17")
        .warnings(false)
        .compile("rp_dovi_mtl");
    println!("cargo:rustc-link-lib=framework=Metal");
    println!("cargo:rustc-link-lib=framework=CoreVideo");
    println!("cargo:rustc-link-lib=framework=Foundation");

    println!("cargo::rustc-check-cfg=cfg(have_vvdec)");
    println!("cargo:rerun-if-env-changed=REALGAME_VVDEC_PREFIX");
    let prefix =
        env::var("REALGAME_VVDEC_PREFIX").unwrap_or_else(|_| "/opt/homebrew/opt/vvdec".to_string());
    let header = Path::new(&prefix).join("include/vvdec/vvdec.h");
    if !header.exists() {
        println!("cargo:warning=VVdeC not found at {prefix}: H.266 uses FFmpeg's decoder");
        return;
    }
    println!("cargo:rerun-if-changed={}", header.display());
    println!("cargo:rustc-link-search=native={prefix}/lib");
    println!("cargo:rustc-link-lib=dylib=vvdec");
    println!("cargo:rustc-cfg=have_vvdec");

    let sdk = String::from_utf8_lossy(
        &std::process::Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
            .expect("xcrun")
            .stdout,
    )
    .trim()
    .to_string();
    let bindings = bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{prefix}/include"))
        .clang_arg("-isysroot")
        .clang_arg(sdk)
        .clang_arg("-Wno-everything")
        .allowlist_function("vvdec_.*")
        .allowlist_type("vvdec.*")
        .allowlist_var("VVDEC_.*")
        .generate()
        .expect("failed to generate VVdeC bindings");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out.join("vvdec.rs"))
        .expect("write vvdec.rs");
}
