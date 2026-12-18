fn main() {
    #[cfg(windows)]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("app_icon.ico");
        res.set("ProductName", "Audio Converter Pro");
        res.set("FileDescription", "Audio Converter Pro — Any Audio/Video to MP3");
        res.set("CompanyName", "MediaTools");
        res.set("LegalCopyright", "GPL-3.0");
        if let Err(e) = res.compile() {
            eprintln!("Warning: failed to compile Windows resource: {e}");
        }
    }
}
