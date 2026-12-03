/**
 * Commands module
 *
 * Contains all Tauri command handlers organized by feature:
 * - chat: Session and message handling
 * - code: Code execution (bash, python, node)
 * - file: File system operations
 * - config: Application configuration
 * - web: Web automation
 * - search: High-performance text searching (ripgrep)
 * - workspace: Work directory management
 */
pub mod agent; // Multi-agent: subagent/coordinator/swarm
pub mod browser; // NEW - Browser window commands for PageAgent
pub mod chat;
pub mod claude_sdk; // Claude-compatible provider bridge commands
pub mod code;
pub mod core; // pipishrimp serve sidecar bridge commands
pub mod compact; // Context compression system - Layer 1: Microcompact
pub mod config;
pub mod database_bridge; // SQLite persistence bridge commands
pub mod doc; // Document management commands
pub mod file;
pub mod legacy_execute_tool;
pub mod mcp; // MCP (Model Context Protocol) server management
pub mod models;
pub use pipishrimp_engine::path_security; // moved to the engine crate
pub mod pricing; // Model pricing table (OpenRouter)
pub mod project_file; // Project-relative file helpers
pub mod search;
pub mod secure_storage;
pub mod session_memory; // Layer 2: Session Memory
pub mod skill; // Skill execution (reads SKILL.md files)
pub mod telegram; // Telegram Bot API commands
pub mod terminal; // Embedded PTY terminal
pub mod tools; // Tool pipeline: unified tool execution
pub mod typst_render; // Typst rendering bridge commands
pub mod web;
pub mod workspace;

pub use agent::*;
pub use browser::*; // NEW
pub use chat::*;
pub use code::*;
pub use compact::*;
pub use config::*;
pub use doc::*; // Document management
pub use file::*;
pub use models::*;
pub use pricing::*;
pub use search::*;
pub use secure_storage::*;
pub use session_memory::*;
pub use skill::*; // Skill execution
pub use telegram::*;
pub use terminal::*;
pub use tools::*;
pub use web::*;
pub use workspace::*;
