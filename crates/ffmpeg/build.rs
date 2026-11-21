use std::env;
use std::path::PathBuf;

fn main() {
    let prefix =
        env::var("REALGAME_FFMPEG_PREFIX").unwrap_or_else(|_| "/opt/homebrew".to_string());
    let include = format!("{prefix}/include");

    println!("cargo:rustc-link-search=native={prefix}/lib");
    for lib in ["avformat", "avcodec", "avutil", "swscale", "swresample"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
    println!("cargo:rerun-if-env-changed=REALGAME_FFMPEG_PREFIX");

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
        .clang_arg(format!("-I{include}"))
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
