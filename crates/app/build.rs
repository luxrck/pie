fn main() {
    #[cfg(target_os = "macos")]
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            println!("cargo:rerun-if-changed=Info.plist");
            apple(
                "macos",
                &["dictation.m"],
                &["Speech", "AVFoundation", "AppKit"],
            );
        }
        Ok("ios") => apple(
            "ios",
            &["webview.m", "pairing.m"],
            &["AVFoundation", "QuartzCore"],
        ),
        _ => {}
    }
    tauri_build::build()
}

#[cfg(target_os = "macos")]
fn apple(os: &str, sources: &[&str], frameworks: &[&str]) {
    let mut build = cc::Build::new();
    build.flag("-fobjc-arc").flag("-fblocks");
    if os == "ios" {
        // Embed framework link directives for Xcode's static library build.
        build.flag("-fmodules");
    }
    for source in sources {
        let path = format!("src/{os}/{source}");
        println!("cargo:rerun-if-changed={path}");
        build.file(path);
    }
    build.compile(&format!("pie_{os}"));
    for framework in frameworks {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
