//! Built-in provider catalog. Mirrors `src-tauri/src/providers/registry.rs`
//! and `src/shared/providers/registry.ts` (ids, styles, base URLs, fallback
//! models) plus a few popular OpenAI-compatible providers.
//!
//! `models` is only the fallback shown when the live `/models` request fails, so it is kept short. Every
//! id in it was found literally in the provider's own docs (or, for OpenRouter, in its public model list) on
//! 2026-12-06; ids that could not be found there were removed rather than guessed. Re-check them when a
//! provider retires a model. Base URLs answer 401 without a key (checked); `key_hint` prefixes are shown only
//! where the format is well established, otherwise the hint just names the console.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Anthropic,
    OpenAi,
}

impl Style {
    pub fn as_str(self) -> &'static str {
        match self {
            Style::Anthropic => "anthropic",
            Style::OpenAi => "openai",
        }
    }
}

/// One place a provider serves from. Several Chinese providers run a mainland platform and a global one with
/// separate accounts: a key from one is rejected by the other, so the endpoint is chosen before the key.
#[derive(Debug)]
pub struct Region {
    pub label: &'static str,
    pub base_url: &'static str,
}

#[derive(Debug)]
pub struct ProviderInfo {
    pub id: &'static str,
    pub name: &'static str,
    /// Short secondary label shown dim next to the name (empty = none).
    pub note: &'static str,
    pub style: Style,
    /// Empty = the user must supply a base URL.
    pub base_url: &'static str,
    /// Endpoint presets (first = `base_url`). Empty = one endpoint only.
    pub regions: &'static [Region],
    pub env_var: &'static str,
    pub models: &'static [&'static str],
    pub key_hint: &'static str,
}

impl ProviderInfo {
    pub fn needs_base_url(&self) -> bool {
        self.base_url.is_empty()
    }
}

pub const PROVIDERS: &[ProviderInfo] = &[
    ProviderInfo {
        id: "anthropic",
        name: "Anthropic",
        note: "",
        style: Style::Anthropic,
        base_url: "https://api.anthropic.com/v1",
        regions: &[],
        env_var: "ANTHROPIC_API_KEY",
        models: &[
            "claude-sonnet-5-5",
            "claude-opus-5-5",
            "claude-haiku-5-5",
            "claude-fable-5-2",
        ],
        key_hint: "starts with sk-ant-",
    },
    ProviderInfo {
        id: "openai",
        name: "OpenAI",
        note: "",
        style: Style::OpenAi,
        base_url: "https://api.openai.com/v1",
        regions: &[],
        env_var: "OPENAI_API_KEY",
        models: &["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6-luna"],
        key_hint: "starts with sk-",
    },
    ProviderInfo {
        id: "deepseek",
        name: "DeepSeek",
        note: "",
        style: Style::OpenAi,
        base_url: "https://api.deepseek.com/v1",
        regions: &[],
        env_var: "DEEPSEEK_API_KEY",
        models: &["deepseek-v4-pro", "deepseek-v4-flash"],
        key_hint: "starts with sk-",
    },
    ProviderInfo {
        id: "minimax",
        name: "MiniMax",
        note: "",
        style: Style::OpenAi,
        base_url: "https://api.minimaxi.com/v1",
        regions: &[
            Region {
                label: "China",
                base_url: "https://api.minimaxi.com/v1",
            },
            Region {
                label: "Global",
                base_url: "https://api.minimax.io/v1",
            },
        ],
        env_var: "MINIMAX_API_KEY",
        models: &["MiniMax-M4", "MiniMax-M3.1-Flash", "MiniMax-M3"],
        key_hint: "from the MiniMax platform console",
    },
    ProviderInfo {
        id: "openrouter",
        name: "OpenRouter",
        note: "",
        style: Style::OpenAi,
        base_url: "https://openrouter.ai/api/v1",
        regions: &[],
        env_var: "OPENROUTER_API_KEY",
        models: &[
            "anthropic/claude-sonnet-5.5",
            "openai/gpt-6.2-sol",
            "google/gemini-3.8-flash",
            "deepseek/deepseek-v4-pro",
        ],
        key_hint: "starts with sk-or-",
    },
    ProviderInfo {
        id: "gemini",
        name: "Google Gemini",
        note: "",
        style: Style::OpenAi,
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        regions: &[],
        env_var: "GEMINI_API_KEY",
        models: &["gemini-3.8-flash", "gemini-3.5-flash-lite"],
        key_hint: "starts with AIza",
    },
    ProviderInfo {
        id: "xai",
        name: "xAI Grok",
        note: "",
        style: Style::OpenAi,
        base_url: "https://api.x.ai/v1",
        regions: &[],
        env_var: "XAI_API_KEY",
        models: &["grok-4.7", "grok-4.3"],
        key_hint: "starts with xai-",
    },
    ProviderInfo {
        id: "moonshot",
        name: "Moonshot / Kimi",
        note: "",
        style: Style::OpenAi,
        base_url: "https://api.moonshot.cn/v1",
        regions: &[
            Region {
                label: "China",
                base_url: "https://api.moonshot.cn/v1",
            },
            Region {
                label: "Global",
                base_url: "https://api.moonshot.ai/v1",
            },
        ],
        env_var: "MOONSHOT_API_KEY",
        models: &["kimi-k3.1-pro", "kimi-k3"],
        key_hint: "starts with sk-",
    },
    ProviderInfo {
        id: "zhipu",
        name: "Zhipu GLM",
        note: "",
        style: Style::OpenAi,
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        regions: &[
            Region {
                label: "China (BigModel)",
                base_url: "https://open.bigmodel.cn/api/paas/v4",
            },
            Region {
                label: "Global (Z.ai)",
                base_url: "https://api.z.ai/api/paas/v4",
            },
        ],
        env_var: "ZHIPU_API_KEY",
        models: &["glm-5.4", "glm-5.3", "glm-5.3-flash"],
        key_hint: "from the Z.ai / BigModel console",
    },
    ProviderInfo {
        id: "stepfun",
        name: "StepFun",
        note: "step-*",
        style: Style::OpenAi,
        base_url: "https://api.stepfun.com/v1",
        regions: &[
            Region {
                label: "China",
                base_url: "https://api.stepfun.com/v1",
            },
            Region {
                label: "Global",
                base_url: "https://api.stepfun.ai/v1",
            },
        ],
        env_var: "STEPFUN_API_KEY",
        models: &["step-5", "step-3.7-flash", "step-3.5-flash"],
        key_hint: "from the StepFun platform console",
    },
    ProviderInfo {
        id: "qwen",
        name: "Alibaba Qwen",
        note: "DashScope",
        style: Style::OpenAi,
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        regions: &[
            Region {
                label: "China",
                base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1",
            },
            Region {
                label: "Global (Singapore)",
                base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            },
        ],
        env_var: "DASHSCOPE_API_KEY",
        models: &["qwen4-max", "qwen3.7-plus", "qwen3.8-flash"],
        key_hint: "starts with sk-",
    },
    ProviderInfo {
        id: "doubao",
        name: "Doubao",
        note: "Volcengine Ark",
        style: Style::OpenAi,
        base_url: "https://ark.cn-beijing.volces.com/api/v3",
        regions: &[],
        env_var: "ARK_API_KEY",
        models: &["doubao-seed-evolving"],
        key_hint: "API key from the Volcengine Ark console",
    },
    ProviderInfo {
        id: "siliconflow",
        name: "SiliconFlow",
        note: "open models",
        style: Style::OpenAi,
        base_url: "https://api.siliconflow.cn/v1",
        regions: &[
            Region {
                label: "China",
                base_url: "https://api.siliconflow.cn/v1",
            },
            Region {
                label: "Global",
                base_url: "https://api.siliconflow.com/v1",
            },
        ],
        env_var: "SILICONFLOW_API_KEY",
        models: &[
            "deepseek-ai/DeepSeek-V4-Flash",
            "Qwen/Qwen3-Coder-480B-A35B-Instruct",
        ],
        key_hint: "starts with sk-",
    },
    ProviderInfo {
        id: "groq",
        name: "Groq",
        note: "groq.com, not xAI Grok",
        style: Style::OpenAi,
        base_url: "https://api.groq.com/openai/v1",
        regions: &[],
        env_var: "GROQ_API_KEY",
        models: &["llama-3.3-70b-versatile", "openai/gpt-oss-120b"],
        key_hint: "starts with gsk_",
    },
    ProviderInfo {
        id: "anthropic-compatible",
        name: "Anthropic-compatible",
        note: "custom base URL",
        style: Style::Anthropic,
        base_url: "",
        regions: &[],
        env_var: "ANTHROPIC_API_KEY",
        models: &[],
        key_hint: "key for your Anthropic-style endpoint",
    },
    ProviderInfo {
        id: "openai-compatible",
        name: "OpenAI-compatible",
        note: "custom base URL",
        style: Style::OpenAi,
        base_url: "",
        regions: &[],
        env_var: "OPENAI_API_KEY",
        models: &[],
        key_hint: "key for your OpenAI-style endpoint",
    },
];

pub fn find(id: &str) -> Option<&'static ProviderInfo> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// Case-insensitive substring filter on id or display name.
pub fn filter(query: &str) -> Vec<&'static ProviderInfo> {
    let q = query.to_lowercase();
    PROVIDERS
        .iter()
        .filter(|p| {
            q.is_empty()
                || p.id.contains(&q)
                || p.name.to_lowercase().contains(&q)
                || p.note.to_lowercase().contains(&q)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalog_is_sane() {
        let mut ids = HashSet::new();
        for p in PROVIDERS {
            assert!(ids.insert(p.id), "duplicate id {}", p.id);
            assert!(!p.env_var.is_empty() && p.env_var.ends_with("_API_KEY"));
            assert!(p.base_url.is_empty() || p.base_url.starts_with("https://"));
            assert!(!p.base_url.ends_with('/'));
            if let Some(first) = p.regions.first() {
                assert_eq!(
                    first.base_url, p.base_url,
                    "{}: default is the first region",
                    p.id
                );
                for r in p.regions {
                    assert!(r.base_url.starts_with("https://") && !r.base_url.ends_with('/'));
                }
            }
            if !p.needs_base_url() {
                assert!(!p.models.is_empty(), "{} has no models", p.id);
            }
        }
        assert!(find("anthropic").unwrap().style == Style::Anthropic);
        assert!(find("openai-compatible").unwrap().needs_base_url());
        assert!(find("anthropic-compatible").unwrap().needs_base_url());
    }

    #[test]
    fn filter_matches() {
        assert_eq!(filter("kimi").len(), 1);
        assert_eq!(filter("").len(), PROVIDERS.len());
        assert!(filter("zzz").is_empty());
        assert_eq!(filter("custom").len(), 2);
        assert_eq!(filter("glm")[0].id, "zhipu");
        assert_eq!(filter("zhipu")[0].id, "zhipu");
        assert_eq!(PROVIDERS[0].id, "anthropic");
        // Groq (groq.com inference) and Grok (xAI) are two different companies: both findable by "grok".
        let ids: Vec<_> = filter("grok").iter().map(|p| p.id).collect();
        assert!(ids.contains(&"xai") && ids.contains(&"groq"), "{ids:?}");
    }

    #[test]
    fn the_chinese_providers_offer_their_global_endpoint() {
        for id in [
            "moonshot",
            "minimax",
            "zhipu",
            "stepfun",
            "qwen",
            "siliconflow",
        ] {
            let p = find(id).unwrap();
            assert_eq!(p.regions.len(), 2, "{id}");
            assert!(p.regions[0].base_url != p.regions[1].base_url);
        }
        assert!(find("deepseek").unwrap().regions.is_empty());
        assert_eq!(filter("step")[0].id, "stepfun");
        assert_eq!(filter("alibaba")[0].id, "qwen");
    }

    #[test]
    fn names_are_clean() {
        for p in PROVIDERS {
            assert!(!p.name.contains('('), "{}", p.name);
            assert!(
                !p.name.contains(p.id) || p.name.eq_ignore_ascii_case(p.id),
                "{}",
                p.name
            );
        }
    }
}
