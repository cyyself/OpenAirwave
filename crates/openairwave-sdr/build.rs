fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let dirs: &[&str] = if arch == "x86_64" {
            &["/usr/local/lib", "/opt/homebrew/lib"]
        } else {
            &["/opt/homebrew/lib", "/usr/local/lib"]
        };
        for dir in dirs {
            let p = std::path::Path::new(dir);
            if p.join("libSoapySDR.dylib").exists() || p.join("libSoapySDR.a").exists() {
                println!("cargo:rustc-link-search=native={dir}");
                break;
            }
        }
    }
    println!("cargo:rustc-link-lib=SoapySDR");
}
