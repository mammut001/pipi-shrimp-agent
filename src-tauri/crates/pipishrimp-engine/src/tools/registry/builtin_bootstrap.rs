use super::{register_bootstrap_tool, ToolRegistry};

pub(super) fn register_bootstrap_tools(registry: &mut ToolRegistry) {
    register_bootstrap_tool(
        registry,
        "pdf_read",
        "Read and extract plain text from a local PDF file path.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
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
        "Search arXiv and return a small list of relevant paper metadata.",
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
