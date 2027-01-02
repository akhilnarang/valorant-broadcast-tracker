//! Builds the FFmpeg libraries and the C code that calls them.

use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo::rerun-if-env-changed=VBT_FFMPEG_SOURCE");
    println!("cargo::rerun-if-changed=build-ffmpeg.sh");
    println!("cargo::rerun-if-changed=src/decode.c");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let built = Command::new("./build-ffmpeg.sh").arg(&out).status();
    assert!(built.unwrap().success(), "decode/build-ffmpeg.sh failed");
    cc::Build::new()
        .file("src/decode.c")
        .include(out.join("include"))
        .compile("decode");
    println!(
        "cargo::rustc-link-search=native={}",
        out.join("lib").display()
    );
    for library in ["avcodec", "swscale", "avutil"] {
        println!("cargo::rustc-link-lib=static={library}");
    }
}
