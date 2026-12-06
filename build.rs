fn main() {
    println!("cargo:rerun-if-changed=assets/LanAudio.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winres::WindowsResource::new();
        resource.set_icon("assets/LanAudio.ico");
        resource.set("ProductName", "LanAudio");
        resource.set("FileDescription", "LanAudio - low-latency LAN audio");
        resource.set("LegalCopyright", "Copyright (c) 2026 LanAudio contributors");
        resource
            .compile()
            .expect("failed to compile the Windows icon resource");
    }
}
