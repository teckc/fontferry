fn main() -> Result<(), Box<dyn std::error::Error>> {
    tauri_build::build();
    // tauri-winres links the Common Controls v6 manifest to binaries only.
    // The updater rehearsal also loads Tauri's native menu imports on Windows.
    if std::env::var("CARGO_CFG_TARGET_OS")? == "windows"
        && std::env::var("CARGO_CFG_TARGET_ENV")? == "msvc"
    {
        let resource = std::path::PathBuf::from(std::env::var("OUT_DIR")?).join("resource.lib");
        println!("cargo:rustc-link-arg-examples={}", resource.display());
    }
    Ok(())
}
