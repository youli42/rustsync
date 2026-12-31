#[path = "../scripts/ui_dist.rs"]
mod ui_dist;

fn main() {
    if cfg!(feature = "media-library") {
        tauri_build::build();
    } else {
        println!("cargo:rerun-if-changed=../scripts/ui_dist.rs");
        println!("cargo:rerun-if-changed=capabilities");
        let assets = ui_dist::without_library(std::path::Path::new("../desktop-ui")).unwrap();
        // Preserve CLI overrides such as Android identifiers. Only change the embedded asset root.
        let mut config: serde_json::Value = std::env::var("TAURI_CONFIG").map_or_else(
            |_| serde_json::json!({}),
            |json| serde_json::from_str(&json).unwrap(),
        );
        config["build"]["frontendDist"] = serde_json::json!(assets);
        println!("cargo:rustc-env=TAURI_CONFIG={config}");
        let attrs =
            tauri_build::Attributes::new().capabilities_path_pattern("./capabilities/*.json");
        tauri_build::try_build(attrs).expect("build without media library");
    }
}
