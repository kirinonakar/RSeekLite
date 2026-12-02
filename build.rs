fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=app.manifest");
    slint_build::compile("ui/main-window.slint").expect("compile Slint UI");
    winres::WindowsResource::new()
        .set_icon_with_id("assets/icon.ico", "101")
        .set_manifest_file("app.manifest")
        .set("ProductName", "RSeekLite")
        .set("FileDescription", "RSeekLite file search")
        .set("OriginalFilename", "RSeekLite.exe")
        .compile()
        .expect("embed Windows resources");
}
