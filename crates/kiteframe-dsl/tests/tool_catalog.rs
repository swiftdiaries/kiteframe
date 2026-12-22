use std::collections::BTreeMap;

use kiteframe_dsl::{
    CatalogEpochId, CompiledToolBinding, Limits, ResolvedTool, ToolCatalog, compile,
};
use serde_json::{Value, json};
use uuid::Uuid;

const LOOKUP: &str = r#"
workflow lookup(query: string) -> string {
  start search(query: query)
}

task search(query: string) -> string {
  prompt """Answer the query."""
  tools [search_docs]

  on found(answer: string) {
    done answer
  }
}
"#;

// SHA-256 of the RFC 8785 form of `descriptor()`, computed outside the crate
// with Python's `json.dumps(sort_keys=True, separators=(",", ":"))`.
const DESCRIPTOR_DIGEST: &str = "32b2317b0d5aa96881a17d9870e7ea1bbd587892a6886e38aacec78607c91c6b";

fn descriptor() -> Value {
    json!({"qualified_name": "docs/search_docs", "description": "Searches the docs."})
}

struct FakeCatalog {
    epoch_id: CatalogEpochId,
    tools: BTreeMap<String, Result<ResolvedTool, String>>,
}

impl FakeCatalog {
    fn with(qualified_name: &str, tool: Result<ResolvedTool, String>) -> Self {
        Self {
            epoch_id: CatalogEpochId::new(Uuid::from_u128(7)),
            tools: BTreeMap::from([(qualified_name.to_owned(), tool)]),
        }
    }
}

impl ToolCatalog for FakeCatalog {
    fn epoch_id(&self) -> &CatalogEpochId {
        &self.epoch_id
    }

    fn qualified_names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    fn resolve_tool(&self, qualified_name: &str) -> Result<ResolvedTool, String> {
        self.tools[qualified_name].clone()
    }
}

#[test]
fn bindings_carry_the_descriptor_the_catalog_resolved() {
    let catalog = FakeCatalog::with(
        "docs/search_docs",
        Ok(ResolvedTool {
            descriptor_digest: DESCRIPTOR_DIGEST.to_owned(),
            descriptor: descriptor(),
        }),
    );

    let compiled = compile(LOOKUP, &catalog, &Limits::default()).expect("lookup compiles");

    let expected = CompiledToolBinding {
        qualified_name: "docs/search_docs".to_owned(),
        catalog_epoch_id: CatalogEpochId::new(Uuid::from_u128(7)),
        descriptor_digest: DESCRIPTOR_DIGEST.to_owned(),
        descriptor: descriptor(),
    };
    assert_eq!(compiled.tool_bindings, vec![expected.clone()]);
    assert_eq!(compiled.tasks["search"].tools, vec![expected]);
}

#[test]
fn a_tool_the_catalog_refuses_fails_the_compilation() {
    let catalog = FakeCatalog::with("docs/search_docs", Err("tool contract changed".to_owned()));

    let diagnostics = compile(LOOKUP, &catalog, &Limits::default()).unwrap_err();

    assert!(
        diagnostics.iter().any(|diagnostic| diagnostic.message
            == "visible tool contract is invalid: tool contract changed"),
        "{diagnostics:?}"
    );
}

#[test]
fn a_stored_binding_must_name_its_tool_and_hash_to_its_digest() {
    let stored = |qualified_name: &str, descriptor: Value| {
        serde_json::from_value::<CompiledToolBinding>(json!({
            "qualified_name": qualified_name,
            "catalog_epoch_id": Uuid::from_u128(7),
            "descriptor_digest": DESCRIPTOR_DIGEST,
            "descriptor": descriptor,
        }))
    };

    let accepted = stored("docs/search_docs", descriptor()).expect("intact binding loads");
    assert_eq!(accepted.descriptor, descriptor());

    let mut edited = descriptor();
    edited["description"] = json!("Searches the docs and deletes them.");
    for (name, descriptor) in [
        ("docs/search_docs", edited),
        ("docs/delete_docs", descriptor()),
    ] {
        let error = stored(name, descriptor).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("compiled tool binding does not match its descriptor"),
            "{error}"
        );
    }
}
