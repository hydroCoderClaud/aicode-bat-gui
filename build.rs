fn main() {
    #[cfg(windows)]
    {
        if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
            return;
        }
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "zysAITools");
        res.set("FileDescription", "zysAITools");
        res.set("OriginalFilename", "zysAITools.exe");
        res.set("InternalName", "zysAITools");
        res.set_icon("assets/app.ico");
        res.compile().expect("Failed to compile Windows resources");
    }
}
