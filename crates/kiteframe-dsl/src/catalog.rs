use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Identifies the catalog generation a definition was compiled against.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct CatalogEpochId(Uuid);

impl CatalogEpochId {
    #[must_use]
    pub const fn new(value: Uuid) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_uuid(&self) -> &Uuid {
        &self.0
    }
}

/// The tools a principal can see when a definition is compiled.
///
/// Kiteframe's `ToolCatalogSnapshot` is the production catalog; the crate's
/// tests use an in-memory one.
pub trait ToolCatalog {
    fn epoch_id(&self) -> &CatalogEpochId;

    /// Every visible qualified name, such as `docs/search`.
    fn qualified_names(&self) -> Vec<&str>;

    /// Returns one visible tool after re-checking its descriptor against the
    /// catalog's digests. An error is a message the compiler shows to the
    /// author; it fails the compilation.
    fn resolve_tool(&self, qualified_name: &str) -> Result<ResolvedTool, String>;
}

/// A visible tool's normalized descriptor JSON and the digest that pins it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedTool {
    pub descriptor_digest: String,
    pub descriptor: Value,
}
