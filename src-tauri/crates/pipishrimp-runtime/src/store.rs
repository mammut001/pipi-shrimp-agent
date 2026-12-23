//! `SessionStore` over the engine SQLite database (shared with the desktop
//! app: same file, same schema, no new migrations).
//!
//! Message mapping onto the existing `messages` table:
//! * user / assistant: role + content (+ `tool_calls` JSON for assistants)
//! * tool results: role `user`, content `__TOOL_RESULT__:<call id>:<output>`
//!   (the form the engine's request builder already understands)
//! * system: role `system`

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use pipishrimp_core::compaction::is_note_text;
use pipishrimp_core::{ChatMessage, Role, SessionMeta, SessionStore};
use pipishrimp_engine::database::{self, DbMessage, DbSession};
use pipishrimp_protocol::{TokenUsage, ToolCall};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Mutex;

const TOOL_RESULT_PREFIX: &str = "__TOOL_RESULT__:";

/// The stored form is `__TOOL_RESULT__:<id>:<output>` and is split at the first `:`, but some
/// OpenAI-compatible providers use ids that contain one (`functions.get_weather:0`). Escape `%`
/// and `:` in the id when writing; ordinary ids are unchanged, so rows stay readable by the
/// desktop app, and older rows (written without escaping) decode as before.
fn escape_call_id(id: &str) -> String {
    id.replace('%', "%25").replace(':', "%3A")
}

fn unescape_call_id(id: &str) -> String {
    id.replace("%3A", ":").replace("%25", "%")
}
static INIT: Mutex<bool> = Mutex::new(false);
static LAST_TS: AtomicI64 = AtomicI64::new(0);

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Strictly increasing millisecond timestamps (messages are ordered by
/// `created_at`, so ties would scramble a burst of appends).
fn next_ts() -> i64 {
    let mut cur = LAST_TS.load(Ordering::SeqCst);
    loop {
        let next = now_ms().max(cur + 1);
        match LAST_TS.compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return next,
            Err(c) => cur = c,
        }
    }
}

/// Opens the shared database (location: `PIPI_SHRIMP_DATA_DIR` or the
/// desktop app's data dir). Safe to construct many times per process.
#[derive(Debug, Clone, Copy, Default)]
pub struct SqliteSessionStore;

impl SqliteSessionStore {
    pub fn open() -> Result<Self> {
        let mut inited = INIT.lock().map_err(|_| anyhow!("db init lock poisoned"))?;
        if !*inited {
            database::init_database_with_error().map_err(|e| anyhow!(e))?;
            // init_database already set a 15s busy timeout on this connection.
            *inited = true;
        }
        Ok(Self)
    }
}

/// Orchestrator worker sessions record their parent without a schema change:
/// the stored title is `[agent-of:<parent session id>] <title>`. `to_meta`
/// strips the prefix again, so callers only see `parent_session_id` and the
/// plain title (the desktop app shows the prefix, which marks them as workers).
const PARENT_PREFIX: &str = "[agent-of:";

fn encode_title(title: &str, parent: Option<&str>) -> String {
    match parent {
        Some(p) => format!("{PARENT_PREFIX}{p}] {title}"),
        // A user-chosen title (or one taken from a first message) that happens to start with the
        // marker must not be read back as "worker of <id>": workers are hidden from the session
        // list and deleted with their parent. A leading space keeps the text and defuses it.
        None if title.starts_with(PARENT_PREFIX) => format!(" {title}"),
        None => title.to_string(),
    }
}

fn decode_title(stored: &str) -> (Option<String>, String) {
    if let Some(rest) = stored.strip_prefix(PARENT_PREFIX) {
        if let Some((parent, title)) = rest.split_once("] ") {
            if !parent.is_empty() && !parent.contains(char::is_whitespace) {
                return (Some(parent.to_string()), title.to_string());
            }
        }
    }
    (None, stored.to_string())
}

fn to_meta(s: DbSession) -> SessionMeta {
    let (parent_session_id, title) = decode_title(&s.title);
    SessionMeta {
        id: s.id,
        parent_session_id,
        title: Some(title).filter(|t| !t.is_empty()),
        project_folder: s.project_dir.or(s.work_dir).or(s.cwd),
        model: s.model,
        created_at: s.created_at,
        updated_at: s.updated_at,
    }
}

const DEFAULT_TITLE: &str = "CLI session";

/// First non-empty line of `text`, whitespace collapsed, at most 60 characters.
pub(crate) fn auto_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut t: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        t.push('…');
    }
    Some(t)
}

fn to_db_session(m: SessionMeta) -> DbSession {
    DbSession {
        id: m.id,
        title: encode_title(
            &m.title.unwrap_or_else(|| DEFAULT_TITLE.to_string()),
            m.parent_session_id.as_deref(),
        ),
        created_at: m.created_at,
        updated_at: m.updated_at,
        cwd: m.project_folder.clone(),
        project_id: None,
        model: m.model,
        work_dir: m.project_folder.clone(),
        working_files: None,
        permission_mode: None,
        project_dir: m.project_folder,
        pipi_output_dir: None,
        execution_mode: None,
    }
}

pub fn to_db_message(session_id: &str, m: &ChatMessage) -> DbMessage {
    let (role, content, tool_calls) = match m.role {
        Role::System => ("system", m.content.clone(), None),
        Role::User => ("user", m.content.clone(), None),
        Role::Assistant => (
            "assistant",
            m.content.clone(),
            (!m.tool_calls.is_empty())
                .then(|| serde_json::to_string(&m.tool_calls).unwrap_or_else(|_| "[]".to_string())),
        ),
        Role::Tool => (
            "user",
            format!(
                "{TOOL_RESULT_PREFIX}{}:{}",
                escape_call_id(m.tool_call_id.as_deref().unwrap_or_default()),
                m.content
            ),
            None,
        ),
    };
    DbMessage {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        role: role.to_string(),
        content,
        reasoning: m.reasoning.clone().filter(|_| m.role == Role::Assistant),
        // Tool screenshots and images sent with a message, as `[{mimeType, data}]`.
        attachments: (matches!(m.role, Role::Tool | Role::User) && !m.images.is_empty())
            .then(|| serde_json::to_string(&m.images).unwrap_or_else(|_| "[]".to_string())),
        artifacts: None,
        tool_calls,
        token_usage: None,
        created_at: next_ts(),
    }
}

pub fn from_db_message(m: DbMessage) -> ChatMessage {
    match m.role.as_str() {
        "assistant" => {
            let calls: Vec<ToolCall> = m
                .tool_calls
                .as_deref()
                .and_then(|j| serde_json::from_str::<Vec<serde_json::Value>>(j).ok())
                .map(|vals| {
                    vals.into_iter()
                        .filter_map(|v| {
                            // Accepts both our {id,..} and the desktop's {tool_call_id,..}.
                            Some(ToolCall {
                                id: v
                                    .get("id")
                                    .or_else(|| v.get("tool_call_id"))?
                                    .as_str()?
                                    .to_string(),
                                name: v.get("name")?.as_str()?.to_string(),
                                arguments: match v.get("arguments")? {
                                    serde_json::Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                },
                                extra_content: v
                                    .get("extra_content")
                                    .filter(|e| !e.is_null())
                                    .cloned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            ChatMessage {
                reasoning: m.reasoning.filter(|r| !r.trim().is_empty()),
                ..ChatMessage::assistant(m.content, calls)
            }
        }
        "system" => ChatMessage {
            role: Role::System,
            ..ChatMessage::user(m.content)
        },
        _ => {
            if let Some(rest) = m.content.strip_prefix(TOOL_RESULT_PREFIX) {
                if let Some((id, out)) = rest.split_once(':') {
                    let images = m
                        .attachments
                        .as_deref()
                        .and_then(|j| serde_json::from_str(j).ok())
                        .unwrap_or_default();
                    return ChatMessage {
                        images,
                        ..ChatMessage::tool_result(unescape_call_id(id), out, false)
                    };
                }
            }
            // Images sent with the message (unparsable attachments from older rows: none).
            let images = m
                .attachments
                .as_deref()
                .and_then(|j| serde_json::from_str(j).ok())
                .unwrap_or_default();
            ChatMessage {
                images,
                ..ChatMessage::user(m.content)
            }
        }
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| anyhow!("storage task failed: {e}"))?
}

#[async_trait]
impl SessionStore for SqliteSessionStore {
    async fn create_session(&self, meta: SessionMeta) -> Result<()> {
        blocking(move || {
            database::save_session(&to_db_session(meta)).map_err(|e| anyhow!("save_session: {e}"))
        })
        .await
    }

    async fn get_session(&self, id: &str) -> Result<Option<SessionMeta>> {
        let id = id.to_string();
        blocking(move || {
            let all = database::get_all_sessions().map_err(|e| anyhow!("get_all_sessions: {e}"))?;
            Ok(all.into_iter().find(|s| s.id == id).map(to_meta))
        })
        .await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>> {
        blocking(|| {
            Ok(database::get_all_sessions()
                .map_err(|e| anyhow!("get_all_sessions: {e}"))?
                .into_iter()
                .map(to_meta)
                .collect())
        })
        .await
    }

    async fn append_messages(&self, id: &str, messages: &[ChatMessage]) -> Result<()> {
        let rows: Vec<DbMessage> = messages.iter().map(|m| to_db_message(id, m)).collect();
        let id = id.to_string();
        blocking(move || {
            database::save_messages(&rows).map_err(|e| anyhow!("save_messages: {e}"))?;
            // Bump updated_at so the desktop sidebar sorts it correctly.
            if let Some(mut s) = database::get_all_sessions()
                .map_err(|e| anyhow!("get_all_sessions: {e}"))?
                .into_iter()
                .find(|s| s.id == id)
            {
                s.updated_at = now_ms();
                // Name a still-default session after its first user message.
                if s.title == DEFAULT_TITLE {
                    if let Some(t) = rows
                        .iter()
                        .find(|r| {
                            r.role == "user"
                                && !r.content.starts_with(TOOL_RESULT_PREFIX)
                                && !is_note_text(&r.content)
                        })
                        .and_then(|r| auto_title(&r.content))
                    {
                        s.title = encode_title(&t, None);
                    }
                }
                database::save_session(&s).map_err(|e| anyhow!("save_session: {e}"))?;
            }
            Ok(())
        })
        .await
    }

    async fn rename_session(&self, id: &str, title: &str) -> Result<()> {
        let (id, title) = (id.to_string(), title.to_string());
        blocking(move || {
            let mut s = database::get_all_sessions()
                .map_err(|e| anyhow!("get_all_sessions: {e}"))?
                .into_iter()
                .find(|s| s.id == id)
                .ok_or_else(|| anyhow!("no such session: {id}"))?;
            // Keep a worker's link to its parent: only the visible part of the title changes.
            let (parent, _) = decode_title(&s.title);
            s.title = encode_title(&title, parent.as_deref());
            database::save_session(&s).map_err(|e| anyhow!("save_session: {e}"))
        })
        .await
    }

    async fn delete_session(&self, id: &str) -> Result<bool> {
        let id = id.to_string();
        blocking(move || {
            let existed = database::get_all_sessions()
                .map_err(|e| anyhow!("get_all_sessions: {e}"))?
                .iter()
                .any(|s| s.id == id);
            database::delete_session(&id).map_err(|e| anyhow!("delete_session: {e}"))?;
            Ok(existed)
        })
        .await
    }

    async fn load_messages(&self, id: &str) -> Result<Vec<ChatMessage>> {
        let id = id.to_string();
        blocking(move || {
            Ok(database::get_messages_for_session(&id)
                .map_err(|e| anyhow!("get_messages_for_session: {e}"))?
                .into_iter()
                .map(from_db_message)
                .collect())
        })
        .await
    }

    async fn record_usage(&self, session_id: &str, usage: &TokenUsage) -> Result<()> {
        let session_id = session_id.to_string();
        let usage = usage.clone();
        blocking(move || {
            let json =
                serde_json::to_string(&usage).map_err(|e| anyhow!("token usage json: {e}"))?;
            let date: String = {
                let guard = database::get_connection().map_err(|e| anyhow!("database: {e}"))?;
                let conn = guard.as_ref().ok_or_else(|| anyhow!("database not open"))?;
                // The usage goes on the assistant reply that closed the turn: the newest
                // message, ignoring tool results. When that is the user's message (the
                // turn wrote no reply), no row is touched, so an earlier turn keeps its own.
                conn.execute(
                    "UPDATE messages SET token_usage = ?1 WHERE id = (
                         SELECT id FROM messages
                         WHERE session_id = ?2 AND role IN ('user', 'assistant')
                           AND substr(content, 1, ?3) != ?4
                         ORDER BY created_at DESC LIMIT 1
                     ) AND role = 'assistant'",
                    database::rusqlite::params![
                        json,
                        session_id,
                        TOOL_RESULT_PREFIX.len() as i64,
                        TOOL_RESULT_PREFIX
                    ],
                )
                .map_err(|e| anyhow!("save message usage: {e}"))?;
                // Local calendar day, as the engine's daily stats group by it.
                conn.query_row("SELECT date('now', 'localtime')", [], |r| r.get(0))
                    .map_err(|e| anyhow!("local date: {e}"))?
            };
            database::save_token_usage(&database::DbTokenUsage {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: Some(session_id),
                date,
                input_tokens: i32::try_from(usage.input_tokens).unwrap_or(i32::MAX),
                output_tokens: i32::try_from(usage.output_tokens).unwrap_or(i32::MAX),
                model: usage.model.unwrap_or_else(|| "unknown".to_string()),
                api_config_id: None,
                created_at: now_ms(),
            })
            .map_err(|e| anyhow!("save_token_usage: {e}"))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn auto_title_uses_the_first_line_trimmed_and_capped() {
        use super::auto_title;
        assert_eq!(
            auto_title("  fix   the\tbug  \nmore detail").as_deref(),
            Some("fix the bug")
        );
        assert_eq!(auto_title("\n\n  \nhello").as_deref(), Some("hello"));
        assert_eq!(auto_title("   \n "), None);
        let long = "x".repeat(80);
        let t = auto_title(&long).unwrap();
        assert_eq!(t.chars().count(), 61);
        assert!(t.ends_with('…'));
    }

    use super::*;

    #[test]
    fn a_user_messages_images_survive_a_round_trip() {
        let img = pipishrimp_core::ToolImage {
            mime_type: "image/png".into(),
            data: "iVBORw==".into(),
        };
        let m = ChatMessage {
            images: vec![img.clone()],
            ..ChatMessage::user("look at this")
        };
        let back = from_db_message(to_db_message("s", &m));
        assert_eq!(back.content, "look at this");
        assert_eq!(back.images, vec![img]);
    }
    use std::sync::OnceLock;

    fn store() -> SqliteSessionStore {
        static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
        let d = DIR.get_or_init(|| tempfile::tempdir().unwrap());
        std::env::set_var("PIPI_SHRIMP_DATA_DIR", d.path());
        SqliteSessionStore::open().unwrap()
    }

    fn meta(id: &str) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            title: Some("t".into()),
            project_folder: Some("/tmp/p".into()),
            model: Some("m".into()),
            created_at: 10,
            updated_at: 10,
            parent_session_id: None,
        }
    }

    #[test]
    fn title_prefix_roundtrip() {
        assert_eq!(
            decode_title(&encode_title("job", Some("p-1"))),
            (Some("p-1".into()), "job".into())
        );
        assert_eq!(decode_title("plain"), (None, "plain".into()));
        assert_eq!(
            decode_title("[agent-of:] x"),
            (None, "[agent-of:] x".into())
        );
    }

    #[tokio::test]
    async fn a_title_that_looks_like_the_worker_marker_does_not_hide_or_adopt_a_session() {
        let s = store();
        s.create_session(meta("title-top")).await.unwrap();
        // `/rename [agent-of:other] x` must not turn a session into somebody's worker
        // (workers are hidden from `session.list` and deleted with their parent).
        s.rename_session("title-top", "[agent-of:other] sneaky")
            .await
            .unwrap();
        let m = s.get_session("title-top").await.unwrap().unwrap();
        assert_eq!(m.parent_session_id, None, "{m:?}");
        assert_eq!(
            m.title.as_deref().map(str::trim),
            Some("[agent-of:other] sneaky")
        );

        // the same through the auto-title from a first message
        let mut fresh = meta("title-auto");
        fresh.title = None;
        s.create_session(fresh).await.unwrap();
        s.append_messages(
            "title-auto",
            &[ChatMessage::user("[agent-of:other] pasted log line")],
        )
        .await
        .unwrap();
        let m = s.get_session("title-auto").await.unwrap().unwrap();
        assert_eq!(m.parent_session_id, None, "{m:?}");
        assert!(m.title.unwrap().contains("pasted log line"));
    }

    #[tokio::test]
    async fn the_store_lists_every_session_including_research_experiments() {
        // Hiding research experiments is a presentation rule (the core's `session.list` handler and
        // the desktop sidebar apply it). Internal callers, e.g. the cascade that deletes a
        // session's workers, need the complete set.
        let s = store();
        let mut exp = meta("rt-exp-1");
        exp.project_folder = Some("/r/.pipishrimp/research/wt/exp-1".into());
        s.create_session(exp).await.unwrap();

        let listed = s.list_sessions().await.unwrap();
        assert!(listed.iter().any(|m| m.id == "rt-exp-1"), "{listed:?}");
        assert!(s.get_session("rt-exp-1").await.unwrap().is_some());
        s.delete_session("rt-exp-1").await.unwrap();
        assert!(s.get_session("rt-exp-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn renaming_a_worker_keeps_its_parent() {
        let s = store();
        let mut w = meta("title-worker");
        w.parent_session_id = Some("title-parent".into());
        s.create_session(w).await.unwrap();
        s.rename_session("title-worker", "new name").await.unwrap();
        let m = s.get_session("title-worker").await.unwrap().unwrap();
        assert_eq!(
            m.parent_session_id.as_deref(),
            Some("title-parent"),
            "{m:?}"
        );
        assert_eq!(m.title.as_deref(), Some("new name"));
    }

    #[tokio::test]
    async fn tool_call_ids_with_colons_survive_a_reload() {
        // Some OpenAI-compatible providers use ids like `functions.get_weather:0`.
        let s = store();
        s.create_session(meta("tid-1")).await.unwrap();
        for id in [
            "functions.get_weather:0",
            "a:b:c",
            "100%:x",
            "plain_id",
            "%3A",
            "%253A",
        ] {
            let call = ToolCall {
                id: id.into(),
                name: "read_file".into(),
                arguments: "{}".into(),
                extra_content: None,
            };
            let msgs = vec![
                ChatMessage::assistant("", vec![call]),
                ChatMessage::tool_result(id, "out: with:colons", false),
            ];
            s.append_messages("tid-1", &msgs).await.unwrap();
        }
        let back = s.load_messages("tid-1").await.unwrap();
        assert_eq!(back.len(), 12);
        for pair in back.chunks(2) {
            let call_id = &pair[0].tool_calls[0].id;
            assert_eq!(pair[1].tool_call_id.as_ref(), Some(call_id), "{pair:?}");
            assert_eq!(pair[1].content, "out: with:colons");
        }
    }

    #[tokio::test]
    async fn a_thought_signature_survives_a_reload() {
        let s = store();
        s.create_session(meta("sig-1")).await.unwrap();
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
            extra_content: Some(serde_json::json!({"google": {"thought_signature": "s"}})),
        };
        let msgs = vec![
            ChatMessage::assistant("", vec![call]),
            ChatMessage::tool_result("c1", "ok", false),
        ];
        s.append_messages("sig-1", &msgs).await.unwrap();
        assert_eq!(s.load_messages("sig-1").await.unwrap(), msgs);
    }

    #[tokio::test]
    async fn tool_screenshots_survive_a_reload() {
        let s = store();
        s.create_session(meta("img-1")).await.unwrap();
        let shot = pipishrimp_core::ToolImage {
            mime_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        let call = ToolCall {
            id: "c1".into(),
            name: "browser_take_screenshot".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        let msgs = vec![
            ChatMessage::assistant("", vec![call]),
            ChatMessage {
                images: vec![shot.clone()],
                ..ChatMessage::tool_result("c1", "[image attached]", false)
            },
            ChatMessage::user("thanks"),
        ];
        s.append_messages("img-1", &msgs).await.unwrap();
        let back = s.load_messages("img-1").await.unwrap();
        assert_eq!(back[1].images, vec![shot]);
        assert_eq!(back[1].content, "[image attached]");
        assert!(back[2].images.is_empty());
    }

    #[test]
    fn the_reasoning_of_a_tool_call_message_is_stored() {
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
            extra_content: None,
        };
        let m = ChatMessage {
            reasoning: Some("I should read it.".into()),
            ..ChatMessage::assistant("", vec![call])
        };
        let row = to_db_message("s", &m);
        assert_eq!(row.reasoning.as_deref(), Some("I should read it."));
        assert_eq!(from_db_message(row), m);
    }

    #[test]
    fn rows_written_before_the_id_escaping_still_decode() {
        let legacy = DbMessage {
            id: "m".into(),
            session_id: "s".into(),
            role: "user".into(),
            content: format!("{TOOL_RESULT_PREFIX}call_1:out:with:colons"),
            reasoning: None,
            attachments: None,
            artifacts: None,
            tool_calls: None,
            token_usage: None,
            created_at: 1,
        };
        let m = from_db_message(legacy);
        assert_eq!(m.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(m.content, "out:with:colons");
    }

    #[tokio::test]
    async fn parent_session_id_persists() {
        let s = store();
        let mut m = meta("rt-child");
        m.parent_session_id = Some("rt-parent".into());
        s.create_session(m).await.unwrap();
        let got = s.get_session("rt-child").await.unwrap().unwrap();
        assert_eq!(got.parent_session_id.as_deref(), Some("rt-parent"));
        assert_eq!(got.title.as_deref(), Some("t"));
    }

    #[tokio::test]
    async fn session_roundtrip_and_list() {
        let s = store();
        s.create_session(meta("rt-1")).await.unwrap();
        let got = s.get_session("rt-1").await.unwrap().unwrap();
        assert_eq!(got.project_folder.as_deref(), Some("/tmp/p"));
        assert_eq!(got.title.as_deref(), Some("t"));
        assert!(s.get_session("nope").await.unwrap().is_none());
        assert!(s
            .list_sessions()
            .await
            .unwrap()
            .iter()
            .any(|m| m.id == "rt-1"));
    }

    #[tokio::test]
    async fn rename_and_delete_sessions() {
        let s = store();
        s.create_session(meta("rt-del")).await.unwrap();
        s.append_messages("rt-del", &[ChatMessage::user("hello")])
            .await
            .unwrap();
        s.rename_session("rt-del", "Renamed").await.unwrap();
        assert_eq!(
            s.get_session("rt-del")
                .await
                .unwrap()
                .unwrap()
                .title
                .as_deref(),
            Some("Renamed")
        );
        assert!(s.rename_session("rt-missing", "x").await.is_err());
        // history survives a rename
        assert_eq!(s.load_messages("rt-del").await.unwrap().len(), 1);

        assert!(s.delete_session("rt-del").await.unwrap());
        assert!(s.get_session("rt-del").await.unwrap().is_none());
        assert!(s.load_messages("rt-del").await.unwrap().is_empty());
        assert!(
            !s.delete_session("rt-del").await.unwrap(),
            "second delete: nothing to do"
        );
    }

    #[tokio::test]
    async fn messages_roundtrip_in_order_with_tools() {
        let s = store();
        s.create_session(meta("rt-2")).await.unwrap();
        let call = ToolCall {
            id: "c1".into(),
            name: "read_file".into(),
            arguments: "{\"path\":\"a\"}".into(),
            extra_content: None,
        };
        let msgs = vec![
            ChatMessage::user("hi"),
            ChatMessage::assistant("", vec![call.clone()]),
            ChatMessage::tool_result("c1", "a:b: out", false),
            ChatMessage::assistant("done", vec![]),
        ];
        s.append_messages("rt-2", &msgs[..2]).await.unwrap();
        s.append_messages("rt-2", &msgs[2..]).await.unwrap();
        let back = s.load_messages("rt-2").await.unwrap();
        assert_eq!(back, msgs);
    }

    #[tokio::test]
    async fn append_does_not_wipe_history_and_bumps_updated_at() {
        let s = store();
        s.create_session(meta("rt-3")).await.unwrap();
        s.append_messages("rt-3", &[ChatMessage::user("one")])
            .await
            .unwrap();
        s.append_messages("rt-3", &[ChatMessage::user("two")])
            .await
            .unwrap();
        assert_eq!(s.load_messages("rt-3").await.unwrap().len(), 2);
        assert!(s.get_session("rt-3").await.unwrap().unwrap().updated_at > 10);
    }

    #[tokio::test]
    async fn compaction_marker_survives_sqlite_roundtrip() {
        use pipishrimp_core::compaction::{CompactionMarker, SessionContext};
        let s = store();
        s.create_session(meta("rt-4")).await.unwrap();
        let marker = CompactionMarker {
            summarized_messages: 1,
            summary: "S: a\nb".into(),
            before_tokens: 100,
            after_tokens: 20,
        };
        s.append_messages(
            "rt-4",
            &[
                ChatMessage::user("old"),
                marker.to_message(),
                ChatMessage::user("new"),
            ],
        )
        .await
        .unwrap();
        let ctx = SessionContext::from_stored(s.load_messages("rt-4").await.unwrap());
        assert_eq!(ctx.raw.len(), 2);
        assert_eq!(ctx.marker, Some(marker));
        assert_eq!(ctx.view(0).len(), 2);
    }

    #[test]
    fn timestamps_strictly_increase() {
        let a = next_ts();
        let b = next_ts();
        assert!(b > a);
    }

    #[tokio::test]
    async fn a_turns_usage_lands_on_the_last_assistant_message_and_in_the_table() {
        let s = store();
        s.create_session(meta("usage-1")).await.unwrap();
        s.append_messages(
            "usage-1",
            &[
                ChatMessage::user("hi"),
                ChatMessage::assistant("first", vec![]),
                ChatMessage::user("again"),
                ChatMessage::assistant("second", vec![]),
            ],
        )
        .await
        .unwrap();
        let usage = TokenUsage {
            input_tokens: 120,
            output_tokens: 30,
            model: Some("test-model".into()),
            ..Default::default()
        };
        s.record_usage("usage-1", &usage).await.unwrap();

        let rows = database::get_messages_for_session("usage-1").unwrap();
        let assistants: Vec<&DbMessage> = rows.iter().filter(|m| m.role == "assistant").collect();
        assert_eq!(assistants.len(), 2);
        assert!(assistants[0].token_usage.is_none(), "{:?}", assistants[0]);
        let json = assistants[1]
            .token_usage
            .as_deref()
            .expect("usage on last assistant");
        let v: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(v["inputTokens"], 120, "{json}");
        assert_eq!(v["outputTokens"], 30, "{json}");

        let count: i64 = {
            let guard = database::get_connection().unwrap();
            guard
                .as_ref()
                .unwrap()
                .query_row(
                    "SELECT COUNT(*) FROM token_usage WHERE session_id = ?1 AND input_tokens = 120 AND output_tokens = 30 AND model = 'test-model'",
                    ["usage-1"],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(count, 1);

        // A turn that wrote no reply (the user's message is newest) leaves the earlier
        // turn's usage alone but is still counted in the table.
        s.append_messages("usage-1", &[ChatMessage::user("third")])
            .await
            .unwrap();
        let usage2 = TokenUsage {
            input_tokens: 7,
            ..usage
        };
        s.record_usage("usage-1", &usage2).await.unwrap();
        let rows = database::get_messages_for_session("usage-1").unwrap();
        let last = rows.iter().rev().find(|m| m.role == "assistant").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(last.token_usage.as_deref().unwrap()).unwrap();
        assert_eq!(v["inputTokens"], 120);
        let count: i64 = database::get_connection()
            .unwrap()
            .as_ref()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM token_usage WHERE session_id = 'usage-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }
}
