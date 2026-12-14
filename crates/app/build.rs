//! Gives the Windows executable its icon.

fn main() {
    println!("cargo:rerun-if-changed=assets/baleya.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile(
            "assets/baleya.rc",
            embed_resource::ParamsIncludeDirs(["assets"]),
        )
        .manifest_optional()
        .unwrap();
    }
}
