use std::collections::BTreeMap;

use crate::ModelError;

/// Provider names for the Kiteframe tool names of one request.
///
/// Providers accept only tool names made of `[a-zA-Z0-9_-]` up to a length
/// limit, while Kiteframe qualifies MCP tools as `{alias}/{tool}`. A provider
/// name replaces every other character with `_` and keeps the first
/// `max_chars` characters, so `docs/search` becomes `docs_search`. Two
/// Kiteframe names that map to one provider name fail the request instead of
/// letting the reply call the wrong tool.
pub(crate) struct ToolNames {
    api: &'static str,
    max_chars: usize,
    to_provider: BTreeMap<String, String>,
    to_kiteframe: BTreeMap<String, String>,
}

impl ToolNames {
    /// `api` names the provider API in collision errors.
    pub(crate) const fn new(api: &'static str, max_chars: usize) -> Self {
        Self {
            api,
            max_chars,
            to_provider: BTreeMap::new(),
            to_kiteframe: BTreeMap::new(),
        }
    }

    pub(crate) fn provider(&mut self, kiteframe: &str) -> Result<String, ModelError> {
        if let Some(provider) = self.to_provider.get(kiteframe) {
            return Ok(provider.clone());
        }
        let provider = kiteframe
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                    character
                } else {
                    '_'
                }
            })
            .take(self.max_chars)
            .collect::<String>();
        if let Some(other) = self.to_kiteframe.get(&provider) {
            return Err(ModelError::Protocol(format!(
                "tools {other} and {kiteframe} both map to the {} tool name {provider}",
                self.api
            )));
        }
        self.to_kiteframe
            .insert(provider.clone(), kiteframe.to_owned());
        self.to_provider
            .insert(kiteframe.to_owned(), provider.clone());
        Ok(provider)
    }

    /// The Kiteframe name for a name in the reply. A name the request never
    /// sent is returned unchanged, so a reply that calls a tool by its
    /// Kiteframe name, such as `docs/search`, still resolves to that tool;
    /// any other unsent name is left for the caller to reject.
    pub(crate) fn kiteframe<'a>(&'a self, provider: &'a str) -> &'a str {
        self.to_kiteframe
            .get(provider)
            .map_or(provider, String::as_str)
    }
}
