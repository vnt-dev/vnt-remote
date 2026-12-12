//! 编译 Windows 硬件编码桥接层。

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    build_native(&manifest);
}

fn build_native(manifest: &std::path::Path) {
    let sdk = std::env::var_os("VNT_VIDEO_SDK")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../../.cache/native-video/windows-x64"));
    assert!(
        sdk.join("include/vpl/mfxvideo.h").is_file()
            && sdk.join("include/amf/core/Factory.h").is_file()
            && sdk.join("bin/vnt-x264-worker.exe").is_file(),
        "Run python scripts/build-codec-deps.py before building Windows codecs"
    );
    println!("cargo:rerun-if-env-changed=VNT_VIDEO_SDK");
    println!("cargo:rerun-if-changed=native");
    println!(
        "cargo:rerun-if-changed={}",
        sdk.join("bin/vnt-x264-worker.exe").display()
    );
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .flag("/EHsc")
        .flag("/utf-8")
        .include(sdk.join("include"))
        .include(manifest.join("native"))
        .files(
            ["bridge.cpp", "qsv.cpp", "nvenc.cpp", "amf.cpp"]
                .map(|f| manifest.join("native").join(f)),
        )
        .compile("vnt_encoder_native");
    println!(
        "cargo:rustc-link-search=native={}",
        sdk.join("lib").display()
    );
    for name in ["vpl", "d3d11", "dxgi", "d3dcompiler"] {
        println!("cargo:rustc-link-lib={name}");
    }
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let profile = out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(std::path::Path::parent)
        .expect("Cargo profile build directory")
        .to_path_buf();
    // Keep the hardware dispatcher and worker beside the app and its Cargo tests.
    for dir in [out_dir, profile.clone(), profile.join("deps")] {
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["libvpl.dll", "vnt-x264-worker.exe"] {
            let source = sdk.join("bin").join(file);
            let destination = dir.join(file);
            if std::fs::read(&source).ok() != std::fs::read(&destination).ok() {
                std::fs::copy(&source, destination).unwrap();
            }
        }
    }
}
