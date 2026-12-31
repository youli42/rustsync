#[path = "scripts/ui_dist.rs"]
mod ui_dist;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=scripts/ui_dist.rs");
    // The daemon never exposes native pages, regardless of the desktop feature set.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        ui_dist::without_library(std::path::Path::new("desktop-ui")).unwrap();
    }
}
