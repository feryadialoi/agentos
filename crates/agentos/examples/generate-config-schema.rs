//! Generates the JSON Schema for `agentos.jsonc` (from the typed
//! configuration model). Run from the repo root:
//!
//! ```sh
//! cargo run -p agentos --example generate-config-schema > docs/schema/agentos.schema.json
//! ```

fn main() {
    let schema = schemars::schema_for!(agentos::config::Config);
    let text = serde_json::to_string_pretty(&schema).expect("serializable schema");
    println!("{text}");
}
