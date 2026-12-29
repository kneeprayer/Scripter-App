use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/vision_ocr_bridge.swift");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let obj_path = out_dir.join("vision_ocr_bridge.o");
    let lib_path = out_dir.join("libvision_ocr_bridge.a");

    // Without an explicit target swiftc uses the build machine's macOS version as the minimum.
    // Keep in sync with LSMinimumSystemVersion in build-app.sh.
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64".to_owned(),
        Ok(other) => other.to_owned(),
        Err(_) => panic!("CARGO_CFG_TARGET_ARCH not set"),
    };

    let status = Command::new("swiftc")
        .args(["-target", &format!("{arch}-apple-macosx14.0")])
        .args([
            "-O",
            "-parse-as-library",
            "-emit-object",
            "src/vision_ocr_bridge.swift",
            "-o",
        ])
        .arg(&obj_path)
        .status()
        .expect("failed to invoke swiftc");
    assert!(status.success(), "swiftc failed to compile vision_ocr_bridge.swift");

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar");
    assert!(ar_status.success(), "ar failed to create libvision_ocr_bridge.a");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=vision_ocr_bridge");
    println!("cargo:rustc-link-search=native=/usr/lib/swift");
    println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    println!("cargo:rustc-link-lib=framework=Vision");
    println!("cargo:rustc-link-lib=framework=CoreGraphics");
    println!("cargo:rustc-link-lib=framework=Foundation");
    println!("cargo:rustc-link-lib=framework=AVFoundation");
    println!("cargo:rustc-link-lib=framework=ApplicationServices");
}
