use std::sync::Arc;

use super::{ToolHandlerOutput, ToolMetadata, ToolRegistry};
use crate::file_ops::{
    create_directory_for_tool, read_file_range_for_tool, resolve_path as resolve_tool_path,
    write_file_for_tool,
};

/// Entries `list_files` returns at most: one listing of a folder with thousands of files
/// otherwise fills the context window.
const LIST_MAX_ENTRIES: usize = 300;

/// `entries` are sorted `📁 name` / `📄 name` lines.
fn render_listing(mut entries: Vec<String>) -> String {
    let total = entries.len();
    if total <= LIST_MAX_ENTRIES {
        return entries.join("\n");
    }
    let mut kinds: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for e in &entries {
        let kind = match e.strip_prefix("📄 ") {
            None => "folders".to_string(),
            Some(name) => match std::path::Path::new(name).extension() {
                Some(x) => format!("*.{}", x.to_string_lossy()),
                None => "no extension".to_string(),
            },
        };
        *kinds.entry(kind).or_default() += 1;
    }
    let mut kinds: Vec<(String, usize)> = kinds.into_iter().collect();
    kinds.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let counts: Vec<String> = kinds
        .iter()
        .take(6)
        .map(|(k, n)| format!("{n} {k}"))
        .collect();
    entries.truncate(LIST_MAX_ENTRIES);
    format!(
        "{}\n[{LIST_MAX_ENTRIES} of {total} entries shown; in all: {}. Use glob_search or a narrower path to see the rest.]",
        entries.join("\n"),
        counts.join(", ")
    )
}

#[cfg(test)]
mod listing_tests {
    use super::render_listing;

    #[test]
    fn a_big_listing_is_capped_with_counts() {
        let small: Vec<String> = (0..300).map(|i| format!("📄 f{i:05}.jpg")).collect();
        assert_eq!(render_listing(small.clone()), small.join("\n"));
        let mut big: Vec<String> = (0..12_000).map(|i| format!("📄 f{i:05}.jpg")).collect();
        big.push("📁 raw".to_string());
        let out = render_listing(big);
        assert_eq!(out.lines().count(), 301);
        assert!(
            out.ends_with("[300 of 12001 entries shown; in all: 12000 *.jpg, 1 folders. Use glob_search or a narrower path to see the rest.]"),
            "{}",
            out.lines().last().unwrap()
        );
    }
}

pub(super) fn register_filesystem_tools(registry: &mut ToolRegistry) {
    // --- read_file ---
    registry.register(
        "read_file",
        Arc::new(|args| {
            let path = args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let number = |key: &str| args.get(key).and_then(|v| v.as_u64()).map(|n| n as usize);
            read_file_range_for_tool(path, work_dir, number("offset"), number("limit"))
                .map(|result| ToolHandlerOutput::success(result.content))
                .map_err(|error| anyhow::anyhow!(error.message))
        }),
        ToolMetadata {
            name: "read_file".to_string(),
            description: "Read a text file. A long file is returned in parts: pass offset (first line, 1-based) and limit (number of lines) to read a range; to locate code first, use search_files.".to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute or relative path to the file to read"
                    },
                    "offset": { "type": "integer", "description": "First line to read (1-based)" },
                    "limit": { "type": "integer", "description": "Number of lines to read" }
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        },
    );

    // --- write_file ---
    registry.register(
        "write_file",
        Arc::new(|args| {
            let path = args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let content = args.get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: content"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            write_file_for_tool(path, content, work_dir)
                .map(ToolHandlerOutput::success)
                .map_err(|error| anyhow::anyhow!(error.message))
        }),
        ToolMetadata {
            name: "write_file".to_string(),
            description: "Write content to a file at the given path. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories if needed.".to_string(),
            is_read_only: false,
            is_concurrency_safe: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute or relative path to the file to write"
                    },
                    "content": {
                        "type": "string",
                        "description": "Content to write to the file"
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false,
            }),
        },
    );

    // --- list_files ---
    registry.register(
        "list_files",
        Arc::new(|args| {
            let path = args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let resolved = resolve_tool_path(path, work_dir)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;

            let dir = resolved.as_path();
            if !dir.exists() {
                return Err(anyhow::anyhow!("Path does not exist: {}", resolved.display()));
            }
            if !dir.is_dir() {
                return Err(anyhow::anyhow!("Path is not a directory: {}", resolved.display()));
            }

            let mut entries: Vec<String> = Vec::new();
            for entry in std::fs::read_dir(dir)
                .map_err(|e| anyhow::anyhow!("Cannot read directory '{}': {}", path, e))?
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_dir = entry.path().is_dir();
                let prefix = if is_dir { "📁 " } else { "📄 " };
                entries.push(format!("{}{}", prefix, name));
            }
            entries.sort();
            Ok(ToolHandlerOutput::success(render_listing(entries)))
        }),
        ToolMetadata {
            name: "list_files".to_string(),
            description: "List files and directories in the given path. Returns a sorted list with directory indicators. Use this to explore project structure.".to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path to list contents of"
                    }
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        },
    );

    // --- create_directory ---
    registry.register(
        "create_directory",
        Arc::new(|args| {
            let path = args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            create_directory_for_tool(path, work_dir)
                .map(ToolHandlerOutput::success)
                .map_err(|error| anyhow::anyhow!(error.message))
        }),
        ToolMetadata {
            name: "create_directory".to_string(),
            description: "Create a new directory at the given path. Creates parent directories as needed (like mkdir -p).".to_string(),
            is_read_only: false,
            is_concurrency_safe: false,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path to create"
                    }
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        },
    );

    // --- path_exists ---
    registry.register(
        "path_exists",
        Arc::new(|args| {
            let path = args.get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("Missing required parameter: path"))?;
            let work_dir = args.get("work_dir").and_then(|v| v.as_str());
            let resolved = resolve_tool_path(path, work_dir)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            let exists = resolved.exists();
            let is_dir = resolved.is_dir();
            let is_file = resolved.is_file();
            let kind = if is_dir { "directory" } else if is_file { "file" } else { "unknown" };
            Ok(ToolHandlerOutput::success(format!("{}: {} ({})", resolved.display(), exists, kind)))
        }),
        ToolMetadata {
            name: "path_exists".to_string(),
            description: "Check if a file or directory exists at the given path. Returns existence status and type (file/directory).".to_string(),
            is_read_only: true,
            is_concurrency_safe: true,
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to check for existence"
                    }
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        },
    );
}
