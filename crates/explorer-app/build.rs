//! Embeds the Windows application icon resource into `explorer-app.exe`.

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=../../assets/logo.ico");
    #[cfg(target_os = "windows")]
    {
        embed_resource::compile("app.rc", embed_resource::NONE)
            .manifest_required()
            .ok();
    }
}
