use std::{env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=harness-catalog.json");
    let catalog: serde_json::Value =
        serde_json::from_str(&fs::read_to_string("harness-catalog.json").unwrap()).unwrap();
    let mut constants = String::new();
    for harness in catalog["harnesses"].as_array().unwrap() {
        let name = harness["name"].as_str().unwrap().to_uppercase();
        let version = harness["cli_version"].as_str().unwrap();
        constants.push_str(&format!(
            "pub const {name}_CLI_VERSION: &str = {version:?};\n"
        ));
    }
    let antigravity = catalog["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == "antigravity")
        .unwrap();
    let parser = antigravity["observations"][0]["parser"]["id"]
        .as_str()
        .unwrap();
    constants.push_str(&format!(
        "pub const ANTIGRAVITY_PARSER_ID: &str = {parser:?};\n"
    ));
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("codex_version.rs"),
        constants,
    )
    .unwrap();
}
