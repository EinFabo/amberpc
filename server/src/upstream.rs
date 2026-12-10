//! A service upstream (`amber-server upstream`): the server takes the phone's requests with its
//! own access keys and quotas, and hands recognition and cleanup to an OpenAI-compatible
//! service with the owner's API key - which never leaves this machine. For testers who should
//! not hold the owner's key; the server sees what they dictate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use amber_core::api::{ModelInfo, ModelKind};
use amber_core::cleanup::ChatCleaner;
use amber_core::engine::{ErrorKind, OpenAiTranscriber, Transcriber};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Where requests go instead of the local models, and with which models.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct UpstreamConfig {
    /// The service's OpenAI base, "https://inference.tinfoil.sh/v1".
    pub url: String,
    /// The speech model every transcription gets.
    pub speech: String,
    /// The chat model every cleanup gets; none for no cleanup.
    pub cleanup: Option<String>,
}

/// A service known by name: its address and the models to start with.
pub struct Preset {
    pub name: &'static str,
    pub label: &'static str,
    pub url: &'static str,
    pub speech: &'static str,
    pub cleanup: &'static str,
}

pub const PRESETS: &[Preset] = &[
    Preset { name: "tinfoil", label: "Tinfoil", url: "https://inference.tinfoil.sh/v1", speech: "voxtral-small-24b", cleanup: "deepseek-v4-1-flash" },
];

pub fn preset(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(name.trim()))
}

/// What the phone's list shows for a model, where it is known.
fn label(id: &str) -> &str {
    match id {
        "voxtral-small-24b" => "Voxtral",
        "whisper-large-v3-turbo" => "Whisper Turbo",
        "deepseek-v4-1-flash" => "DeepSeek V4.1 Flash",
        "gemma4-31b" => "Gemma 4",
        "gpt-oss-120b" => "gpt-oss",
        "llama3-3-70b" => "Llama 3.3",
        other => other,
    }
}

/// The request fields a model needs: its reasoning off where it can be switched off - tidying
/// a dictation needs no thinking, and thinking is the slow part and most of the bill. As the
/// phone's own settings send them to Tinfoil.
pub fn extra(model: &str) -> Option<Value> {
    match model {
        "deepseek-v4-1-flash" => Some(json!({ "chat_template_kwargs": { "thinking": false } })),
        "gemma4-31b" => Some(json!({ "chat_template_kwargs": { "enable_thinking": false } })),
        _ => None,
    }
}

/// The service's name for the notes: its preset's, else its host.
pub fn service_name(url: &str) -> String {
    if let Some(p) = PRESETS.iter().find(|p| p.url == url.trim_end_matches('/')) {
        return p.label.to_string();
    }
    let rest = url.split("://").nth(1).unwrap_or(url);
    rest.split('/').next().unwrap_or(rest).to_string()
}

/// "https://..." with a host; the trailing slash dropped.
pub fn address(url: &str) -> Result<String, String> {
    let u = url.trim().trim_end_matches('/');
    let host = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or("");
    if host.is_empty() || host.starts_with('/') || u.contains(char::is_whitespace) {
        return Err("the service's address: https://... ending in /v1, as its documentation names it".into());
    }
    Ok(u.to_string())
}

/// Where the service's API key is kept: beside the config, readable by its owner only.
pub fn key_path() -> PathBuf {
    crate::config::Config::path().with_file_name("upstream-key")
}

pub fn load_key(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

/// Saves [key] - private from the first byte, replaced in one step.
pub fn save_key(path: &Path, key: &str) -> Result<(), String> {
    crate::tunnel::save_token(path, key)
}

/// A pasted key: the line's one word ("Bearer " and quotes dropped), or None.
pub fn pasted_key(text: &str) -> Option<String> {
    let t = text.trim().trim_start_matches("Bearer ").trim().trim_matches(|c| c == '"' || c == '\'');
    (!t.is_empty() && !t.contains(char::is_whitespace)).then(|| t.to_string())
}

/// The phone's list: the one speech model and the one cleanup model, both the default.
pub fn model_list(up: &UpstreamConfig) -> Vec<ModelInfo> {
    let via = format!("via {}", service_name(&up.url));
    let mut list = vec![ModelInfo { id: up.speech.clone(), kind: ModelKind::Speech, label: label(&up.speech).into(), note: via.clone(), default: true }];
    if let Some(c) = &up.cleanup {
        list.push(ModelInfo { id: c.clone(), kind: ModelKind::Cleanup, label: label(c).into(), note: via, default: true });
    }
    list
}

/// The engine for a transcription: always the configured model - a phone's request for
/// another must not reach a pricier one on the owner's bill.
pub fn engine(up: &UpstreamConfig, key: &str) -> Box<dyn Transcriber> {
    Box::new(OpenAiTranscriber::new(&up.url, key, &up.speech))
}

/// A chat request answered by the service's cleanup model, or the status and why not.
pub fn chat(up: &UpstreamConfig, key: &str) -> Arc<dyn Fn(&Value) -> Result<Value, (u16, String)> + Send + Sync> {
    let cleaner = up.cleanup.as_ref().map(|m| Arc::new(ChatCleaner::new(&up.url, key, m, extra(m))));
    Arc::new(move |request| match &cleaner {
        Some(c) => c.forward(request).map_err(|e| {
            let status = match e.kind {
                ErrorKind::Timeout => 504,
                ErrorKind::RateLimited => 429,
                ErrorKind::Unreachable | ErrorKind::Unavailable => 503,
                _ => 502,
            };
            (status, e.message)
        }),
        None => Err((503, "no cleanup on this server".into())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tinfoil() -> UpstreamConfig {
        let p = preset("Tinfoil").unwrap();
        UpstreamConfig { url: p.url.into(), speech: p.speech.into(), cleanup: Some(p.cleanup.into()) }
    }

    #[test]
    fn the_list_offers_the_configured_models_by_name() {
        let list = model_list(&tinfoil());
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].id.as_str(), list[0].kind, list[0].label.as_str()), ("voxtral-small-24b", ModelKind::Speech, "Voxtral"));
        assert_eq!((list[1].id.as_str(), list[1].kind), ("deepseek-v4-1-flash", ModelKind::Cleanup));
        assert!(list.iter().all(|m| m.default && m.note == "via Tinfoil"), "{:?}", list.iter().map(|m| &m.note).collect::<Vec<_>>());
        let no_cleanup = model_list(&UpstreamConfig { cleanup: None, ..tinfoil() });
        assert!(no_cleanup.iter().all(|m| m.kind == ModelKind::Speech));
    }

    #[test]
    fn an_unknown_service_is_named_by_its_host() {
        assert_eq!(service_name("https://inference.tinfoil.sh/v1/"), "Tinfoil");
        assert_eq!(service_name("https://ai.example.com:8443/v1"), "ai.example.com:8443");
    }

    #[test]
    fn reasoning_goes_off_where_it_can() {
        assert_eq!(extra("deepseek-v4-1-flash").unwrap()["chat_template_kwargs"]["thinking"], json!(false));
        assert_eq!(extra("gemma4-31b").unwrap()["chat_template_kwargs"]["enable_thinking"], json!(false));
        assert!(extra("gpt-oss-120b").is_none());
    }

    #[test]
    fn addresses_and_pasted_keys_are_tidied() {
        assert_eq!(address(" https://api.example.com/v1/ ").unwrap(), "https://api.example.com/v1");
        assert!(address("api.example.com/v1").is_err());
        assert!(address("https://").is_err());
        assert_eq!(pasted_key("  Bearer tk_abc123 \n").as_deref(), Some("tk_abc123"));
        assert_eq!(pasted_key("\"tk_abc\"").as_deref(), Some("tk_abc"));
        assert!(pasted_key("two words").is_none());
        assert!(pasted_key("  \n").is_none());
    }

    #[test]
    fn the_key_file_is_private_and_read_back_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("upstream-key");
        save_key(&path, "tk_secret").unwrap();
        assert_eq!(load_key(&path).as_deref(), Some("tk_secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(load_key(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn chat_without_a_cleanup_model_says_so() {
        let chat = chat(&UpstreamConfig { cleanup: None, ..tinfoil() }, "k");
        assert_eq!(chat(&json!({ "messages": [{ "role": "user", "content": "x" }] })).unwrap_err().0, 503);
    }
}
