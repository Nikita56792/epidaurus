//! Optional ONNX Runtime C++ shim for neural stereo-to-spatial stem separation
//! (HTDemucs 6-stem / 4-stem with Apple CoreML Execution Provider + CPU fallback).
use std::env;
use std::path::Path;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(have_ort)");
    println!("cargo:rerun-if-env-changed=REALGAME_ORT_PREFIX");
    println!("cargo:rerun-if-changed=ort/rp_ort.cpp");

    let prefix = env::var("REALGAME_ORT_PREFIX")
        .unwrap_or_else(|_| "/opt/homebrew/opt/onnxruntime".to_string());
    let inc = Path::new(&prefix).join("include/onnxruntime");
    let lib = Path::new(&prefix).join("lib");
    if !inc.join("onnxruntime_c_api.h").exists() || !lib.exists() {
        println!(
            "cargo:warning=ONNX Runtime not found at {prefix}: neural stereo upmix disabled (DSP upmix remains available)"
        );
        return;
    }

    let mut b = cc::Build::new();
    b.cpp(true)
        .std("c++17")
        .file("ort/rp_ort.cpp")
        .include(&inc)
        .warnings(false);
    if inc.join("coreml_provider_factory.h").exists() {
        b.define("RP_HAVE_COREML", "1");
    }
    b.compile("rp_ort");

    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=dylib=onnxruntime");
    println!("cargo:rustc-cfg=have_ort");
}
