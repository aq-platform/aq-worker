use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=harness-catalog.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&fs::read_to_string("harness-catalog.json").unwrap()).unwrap();
    let codex = catalog["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "codex")
        .expect("catalog contains Codex");
    let version = codex["cli_version"].as_str().unwrap();
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("codex_version.rs"),
        format!("pub const CODEX_CLI_VERSION: &str = {version:?};\n"),
    )
    .unwrap();
}
