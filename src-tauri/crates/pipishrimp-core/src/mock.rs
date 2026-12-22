//! In-memory / scripted implementations of the core traits, used by tests and
//! by the CLI for dry runs.

use crate::traits::*;
use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use pipishrimp_protocol::{RiskLevel, ToolCall};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

// ------------------------------------------------------------------ MockLlm

#[derive(Debug, Clone)]
pub enum MockStep {
    /// Stream these chunks then end.
    Chunks(Vec<LlmChunk>),
    /// `stream_chat` itself fails.
    Fail(String),
    /// Stream these chunks, then never finish (until the stream is dropped).
    HangAfter(Vec<LlmChunk>),
}

impl MockStep {
    pub fn text(t: &str) -> Self {
        MockStep::Chunks(vec![LlmChunk::Text(t.into())])
    }
    pub fn tool(id: &str, name: &str, args: &str) -> Self {
        MockStep::Chunks(vec![LlmChunk::ToolCall(call(id, name, args))])
    }
}

pub fn call(id: &str, name: &str, args: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.into(),
        extra_content: None,
    }
}

/// Scripted LLM: each `stream_chat` pops the next step; when the script runs
/// out it answers `"done"`. Records every request.
#[derive(Default)]
pub struct MockLlm {
    script: Mutex<std::collections::VecDeque<MockStep>>,
    requests: Mutex<Vec<ChatRequest>>,
    chunk_delay: Mutex<Option<Duration>>,
}

impl MockLlm {
    pub fn new(steps: Vec<MockStep>) -> Self {
        Self {
            script: Mutex::new(steps.into()),
            ..Default::default()
        }
    }
    pub fn with_chunk_delay(self, d: Duration) -> Self {
        *self.chunk_delay.lock().unwrap() = Some(d);
        self
    }
    pub fn push(&self, step: MockStep) {
        self.script.lock().unwrap().push_back(step);
    }
    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmClient for MockLlm {
    async fn stream_chat(&self, request: ChatRequest) -> anyhow::Result<LlmStream> {
        self.requests.lock().unwrap().push(request);
        let step = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| MockStep::text("done"));
        let delay = *self.chunk_delay.lock().unwrap();
        let (chunks, hang) = match step {
            MockStep::Fail(msg) => anyhow::bail!(msg),
            MockStep::Chunks(c) => (c, false),
            MockStep::HangAfter(c) => (c, true),
        };
        let s = stream::iter(chunks).then(move |c| async move {
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            Ok(c)
        });
        if hang {
            Ok(s.chain(stream::pending()).boxed())
        } else {
            Ok(s.boxed())
        }
    }
}

// ----------------------------------------------------------------- MockTools

type Handler = Box<dyn Fn(&ToolCall) -> ToolOutput + Send + Sync>;

/// Tool executor with closure handlers. A tool registered with
/// [`MockTools::hanging`] blocks until its context is cancelled.
#[derive(Default)]
pub struct MockTools {
    specs: Mutex<Vec<ToolSpec>>,
    handlers: Mutex<HashMap<String, Handler>>,
    hanging: Mutex<std::collections::HashSet<String>>,
    executed: Mutex<Vec<ToolCall>>,
}

impl MockTools {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn tool(
        self,
        name: &str,
        read_only: bool,
        risk: RiskLevel,
        handler: impl Fn(&ToolCall) -> ToolOutput + Send + Sync + 'static,
    ) -> Self {
        self.specs
            .lock()
            .unwrap()
            .push(ToolSpec::new(name, read_only, risk));
        self.handlers
            .lock()
            .unwrap()
            .insert(name.into(), Box::new(handler));
        self
    }
    /// Put the last registered tool in a session-grant group (see [`ToolSpec::grant_group`]).
    pub fn in_group(self, group: &str) -> Self {
        if let Some(s) = self.specs.lock().unwrap().last_mut() {
            s.grant_group = Some(group.into());
        }
        self
    }
    /// Offer the last registered tool only once `key` is on (see [`ToolSpec::deferred`]).
    pub fn deferred(self, key: &str) -> Self {
        if let Some(s) = self.specs.lock().unwrap().last_mut() {
            s.deferred = Some(key.into());
        }
        self
    }
    pub fn hanging(self, name: &str, read_only: bool, risk: RiskLevel) -> Self {
        self.specs
            .lock()
            .unwrap()
            .push(ToolSpec::new(name, read_only, risk));
        self.hanging.lock().unwrap().insert(name.into());
        self
    }
    /// Calls that actually reached `execute` (i.e. passed permission).
    pub fn executed(&self) -> Vec<ToolCall> {
        self.executed.lock().unwrap().clone()
    }
}

#[async_trait]
impl ToolExecutor for MockTools {
    fn list_tools(&self) -> Vec<ToolSpec> {
        self.specs.lock().unwrap().clone()
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> anyhow::Result<ToolOutput> {
        self.executed.lock().unwrap().push(call.clone());
        if self.hanging.lock().unwrap().contains(&call.name) {
            ctx.cancel.cancelled().await;
            return Ok(ToolOutput::error("aborted"));
        }
        let handlers = self.handlers.lock().unwrap();
        match handlers.get(&call.name) {
            Some(h) => Ok(h(call)),
            None => anyhow::bail!("unknown tool {}", call.name),
        }
    }
}

// --------------------------------------------------------------- MemoryStore

#[derive(Default)]
pub struct MemoryStore {
    sessions: Mutex<Vec<SessionMeta>>,
    messages: Mutex<HashMap<String, Vec<ChatMessage>>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionStore for MemoryStore {
    async fn rename_session(&self, id: &str, title: &str) -> anyhow::Result<()> {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.iter_mut().find(|s| s.id == id) {
            Some(s) => {
                s.title = Some(title.to_string());
                Ok(())
            }
            None => anyhow::bail!("no such session: {id}"),
        }
    }
    async fn delete_session(&self, id: &str) -> anyhow::Result<bool> {
        let mut sessions = self.sessions.lock().unwrap();
        let before = sessions.len();
        sessions.retain(|s| s.id != id);
        self.messages.lock().unwrap().remove(id);
        Ok(sessions.len() != before)
    }
    async fn create_session(&self, meta: SessionMeta) -> anyhow::Result<()> {
        self.messages
            .lock()
            .unwrap()
            .entry(meta.id.clone())
            .or_default();
        self.sessions.lock().unwrap().push(meta);
        Ok(())
    }
    async fn get_session(&self, id: &str) -> anyhow::Result<Option<SessionMeta>> {
        Ok(self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.id == id)
            .cloned())
    }
    async fn list_sessions(&self) -> anyhow::Result<Vec<SessionMeta>> {
        let mut v = self.sessions.lock().unwrap().clone();
        v.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        Ok(v)
    }
    async fn append_messages(&self, id: &str, messages: &[ChatMessage]) -> anyhow::Result<()> {
        self.messages
            .lock()
            .unwrap()
            .entry(id.to_string())
            .or_default()
            .extend_from_slice(messages);
        if let Some(s) = self
            .sessions
            .lock()
            .unwrap()
            .iter_mut()
            .find(|s| s.id == id)
        {
            s.updated_at = chrono::Utc::now().timestamp_millis();
        }
        Ok(())
    }
    async fn load_messages(&self, id: &str) -> anyhow::Result<Vec<ChatMessage>> {
        Ok(self
            .messages
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_default())
    }
}
