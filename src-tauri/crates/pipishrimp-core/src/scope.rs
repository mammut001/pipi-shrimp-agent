//! Connection roles of the protocol server and the session ownership registry
//! that enforces them. See docs/design/core-protocol.md "Plugin connections".
//!
//! A *primary* connection is the user's client (TUI, desktop, headless): it may
//! call every method. A *plugin* connection is served over a plugin child
//! process's stdio and is restricted by a [`PluginScope`]: it only sees and
//! drives sessions it created.

use pipishrimp_protocol::PermissionMode;
use std::collections::HashMap;
use std::sync::Mutex;

/// Role of one served connection.
#[derive(Debug, Clone, Default)]
pub enum ConnectionRole {
    /// The user's client: every method.
    #[default]
    Primary,
    /// A plugin child process: restricted to its [`PluginScope`].
    Plugin(PluginScope),
}

/// What a plugin connection may do. Built by the plugin supervisor from the
/// plugin manifest's declared permissions, never from anything the plugin
/// itself sends.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginScope {
    /// Plugin name; also the provider namespace of its tools (`<name>__<tool>`).
    /// Charset `[a-z0-9-]`, 1..=32 chars, starts alphanumeric.
    pub name: String,
    pub may_create_sessions: bool,
    pub may_provide_tools: bool,
    /// Live sessions (root sessions; orchestrator workers do not count).
    pub max_sessions: u32,
    pub may_use_orchestrator: bool,
    /// Clamp for every turn's `permissionMode` (including the runtime default
    /// when the plugin names none). `None` = no clamp. Order, most to least
    /// permissive: `allow-all`, `ask`, `allow-read-only`, `deny`.
    pub max_permission_mode: Option<PermissionMode>,
    /// The tools this plugin provides are visible only in sessions it created, whatever
    /// `sessionScopedTools` its `initialize` says (a manifest can only narrow, never be
    /// widened by the child). A child may still ask for scoping when this is false.
    pub force_session_scoped_tools: bool,
    pub limits: PluginLimits,
}

impl PluginScope {
    /// Conservative defaults: may create sessions and provide tools, 8
    /// sessions, no orchestrator, no permission-mode clamp.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            may_create_sessions: true,
            may_provide_tools: true,
            max_sessions: DEFAULT_MAX_SESSIONS,
            may_use_orchestrator: false,
            max_permission_mode: None,
            force_session_scoped_tools: false,
            limits: PluginLimits::default(),
        }
    }
}

pub const DEFAULT_MAX_SESSIONS: u32 = 8;

/// Per-connection resource limits of a plugin connection.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginLimits {
    /// Concurrent running turns over the connection's sessions.
    pub max_concurrent_turns: u32,
    /// Longest accepted line from the plugin, in bytes. Responses to the
    /// core's own requests (`capability.invoke` results) count too.
    pub max_request_bytes: usize,
    /// Token bucket: capacity (burst) in requests.
    pub rate_burst: u32,
    /// Token bucket: refill in requests per second (0 = never refills).
    pub rate_per_sec: f64,
}

impl Default for PluginLimits {
    fn default() -> Self {
        Self {
            max_concurrent_turns: 4,
            max_request_bytes: 1024 * 1024,
            rate_burst: 60,
            rate_per_sec: 30.0,
        }
    }
}

/// How permissive a mode is (higher = more is allowed without asking).
pub fn permissiveness(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Deny => 0,
        PermissionMode::AllowReadOnly => 1,
        PermissionMode::Ask => 2,
        PermissionMode::AllowAll => 3,
    }
}

/// `requested` lowered to `max` when it is more permissive.
pub fn clamp_mode(requested: PermissionMode, max: Option<PermissionMode>) -> PermissionMode {
    match max {
        Some(m) if permissiveness(requested) > permissiveness(m) => m,
        _ => requested,
    }
}

/// Valid plugin / provider name: `[a-z0-9][a-z0-9-]{0,31}`.
pub fn valid_plugin_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 32
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

// ------------------------------------------------------------ token bucket

/// Simple token bucket; `try_take` is the whole API.
pub(crate) struct TokenBucket {
    capacity: f64,
    tokens: f64,
    per_sec: f64,
    last: std::time::Instant,
}

impl TokenBucket {
    pub(crate) fn new(capacity: u32, per_sec: f64) -> Self {
        Self {
            capacity: capacity as f64,
            tokens: capacity as f64,
            per_sec: per_sec.max(0.0),
            last: std::time::Instant::now(),
        }
    }

    pub(crate) fn try_take(&mut self) -> bool {
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.per_sec).min(self.capacity);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

// --------------------------------------------------------------- ownership

#[derive(Debug, Clone)]
struct OwnerEntry {
    plugin: String,
    /// Connection that currently drives the session; `None` = detached.
    conn: Option<u64>,
    /// Counts toward `max_sessions` (root sessions only).
    counted: bool,
}

/// A connection's relation to a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Created by this plugin and driven by this connection.
    Owned,
    /// Created by this plugin, whose earlier connection is gone: `session.resume`
    /// may re-adopt it.
    Detached,
    /// Anything else, including unknown ids (callers must not distinguish).
    Denied,
}

/// The sessions plugins created. Sessions absent from the map belong to the
/// primary client.
#[derive(Default)]
pub struct SessionOwners {
    map: Mutex<HashMap<String, OwnerEntry>>,
}

/// `max_sessions` would be exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLimit;

impl SessionOwners {
    fn live_count(map: &HashMap<String, OwnerEntry>, conn: u64) -> u32 {
        map.values()
            .filter(|e| e.counted && e.conn == Some(conn))
            .count() as u32
    }

    /// Record `session` as created by `plugin` over `conn`, enforcing the cap
    /// atomically.
    pub(crate) fn register(
        &self,
        session: &str,
        plugin: &str,
        conn: u64,
        max_sessions: u32,
    ) -> Result<(), SessionLimit> {
        let mut map = self.map.lock().unwrap();
        if Self::live_count(&map, conn) >= max_sessions {
            return Err(SessionLimit);
        }
        map.insert(
            session.to_string(),
            OwnerEntry {
                plugin: plugin.to_string(),
                conn: Some(conn),
                counted: true,
            },
        );
        Ok(())
    }

    /// Drop a registration (session creation failed after `register`, or the session was deleted).
    pub(crate) fn forget(&self, session: &str) {
        self.map.lock().unwrap().remove(session);
    }

    /// A worker session belongs to whoever owns its parent.
    pub(crate) fn inherit(&self, child: &str, parent: &str) {
        let mut map = self.map.lock().unwrap();
        if let Some(e) = map.get(parent).cloned() {
            map.insert(
                child.to_string(),
                OwnerEntry {
                    counted: false,
                    ..e
                },
            );
        }
    }

    pub fn access(&self, session: &str, plugin: &str, conn: u64) -> Access {
        match self.map.lock().unwrap().get(session) {
            Some(e) if e.plugin == plugin && e.conn == Some(conn) => Access::Owned,
            Some(e) if e.plugin == plugin && e.conn.is_none() => Access::Detached,
            _ => Access::Denied,
        }
    }

    /// Re-adopt a detached session of `plugin` for `conn`.
    pub(crate) fn adopt(
        &self,
        session: &str,
        plugin: &str,
        conn: u64,
        max_sessions: u32,
    ) -> Result<bool, SessionLimit> {
        let mut map = self.map.lock().unwrap();
        let counted = match map.get(session) {
            Some(e) if e.plugin == plugin && e.conn.is_none() => e.counted,
            _ => return Ok(false),
        };
        if counted && Self::live_count(&map, conn) >= max_sessions {
            return Err(SessionLimit);
        }
        if let Some(e) = map.get_mut(session) {
            e.conn = Some(conn);
        }
        Ok(true)
    }

    /// Plugin that created `session`, if any.
    pub fn plugin_of(&self, session: &str) -> Option<String> {
        self.map
            .lock()
            .unwrap()
            .get(session)
            .map(|e| e.plugin.clone())
    }

    /// `(created_by, detached)` for summaries.
    pub fn tag(&self, session: &str) -> Option<(String, bool)> {
        self.map
            .lock()
            .unwrap()
            .get(session)
            .map(|e| (e.plugin.clone(), e.conn.is_none()))
    }

    /// Sessions currently driven by `conn`.
    pub fn sessions_of(&self, conn: u64) -> Vec<String> {
        self.map
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, e)| e.conn == Some(conn))
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Mark every session of `conn` detached; returns their ids.
    pub(crate) fn detach_conn(&self, conn: u64) -> Vec<String> {
        let mut out = Vec::new();
        for (id, e) in self.map.lock().unwrap().iter_mut() {
            if e.conn == Some(conn) {
                e.conn = None;
                out.push(id.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_orders_modes() {
        use PermissionMode::*;
        assert_eq!(clamp_mode(AllowAll, Some(AllowReadOnly)), AllowReadOnly);
        assert_eq!(clamp_mode(Ask, Some(AllowReadOnly)), AllowReadOnly);
        assert_eq!(clamp_mode(Deny, Some(AllowReadOnly)), Deny);
        assert_eq!(clamp_mode(AllowReadOnly, Some(Ask)), AllowReadOnly);
        assert_eq!(clamp_mode(AllowAll, Some(Ask)), Ask);
        assert_eq!(clamp_mode(AllowAll, None), AllowAll);
    }

    #[test]
    fn names() {
        assert!(valid_plugin_name("notes"));
        assert!(valid_plugin_name("a-1"));
        assert!(!valid_plugin_name(""));
        assert!(!valid_plugin_name("-a"));
        assert!(!valid_plugin_name("A"));
        assert!(!valid_plugin_name("a_b"));
        assert!(!valid_plugin_name(&"a".repeat(33)));
    }

    #[test]
    fn bucket_exhausts_without_refill() {
        let mut b = TokenBucket::new(2, 0.0);
        assert!(b.try_take() && b.try_take());
        assert!(!b.try_take());
    }

    #[test]
    fn ownership_register_limit_detach_adopt() {
        let o = SessionOwners::default();
        o.register("s1", "p", 1, 1).unwrap();
        assert_eq!(o.register("s2", "p", 1, 1), Err(SessionLimit));
        assert_eq!(o.access("s1", "p", 1), Access::Owned);
        assert_eq!(o.access("s1", "q", 1), Access::Denied);
        assert_eq!(o.access("s1", "p", 2), Access::Denied);
        assert_eq!(o.access("nope", "p", 1), Access::Denied);
        o.inherit("w1", "s1");
        assert_eq!(o.access("w1", "p", 1), Access::Owned);
        let mut d = o.detach_conn(1);
        d.sort();
        assert_eq!(d, ["s1", "w1"]);
        assert_eq!(o.access("s1", "p", 2), Access::Detached);
        assert_eq!(o.access("s1", "q", 2), Access::Denied);
        assert_eq!(o.adopt("s1", "p", 2, 1), Ok(true));
        assert_eq!(o.adopt("s1", "p", 3, 1), Ok(false));
        assert_eq!(o.tag("s1"), Some(("p".into(), false)));
    }
}
