fn main() {
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=src/dictation.m");
        println!("cargo:rerun-if-changed=Info.plist");
        cc::Build::new()
            .file("src/dictation.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("pie_dictation");
        for framework in ["Speech", "AVFoundation", "AppKit"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("ios") {
        println!("cargo:rerun-if-changed=src/ios.m");
        cc::Build::new()
            .file("src/ios.m")
            // Also embed framework link directives for Xcode's static library build.
            .flag("-fmodules")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("pie_ios");
        println!("cargo:rustc-link-lib=framework=AVFoundation");
        println!("cargo:rustc-link-lib=framework=QuartzCore");
    }
    tauri_build::build()
}
