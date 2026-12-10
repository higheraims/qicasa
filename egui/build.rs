//! Windows only: embed the app icon and version info into the exe. A no-op on
//! every other target, and a warning (not an error) if no resource compiler is
//! found, so the build still produces a working exe without the icon.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../icons/qicasa.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../icons/qicasa.ico");
    res.set("FileDescription", "qicasa");
    res.set("ProductName", "qicasa");
    if let Err(e) = res.compile() {
        println!("cargo:warning=could not embed the Windows icon and version info: {e}");
    }
}
