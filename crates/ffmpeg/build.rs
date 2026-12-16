use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let default_prefix = dir.join("third_party/install");
    println!("cargo:rerun-if-changed=third_party/build-ffmpeg.sh");
    println!("cargo:rerun-if-env-changed=REALGAME_FFMPEG_PREFIX");

    let prefix = match env::var("REALGAME_FFMPEG_PREFIX") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => {
            if !default_prefix.join("lib/libavformat.dylib").exists() {
                let ok = Command::new(dir.join("third_party/build-ffmpeg.sh"))
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                assert!(
                    ok,
                    "building LGPL FFmpeg failed (needs clang, make, pkg-config, dav1d, opus, openssl)"
                );
            }
            default_prefix
        }
    };
    let include = prefix.join("include");

    println!("cargo:rustc-link-search=native={}", prefix.join("lib").display());
    for lib in ["avformat", "avcodec", "avutil", "swscale", "swresample"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }

    let wrapper = r#"
#include <libavformat/avformat.h>
#include <libavcodec/avcodec.h>
#include <libavcodec/bsf.h>
#include <libavutil/pixdesc.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/hdr_dynamic_metadata.h>
#include <libavutil/dovi_meta.h>
#include <libavutil/channel_layout.h>
#include <libavutil/opt.h>
#include <libavutil/error.h>
#include <libavutil/imgutils.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_videotoolbox.h>
#include <libavutil/display.h>
#include <libswscale/swscale.h>
#include <libswresample/swresample.h>
"#;

    let sdk = String::from_utf8_lossy(
        &std::process::Command::new("xcrun")
            .args(["--show-sdk-path"])
            .output()
            .expect("failed to run xcrun")
            .stdout,
    )
    .trim()
    .to_string();

    let bindings = bindgen::Builder::default()
        .header_contents("wrapper.h", wrapper)
        .clang_arg(format!("-I{}", include.display()))
        .clang_arg("-isysroot".to_string())
        .clang_arg(sdk.clone())
        .clang_arg("-Wno-everything")
        .allowlist_function("av.*|ff_.*|sws_.*|swr_.*")
        .allowlist_type("AV.*|FF.*|av.*|Sws.*|Swr.*")
        .allowlist_var("AV.*|av.*|FF.*|ff.*|SWS_.*|SWR_.*|sws_.*|swr_.*")
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("failed to generate FFmpeg bindings");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out.join("bindings.rs"))
        .expect("failed to write bindings.rs");
}
