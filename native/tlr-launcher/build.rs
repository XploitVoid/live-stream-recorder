fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        #[cfg(windows)]
        {
            let mut res = winresource::WindowsResource::new();
            res.set_icon("assets/icon.ico");
            res.set("ProductName", "TikTok LIVE Recorder");
            res.set(
                "FileDescription",
                "Multi-platform local live stream recorder launcher",
            );
            res.set("CompanyName", "XploitVoid");
            res.set("OriginalFilename", "tlr-launcher.exe");
            res.set("LegalCopyright", "MIT License");
            if let Err(e) = res.compile() {
                println!("cargo:warning=winresource skipped: {e}");
            }
        }
    }
}
