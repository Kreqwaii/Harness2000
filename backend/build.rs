fn main() {
    println!("cargo:rerun-if-changed=migrations");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=native_stt/SttBridge.h");
    println!("cargo:rerun-if-changed=native_stt/SttBridge.cpp");
    println!("cargo:rerun-if-changed=native_stt/include/whisper.h");
    println!("cargo:rerun-if-changed=native_notify/NotifyBridge.h");
    println!("cargo:rerun-if-changed=native_notify/NotifyBridge.cpp");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let manifest_path =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("app.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );

        cc::Build::new()
            .cpp(true)
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/EHsc")
            .flag_if_supported("/utf-8")
            .include("native_stt")
            .include("native_stt/include")
            .file("native_stt/SttBridge.cpp")
            .compile("harness_native_stt");

        cc::Build::new()
            .cpp(true)
            .flag_if_supported("/std:c++17")
            .flag_if_supported("/EHsc")
            .flag_if_supported("/utf-8")
            .include("native_notify")
            .file("native_notify/NotifyBridge.cpp")
            .compile("harness_native_notify");

        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=oleaut32");
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=uuid");
        println!("cargo:rustc-link-lib=ksuser");
        println!("cargo:rustc-link-lib=advapi32");
        println!("cargo:rustc-link-lib=runtimeobject");
        println!("cargo:rustc-link-lib=shell32");
        println!("cargo:rustc-link-lib=winmm");
    }
}

