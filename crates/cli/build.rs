//! Gives the Windows executable its icon.

fn main() {
    println!("cargo:rerun-if-changed=../app/assets/baleya.rc");
    println!("cargo:rerun-if-changed=../app/assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile(
            "../app/assets/baleya.rc",
            embed_resource::ParamsIncludeDirs(["../app/assets"]),
        )
        .manifest_optional()
        .unwrap();
    }
}
