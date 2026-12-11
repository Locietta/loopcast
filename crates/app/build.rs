fn main() {
    println!("cargo:rerun-if-changed=assets/loopcast.rc");
    println!("cargo:rerun-if-changed=assets/loopcast.ico");
    embed_resource::compile_for("assets/loopcast.rc", ["loopcast"], embed_resource::NONE)
        .manifest_required()
        .expect("compile loopcast icon resource");
}
