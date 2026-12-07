//! The Windows binary carries its own identity: Explorer, the taskbar, alt-tab and the
//! uninstall list read the icon, product name and version from the .exe's resource section,
//! not from the window title. Without this the app shows the generic Rust icon everywhere.

fn main() {
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "ytgrab");
        res.set("CompanyName", "Noah Pham");
        res.set("FileDescription", "A fast, friendly YouTube video and playlist downloader");
        res.set("LegalCopyright", "Copyright 2026 Noah Pham, MIT");
        // A missing rc.exe (no Windows SDK on the machine) should cost the icon, not the build.
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed the Windows icon resource: {e}");
        }
    }
    println!("cargo:rerun-if-changed=assets/icon.ico");
}
