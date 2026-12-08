use serde_json::Value;

/// Prompt caching: one breakpoint on the last block of the last message caches the whole
/// prefix (tools, system, earlier turns). An agent loop resends that prefix every turn, so
/// later turns read it at a fraction of the price. Only native Anthropic: compatible
/// endpoints may reject the field.
/// The `cache_control` marker for a lifetime (`Some("1h")` = one hour, anything else the default).
fn ephemeral_for(ttl: Option<&str>) -> Value {
    if ttl.is_some_and(|t| t.trim() == "1h") {
        serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
    } else {
        serde_json::json!({ "type": "ephemeral" })
    }
}

fn ephemeral() -> Value {
    ephemeral_for(std::env::var(crate::pricing::CACHE_TTL_ENV).ok().as_deref())
}

pub(super) fn mark_cache_breakpoint(messages: &mut [Value]) {
    mark_cache_breakpoint_with(
        messages,
        std::env::var(crate::pricing::CACHE_TTL_ENV).ok().as_deref(),
    );
}

fn mark_cache_breakpoint_with(messages: &mut [Value], ttl: Option<&str>) {
    let Some(last) = messages.last_mut() else {
        return;
    };
    // One lifetime for every breakpoint: a tool round's tokens must outlive a user's pause, or
    // the next turn writes them again (a 5-minute round only pays off when pauses are short).
    let marker = ephemeral_for(ttl);
    match &mut last["content"] {
        Value::String(text) if !text.is_empty() => {
            last["content"] = serde_json::json!([
                { "type": "text", "text": text.clone(), "cache_control": marker }
            ]);
        }
        Value::Array(blocks) => {
            // Thinking blocks and empty text cannot carry cache_control.
            if let Some(block) = blocks.last_mut() {
                let kind = block["type"].as_str().unwrap_or("");
                let empty_text = kind == "text" && block["text"].as_str().is_none_or(str::is_empty);
                if !empty_text && !kind.contains("thinking") {
                    block["cache_control"] = marker;
                }
            }
        }
        _ => {}
    }
}

/// A second breakpoint on the system prompt. The cache prefix runs tools -> system -> messages,
/// so this one caches the tool catalog plus the system prompt (several thousand tokens that
/// never change inside a session). The last-message breakpoint alone only ever matches the
/// previous request of the SAME conversation; this one is also read by a new session, by a
/// sub-agent of the same role and by the first turn after a restart, as long as it is within
/// the cache lifetime. Prompts under the model's minimum cacheable size are simply not cached.
pub(super) fn cached_system(text: String) -> Value {
    if text.trim().is_empty() {
        return Value::String(text);
    }
    serde_json::json!([{ "type": "text", "text": text, "cache_control": ephemeral() }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::http::build_anthropic_body;
    use crate::claude::http::ProviderId;
    use crate::claude::message::Message;

    fn msg(role: &str, content: &str) -> Message {
        Message {
            role: role.to_string(),
            content: content.to_string(),
            attachments: None,
            tool_calls: None,
            tool_call_id: None,
            reasoning: None,
        }
    }

    fn cache_marks(body: &Value) -> Vec<usize> {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m["content"]
                    .as_array()
                    .is_some_and(|blocks| blocks.iter().any(|b| b.get("cache_control").is_some()))
            })
            .map(|(i, _)| i)
            .collect()
    }

    #[test]
    fn every_breakpoint_gets_the_configured_lifetime() {
        let mut tool_round = vec![serde_json::json!({ "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "t1", "content": "a" }
        ]})];
        mark_cache_breakpoint_with(&mut tool_round, Some("1h"));
        assert_eq!(
            tool_round[0]["content"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );
    }

    #[test]
    fn anthropic_body_puts_one_cache_breakpoint_on_the_last_message() {
        let config = crate::claude::provider::ResolvedProviderConfig::resolve(
            "claude-sonnet-5-5",
            "token",
            None,
            Some(ProviderId::Anthropic),
        );
        let messages = [
            msg("user", "first"),
            msg("assistant", "second"),
            msg("user", "third"),
        ];
        let body = build_anthropic_body(&config, &messages, None, true, true);
        assert_eq!(cache_marks(&body), vec![2]);
        assert_eq!(
            body["messages"][2]["content"][0],
            serde_json::json!({ "type": "text", "text": "third", "cache_control": { "type": "ephemeral" } })
        );
        // earlier turns stay plain strings
        assert_eq!(body["messages"][0]["content"], "first");
    }

    #[test]
    fn cache_breakpoint_goes_on_the_last_block_of_a_tool_result_turn() {
        let mut messages = vec![
            serde_json::json!({ "role": "assistant", "content": [{ "type": "tool_use", "id": "t1", "name": "x", "input": {} }] }),
            serde_json::json!({ "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "t1", "content": "a" },
                { "type": "tool_result", "tool_use_id": "t2", "content": "b" },
            ] }),
        ];
        mark_cache_breakpoint(&mut messages);
        assert!(messages[1]["content"][0].get("cache_control").is_none());
        assert!(messages[1]["content"][1].get("cache_control").is_some());
        assert!(messages[0]["content"][0].get("cache_control").is_none());

        // nothing to mark must not panic or invent content
        let mut empty: Vec<Value> = vec![];
        mark_cache_breakpoint(&mut empty);
        let mut blank = vec![serde_json::json!({ "role": "user", "content": "" })];
        mark_cache_breakpoint(&mut blank);
        assert_eq!(blank[0]["content"], "");
    }

    #[test]
    fn the_system_prompt_carries_its_own_breakpoint_so_new_sessions_can_read_it() {
        let config = crate::claude::provider::ResolvedProviderConfig::resolve(
            "claude-sonnet-5-5",
            "token",
            None,
            Some(ProviderId::Anthropic),
        );
        let body =
            build_anthropic_body(&config, &[msg("user", "hi")], Some("be brief"), false, true);
        let system = body["system"].as_array().expect("system is a block list");
        assert_eq!(system.len(), 1);
        assert_eq!(
            system[0]["cache_control"],
            serde_json::json!({ "type": "ephemeral" })
        );
        assert!(system[0]["text"].as_str().unwrap().contains("be brief"));
        // two breakpoints in all: the system prompt and the last message (the API allows four)
        assert_eq!(cache_marks(&body), vec![0]);
        // the same system prompt gives byte-identical bytes, which is what makes it cacheable
        let again = build_anthropic_body(
            &config,
            &[msg("user", "different")],
            Some("be brief"),
            false,
            true,
        );
        assert_eq!(body["system"], again["system"]);
        assert_eq!(cached_system(String::new()), Value::String(String::new()));
    }

    #[test]
    fn other_providers_never_get_cache_control() {
        let config = crate::claude::provider::ResolvedProviderConfig::resolve(
            "MiniMax-M2",
            "token",
            None,
            Some(ProviderId::MiniMax),
        );
        let body = build_anthropic_body(&config, &[msg("user", "hi")], None, true, true);
        assert!(cache_marks(&body).is_empty());
        assert_eq!(body["messages"][0]["content"], "hi");
        assert!(
            body["system"].is_string(),
            "compatible endpoints get a plain string system"
        );
    }

    #[test]
    fn the_cache_lifetime_marker_follows_the_setting() {
        assert_eq!(
            ephemeral_for(None),
            serde_json::json!({ "type": "ephemeral" })
        );
        assert_eq!(
            ephemeral_for(Some("5m")),
            serde_json::json!({ "type": "ephemeral" })
        );
        assert_eq!(
            ephemeral_for(Some("")),
            serde_json::json!({ "type": "ephemeral" })
        );
        assert_eq!(
            ephemeral_for(Some("1h")),
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );
        assert_eq!(
            ephemeral_for(Some(" 1h ")),
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );
    }
}
