use super::{register_bootstrap_tool, ToolRegistry};

pub(super) fn register_bootstrap_tools(registry: &mut ToolRegistry) {
    register_bootstrap_tool(
        registry,
        "pdf_read",
        "Read and extract plain text from a local PDF file path. Long documents are cut after 100000 characters: pass firstPage/lastPage (1-based) to read the other pages.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "firstPage": { "type": "number" },
                "lastPage": { "type": "number" }
            },
            "required": ["path"],
            "additionalProperties": false,
        }),
        true,
        true,
    );
    register_bootstrap_tool(
        registry,
        "arxiv_search",
        "Search arXiv and return a small list of relevant paper metadata. The query is plain words or a title, or uses arXiv field prefixes (ti:, au:, abs:, co:, jr:, cat:, rn:, id:, all:) with AND, OR, ANDNOT, parentheses and quoted phrases, e.g. au:Hinton AND ti:distilling.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "limit": { "type": "number" }
            },
            "required": ["query"],
            "additionalProperties": false,
        }),
        true,
        true,
    );
}
