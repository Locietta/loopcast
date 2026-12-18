fn main() {
    println!("cargo:rerun-if-changed=assets/loopcast.rc");
    println!("cargo:rerun-if-changed=assets/loopcast.ico");
    // gpui-fast-windows imports TaskDialogIndirect from ComCtl32 v6.
    // Embed the manifest directly into the executable so copied/portable binaries
    // (such as dev-slot copies and release zips) never depend on a sidecar .manifest file.
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!(
        "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );
    embed_resource::compile_for("assets/loopcast.rc", ["loopcast"], embed_resource::NONE)
        .manifest_required()
        .expect("compile loopcast icon resource");
}
