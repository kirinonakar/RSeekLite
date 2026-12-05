fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    // Keep desktop libraries out of short-lived CLI processes until called.
    if msvc {
        for dll in [
            "combase", "comctl32", "comdlg32", "dwmapi", "dwrite", "gdi32", "imm32", "ole32",
            "oleaut32", "opengl32", "shell32", "shlwapi", "uiautomationcore", "user32", "uxtheme",
        ] {
            println!("cargo:rustc-link-arg-bin=RSeekLite=/DELAYLOAD:{dll}.dll");
        }
        println!("cargo:rustc-link-arg-bin=RSeekLite=delayimp.lib");
    }
    slint_build::compile("ui/main-window.slint").expect("compile Slint UI");
    winres::WindowsResource::new()
        .set_icon_with_id("assets/icon.ico", "101")
        .set_manifest_file("app.manifest")
        .set("ProductName", "RSeekLite")
        .set("FileDescription", "RSeekLite file search")
        .set("OriginalFilename", "RSeekLite.exe")
        .compile()
        .expect("embed Windows resources");
    if msvc {
        // The launcher links the manifest and version info without the app library.
        let resources = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap())
            .join("resource.lib");
        println!("cargo:rustc-link-arg-bin=RSeekLite-cli={}", resources.display());
    }
}
