//! Builds (once) the static libtorrent-rasterbar and compiles the C shim.
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let tp = dir.join("third_party");
    let install = tp.join("install");
    let lib = install.join("lib");
    println!("cargo:rerun-if-changed=lt/rp_lt.cpp");
    println!("cargo:rerun-if-changed=third_party/build-libtorrent.sh");
    println!("cargo:rerun-if-env-changed=OPENSSL_ROOT_DIR");
    println!("cargo:rerun-if-env-changed=BOOST_ROOT");
    if !lib.join("libtorrent-rasterbar.a").exists() {
        let ok = Command::new(tp.join("build-libtorrent.sh")).status().map(|s| s.success()).unwrap_or(false);
        assert!(ok, "building libtorrent failed (needs cmake, ninja, boost, openssl@4/openssl@3)");
    }

    // Compile flags from libtorrent's .pc (ABI-relevant defines), plus explicit
    // include paths so moving the repository or paths with spaces still build.
    let pc = std::fs::read_to_string(lib.join("pkgconfig/libtorrent-rasterbar.pc")).expect("libtorrent .pc");
    let cflags = pc.lines().find_map(|l| l.strip_prefix("Cflags:")).unwrap_or("");
    let openssl = std::env::var("OPENSSL_ROOT_DIR").unwrap_or_else(|_| {
        if Path::new("/opt/homebrew/opt/openssl@4").exists() {
            "/opt/homebrew/opt/openssl@4".into()
        } else if Path::new("/opt/homebrew/opt/openssl@3").exists() {
            "/opt/homebrew/opt/openssl@3".into()
        } else {
            "/opt/homebrew".into()
        }
    });
    let boost = std::env::var("BOOST_ROOT").unwrap_or_else(|_| "/opt/homebrew/opt/boost".into());
    let mut b = cc::Build::new();
    b.cpp(true).std("c++17").file("lt/rp_lt.cpp").warnings(false);
    b.include(install.join("include"));
    let openssl_inc = Path::new(&openssl).join("include");
    if openssl_inc.exists() {
        b.include(&openssl_inc);
    }
    let boost_inc = Path::new(&boost).join("include");
    if boost_inc.exists() {
        b.include(&boost_inc);
    }
    for f in cflags.split_whitespace() {
        if let Some(d) = f.strip_prefix("-D") {
            let (k, v) = d.split_once('=').map_or((d, None), |(k, v)| (k, Some(v)));
            b.define(k, v);
        } else if let Some(i) = f.strip_prefix("-I") {
            let resolved = i.replace("${prefix}", &install.to_string_lossy());
            let p = Path::new(&resolved);
            if p.exists() && p != install.join("include") && p != openssl_inc && p != boost_inc {
                b.include(p);
            }
        } else if f.starts_with('-') {
            b.flag(f);
        }
    }
    b.compile("rp_lt");

    println!("cargo:rustc-link-search=native={}", lib.display());
    for l in ["torrent-rasterbar", "datachannel-static", "juice-static", "usrsctp"] {
        println!("cargo:rustc-link-lib=static={l}");
    }
    println!("cargo:rustc-link-search=native={}", Path::new(&openssl).join("lib").display());
    println!("cargo:rustc-link-lib=dylib=ssl");
    println!("cargo:rustc-link-lib=dylib=crypto");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rustc-link-lib=framework=SystemConfiguration");
}
