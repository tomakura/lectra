//! Local, non-secret application settings stored as key/value JSON in SQLite `app_settings`.
//!
//! Secrets (API keys, OAuth tokens, server credentials, passwords) are NEVER stored here:
//! they belong in the OS secure store (Keychain / Credential Manager / Secret Service, SPEC-01 §9, §11).
//! `set_setting` rejects keys and values that look like credentials.

use crate::models::AppSettings;
use crate::storage::{LocalStore, StorageError, StorageResult};

const APP_SETTINGS_KEY: &str = "app";

const FORBIDDEN_KEY_FRAGMENTS: &[&str] = &[
    "secret",
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "credential",
    "private_key",
    "client_secret",
    "refresh",
];

/// Returns true when a key name suggests that its value is a credential.
pub fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    FORBIDDEN_KEY_FRAGMENTS.iter().any(|f| lower.contains(f))
}

/// Heuristic secret detection on string values (provider key prefixes, bearer tokens, URL userinfo).
pub fn looks_like_secret(value: &str) -> bool {
    let v = value.trim();
    let lower = v.to_ascii_lowercase();
    let prefixed = ["sk-", "sk_", "lct_", "aiza", "ya29.", "ghp_", "xoxb-", "bearer "]
        .iter()
        .any(|p| lower.starts_with(p));
    let has_inline = lower.contains("api_key=")
        || lower.contains("token=")
        || lower.contains("password=")
        || lower.contains("secret=");
    // https://user:pass@host style credentials embedded in URLs
    let url_userinfo = (lower.starts_with("http://") || lower.starts_with("https://"))
        && v.split("//").nth(1).map(|rest| {
            let authority = rest.split('/').next().unwrap_or("");
            authority.contains('@')
        }) == Some(true);
    prefixed || has_inline || url_userinfo
}

fn contains_secret(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => looks_like_secret(s),
        serde_json::Value::Array(items) => items.iter().any(contains_secret),
        serde_json::Value::Object(map) => map.iter().any(|(k, v)| {
            let secret_named_string = is_secret_key(k) && v.as_str().is_some_and(|s| !s.is_empty());
            secret_named_string || contains_secret(v)
        }),
        _ => false,
    }
}

fn reject_secret() -> StorageError {
    StorageError::Invalid(
        "secrets (API keys / tokens / passwords) must be stored in the OS secure store, not in app settings"
            .into(),
    )
}

/// Store an arbitrary non-secret setting.
pub fn set_setting(store: &LocalStore, key: &str, value: &serde_json::Value) -> StorageResult<()> {
    if key.trim().is_empty() {
        return Err(StorageError::Invalid("setting key must not be empty".into()));
    }
    if is_secret_key(key) || contains_secret(value) {
        return Err(reject_secret());
    }
    store.set_setting_raw(key, value)
}

pub fn get_setting(store: &LocalStore, key: &str) -> StorageResult<Option<serde_json::Value>> {
    store.get_setting_raw(key)
}

fn validate(settings: &AppSettings) -> StorageResult<()> {
    if !matches!(settings.language.as_str(), "ja" | "en" | "auto") {
        return Err(StorageError::Invalid("language must be ja, en or auto".into()));
    }
    if !matches!(settings.theme.as_str(), "light" | "dark" | "system") {
        return Err(StorageError::Invalid("theme must be light, dark or system".into()));
    }
    if !(0..=600_000).contains(&settings.reconnect_grace_ms) {
        return Err(StorageError::Invalid("reconnect_grace_ms must be 0..=600000".into()));
    }
    if !(5_000..=120_000).contains(&settings.chunk_duration_ms) {
        return Err(StorageError::Invalid("chunk_duration_ms must be 5000..=120000".into()));
    }
    if settings.retention_days != 0 && !(7..=3650).contains(&settings.retention_days) {
        return Err(StorageError::Invalid("retention_days must be 0 (unlimited) or 7..=3650".into()));
    }
    if !(0..=30).contains(&settings.timetable_auto_join_lead_minutes) {
        return Err(StorageError::Invalid(
            "timetable_auto_join_lead_minutes must be 0..=30".into(),
        ));
    }
    if settings.timetable_auto_join_excluded_courses.len() > 200 {
        return Err(StorageError::Invalid(
            "timetable_auto_join_excluded_courses must have at most 200 entries".into(),
        ));
    }
    for title in &settings.timetable_auto_join_excluded_courses {
        if title.trim().is_empty() || title.chars().count() > 256 {
            return Err(StorageError::Invalid(
                "excluded course title must be 1..=256 characters".into(),
            ));
        }
        if looks_like_secret(title) {
            return Err(reject_secret());
        }
    }
    if !matches!(settings.zoom_join_mic.as_str(), "mute" | "unmute") {
        return Err(StorageError::Invalid("zoom_join_mic must be mute or unmute".into()));
    }
    if !matches!(settings.zoom_join_video.as_str(), "off" | "on") {
        return Err(StorageError::Invalid("zoom_join_video must be off or on".into()));
    }
    if let Some(url) = &settings.server_url {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err(StorageError::Invalid("server_url must start with http:// or https://".into()));
        }
        if looks_like_secret(url) {
            return Err(reject_secret());
        }
    }
    if let Some(dir) = &settings.models_dir_override {
        let trimmed = dir.trim();
        if trimmed.is_empty() || !std::path::Path::new(trimmed).is_absolute() {
            return Err(StorageError::Invalid("models_dir_override must be an absolute path".into()));
        }
        if looks_like_secret(trimmed) {
            return Err(reject_secret());
        }
    }
    if !AI_PROFILES.contains(&settings.ai_profile.as_str()) {
        return Err(StorageError::Invalid(format!("ai_profile must be one of {}", AI_PROFILES.join(", "))));
    }
    if let Some(p) = &settings.cloud_provider {
        if !CLOUD_PROVIDERS.contains(&p.as_str()) {
            return Err(StorageError::Invalid(format!("cloud_provider must be one of {}", CLOUD_PROVIDERS.join(", "))));
        }
    }
    if !SUMMARY_ENGINES.contains(&settings.summary_engine.as_str()) {
        return Err(StorageError::Invalid(format!("summary_engine must be one of {}", SUMMARY_ENGINES.join(", "))));
    }
    validate_model_id("llm_model_id", Some(&settings.llm_model_id), false)?;
    validate_model_id("live_asr_model_id", Some(&settings.live_asr_model_id), false)?;
    validate_model_id("cloud_model_id", settings.cloud_model_id.as_ref(), true)?;
    if let Some(url) = &settings.cloud_base_url {
        validate_cloud_base_url(url, true)?;
    }
    if settings.cloud_requests_per_minute.is_some_and(|n| !(1..=10_000).contains(&n)) {
        return Err(StorageError::Invalid("cloud_requests_per_minute must be 1-10000".into()));
    }
    Ok(())
}

pub const AI_PROFILES: &[&str] = &["local_standard", "local_light", "cloud_api", "recording_only", "custom"];
pub const CLOUD_PROVIDERS: &[&str] = &["openai", "anthropic", "gemini", "openrouter", "cerebras", "custom"];
pub const SUMMARY_ENGINES: &[&str] = &["builtin", "cloud", "extractive", "none"];

/// Custom endpoints with a published limit (shown as the default in `SummaryEngineCard.tsx`).
const KNOWN_RATE_LIMITS: &[(&str, u32)] = &[("api.reality-science.com", 6)];

/// Requests per minute allowed by the configured cloud API; `None` when unlimited or unknown.
pub(crate) fn cloud_requests_per_minute(settings: &AppSettings) -> Option<u32> {
    settings.cloud_requests_per_minute.or_else(|| {
        if settings.cloud_provider.as_deref() != Some("custom") {
            return None;
        }
        let url = settings.cloud_base_url.as_deref()?.trim().to_ascii_lowercase();
        let host = url.split("://").nth(1)?.split(['/', ':']).next()?.to_string();
        KNOWN_RATE_LIMITS.iter().find(|(h, _)| *h == host).map(|(_, n)| *n)
    })
}

/// Validate a custom OpenAI-compatible Base URL (non-secret http(s) URL without credentials).
pub(crate) fn validate_cloud_base_url(url: &str, optional: bool) -> StorageResult<()> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return if optional {
            Ok(())
        } else {
            Err(StorageError::Invalid("cloud_base_url must not be empty".into()))
        };
    }
    if trimmed.len() > 512 || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(StorageError::Invalid(
            "cloud_base_url must be a valid URL without whitespace (max 512 chars)".into(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .ok_or_else(|| StorageError::Invalid("cloud_base_url must start with http:// or https://".into()))?;
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') {
        return Err(StorageError::Invalid("cloud_base_url must include a valid host".into()));
    }
    if looks_like_secret(trimmed) {
        return Err(reject_secret());
    }
    Ok(())
}

/// Model ids are short identifiers (catalog ids, provider model names), never secrets.
fn validate_model_id(field: &str, value: Option<&String>, optional: bool) -> StorageResult<()> {
    let Some(v) = value else {
        return Ok(());
    };
    let t = v.trim();
    if t.is_empty() {
        return if optional { Ok(()) } else { Err(StorageError::Invalid(format!("{} must not be empty", field))) };
    }
    let ok_chars = t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_' | '/' | '@'));
    if t.len() > 128 || !ok_chars {
        return Err(StorageError::Invalid(format!("{} must be a model identifier (max 128 chars of [A-Za-z0-9:._/@-])", field)));
    }
    if looks_like_secret(t) {
        return Err(reject_secret());
    }
    Ok(())
}

/// Mark first-run onboarding as completed (idempotent) and persist it.
pub fn complete_onboarding(store: &LocalStore) -> StorageResult<AppSettings> {
    let mut s = load_app_settings(store)?;
    s.onboarding_completed = true;
    save_app_settings(store, &s)
}

/// Effective models directory: the validated override, or `<app_dir>/models`.
pub fn effective_models_dir(app_dir: &std::path::Path, settings: &AppSettings) -> std::path::PathBuf {
    settings
        .models_dir_override
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty() && std::path::Path::new(d).is_absolute())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| app_dir.join("models"))
}

/// Load typed settings, filling missing fields with defaults (forward compatible).
pub fn load_app_settings(store: &LocalStore) -> StorageResult<AppSettings> {
    let Some(raw) = store.get_setting_raw(APP_SETTINGS_KEY)? else {
        return Ok(AppSettings::default());
    };
    let mut merged = serde_json::to_value(AppSettings::default())?;
    let mut legacy_recording_only = false;
    let mut has_live_flag = false;
    let mut has_auto_rec_flag = false;
    let mut has_auto_import_flag = false;
    if let (Some(base), Some(over)) = (merged.as_object_mut(), raw.as_object()) {
        legacy_recording_only = over.get("ai_profile").and_then(|v| v.as_str()) == Some("recording_only");
        has_live_flag = over.contains_key("live_transcription_enabled");
        has_auto_rec_flag = over.contains_key("auto_transcribe_after_recording");
        has_auto_import_flag = over.contains_key("auto_transcribe_on_import");
        for (k, v) in over {
            if base.contains_key(k) {
                base.insert(k.clone(), v.clone());
            }
        }
    }
    let mut settings: AppSettings = serde_json::from_value(merged).unwrap_or_default();
    if legacy_recording_only {
        if !has_live_flag {
            settings.live_transcription_enabled = false;
        }
        if !has_auto_rec_flag {
            settings.auto_transcribe_after_recording = false;
        }
        if !has_auto_import_flag {
            settings.auto_transcribe_on_import = false;
        }
    }
    Ok(settings)
}

/// Built-in GGUF that replaces an Ollama tag saved by an older version.
fn builtin_llm_for(ollama_tag: &str, ai_profile: &str) -> &'static str {
    match ollama_tag {
        "qwen3.5:4b" => "qwen3.5-4b-gguf",
        "gemma3:4b" => "gemma-4-e4b-gguf",
        "qwen3.5:9b" => "qwen3.5-9b-gguf",
        _ if ai_profile == "local_light" => "qwen3.5-4b-gguf",
        _ => "qwen3.5-9b-gguf",
    }
}

/// Move settings saved by versions that supported Ollama to the built-in engine: the `ollama`
/// summary engine and Ollama model tags are no longer valid. Run at startup before anything
/// saves settings; a no-op once nothing Ollama-specific is left.
pub fn migrate_to_builtin_llm(store: &LocalStore) -> StorageResult<bool> {
    if store.get_setting_raw(APP_SETTINGS_KEY)?.is_none() {
        return Ok(false);
    }
    let mut s = load_app_settings(store)?;
    let mut changed = false;
    if s.summary_engine == "ollama" {
        s.summary_engine = "builtin".into();
        changed = true;
    }
    // Ollama tags contain ':'; the built-in catalog ids never do.
    if s.llm_model_id.contains(':') {
        s.llm_model_id = builtin_llm_for(&s.llm_model_id, &s.ai_profile).into();
        changed = true;
    }
    if changed {
        save_app_settings(store, &s)?;
    }
    Ok(changed)
}

pub fn save_app_settings(store: &LocalStore, settings: &AppSettings) -> StorageResult<AppSettings> {
    validate(settings)?;
    let value = serde_json::to_value(settings)?;
    if contains_secret(&value) {
        return Err(reject_secret());
    }
    store.set_setting_raw(APP_SETTINGS_KEY, &value)?;
    Ok(settings.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn defaults_for_new_ai_and_zoom_fields() {
        let s = AppSettings::default();
        assert_eq!(s.llm_model_id, "qwen3.5-9b-gguf");
        assert_eq!(s.summary_engine, "builtin", "the built-in llama.cpp engine is the default");
        assert_eq!(s.ai_profile, "local_standard");
        assert_eq!(s.cloud_provider, None);
        assert_eq!(s.cloud_model_id, None);
        assert!(s.zoom_auto_fill_title);
        assert!(!s.zoom_auto_start, "auto start must be off by default (SPEC-01 §3.1)");
        assert!(s.zoom_auto_stop);
        assert!(!s.timetable_auto_join, "auto join must be off by default (Default Deny)");
        assert_eq!(s.timetable_auto_join_lead_minutes, 5);
        assert!(s.zoom_join_auto_confirm);
        assert_eq!(s.zoom_join_mic, "mute");
        assert_eq!(s.zoom_join_video, "off");
        assert_eq!(s.retention_days, 365);
        assert_eq!(s.live_asr_model_id, crate::models::default_live_asr_model_id());
    }

    #[test]
    fn retention_days_round_trips_and_is_range_checked() {
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let mut s = AppSettings::default();
        s.retention_days = 30;
        save_app_settings(&store, &s).unwrap();
        assert_eq!(load_app_settings(&store).unwrap().retention_days, 30);

        s.retention_days = 0;
        save_app_settings(&store, &s).unwrap();
        assert_eq!(load_app_settings(&store).unwrap().retention_days, 0);

        s.retention_days = 6;
        assert!(save_app_settings(&store, &s).is_err());
    }

    #[test]
    fn legacy_settings_json_deserializes_with_defaults() {
        // Settings saved by an older build (no llm/ai/zoom fields).
        let legacy = serde_json::json!({
            "language": "en",
            "theme": "dark",
            "auto_record_enabled": false,
            "microphone_enabled": true,
            "reconnect_grace_ms": 30000,
            "chunk_duration_ms": 30000,
            "asr_execution_target": "local",
            "summarize_execution_target": "local",
            "embed_execution_target": "local",
            "cloud_asr_fallback_enabled": false,
            "asr_model_id": "cohere-transcribe-2.0",
            "server_url": null,
            "onboarding_completed": true
        });
        let s: AppSettings = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(s.language, "en");
        assert!(s.onboarding_completed);
        assert_eq!(s.llm_model_id, "qwen3.5-9b-gguf");
        assert_eq!(s.ai_profile, "local_standard");
        assert!(s.zoom_auto_fill_title && !s.zoom_auto_start);

        // Same through the store (load merges onto defaults).
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        store.set_setting_raw(APP_SETTINGS_KEY, &legacy).unwrap();
        let loaded = load_app_settings(&store).unwrap();
        assert_eq!(loaded.theme, "dark");
        assert_eq!(loaded.llm_model_id, "qwen3.5-9b-gguf");
        assert_eq!(loaded.ai_profile, "local_standard");
    }

    #[test]
    fn new_fields_roundtrip_and_validate() {
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let s = AppSettings {
            llm_model_id: "qwen3:14b".into(),
            ai_profile: "cloud_api".into(),
            cloud_provider: Some("anthropic".into()),
            cloud_model_id: Some("claude-sonnet-5-5".into()),
            zoom_auto_fill_title: false,
            zoom_auto_start: true,
            ..AppSettings::default()
        };
        save_app_settings(&store, &s).unwrap();
        assert_eq!(load_app_settings(&store).unwrap(), s);

        for profile in AI_PROFILES {
            let ok = AppSettings { ai_profile: (*profile).into(), ..AppSettings::default() };
            assert!(save_app_settings(&store, &ok).is_ok(), "{}", profile);
        }
        let bad = |f: &dyn Fn(&mut AppSettings)| {
            let mut x = AppSettings::default();
            f(&mut x);
            save_app_settings(&store, &x).is_err()
        };
        assert!(bad(&|x| x.ai_profile = "turbo".into()));
        assert!(bad(&|x| x.summary_engine = "magic".into()));
        assert!(!bad(&|x| x.summary_engine = "cloud".into()));
        assert!(bad(&|x| x.cloud_provider = Some("evilcorp".into())));
        assert!(bad(&|x| x.llm_model_id = "".into()));
        assert!(bad(&|x| x.llm_model_id = "qwen3 8b; rm -rf".into()));
        // An API key pasted into the model field is rejected, never stored.
        assert!(bad(&|x| x.cloud_model_id = Some("sk-abcdefghijklmnopqrstuvwxyz123456".into())));
        assert!(bad(&|x| x.cloud_model_id = Some("x".repeat(200))));
        assert!(!bad(&|x| x.cloud_model_id = Some("".into())));
        assert!(!bad(&|x| x.cloud_model_id = Some("openai/gpt-5.1".into())));

        // Custom OpenAI-compatible provider and Base URL validation.
        let custom_ok = AppSettings {
            summary_engine: "cloud".into(),
            cloud_provider: Some("custom".into()),
            cloud_model_id: Some("text-standard".into()),
            cloud_base_url: Some("https://api.reality-science.com/v1".into()),
            ..AppSettings::default()
        };
        save_app_settings(&store, &custom_ok).unwrap();
        assert_eq!(load_app_settings(&store).unwrap(), custom_ok);
        assert_eq!(cloud_requests_per_minute(&custom_ok), Some(6));
        let own = AppSettings { cloud_requests_per_minute: Some(20), ..custom_ok.clone() };
        assert_eq!(cloud_requests_per_minute(&own), Some(20));
        let other = AppSettings { cloud_provider: Some("openai".into()), ..custom_ok.clone() };
        assert_eq!(cloud_requests_per_minute(&other), None);
        assert!(bad(&|x| x.cloud_requests_per_minute = Some(0)));
        assert!(!bad(&|x| x.cloud_base_url = Some("".into())));
        assert!(bad(&|x| x.cloud_base_url = Some("ftp://example.com/v1".into())));
        assert!(bad(&|x| x.cloud_base_url = Some("https://user:pass@api.example.com/v1".into())));
        assert!(bad(&|x| x.cloud_base_url = Some("https://api.example.com/v1?api_key=abc".into())));
        assert!(bad(&|x| x.cloud_base_url = Some("https://".into())));
    }

    fn save_raw(store: &LocalStore, settings: &AppSettings) {
        store.set_setting_raw(APP_SETTINGS_KEY, &serde_json::to_value(settings).unwrap()).unwrap();
    }

    #[test]
    fn ollama_settings_move_to_the_builtin_engine() {
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        let mut old = AppSettings::default();
        old.summary_engine = "ollama".into();
        old.llm_model_id = "gemma3:4b".into();
        save_raw(&store, &old);
        assert!(save_app_settings(&store, &old).is_err(), "ollama is no longer a valid engine");

        assert!(migrate_to_builtin_llm(&store).unwrap());
        let s = load_app_settings(&store).unwrap();
        assert_eq!(s.summary_engine, "builtin");
        assert_eq!(s.llm_model_id, "gemma-4-e4b-gguf");
        assert!(!migrate_to_builtin_llm(&store).unwrap(), "nothing left to move");
    }

    #[test]
    fn migration_keeps_other_engines_and_skips_fresh_installs() {
        let dir = tempdir().unwrap();
        let store = LocalStore::open(dir.path()).unwrap();
        assert!(!migrate_to_builtin_llm(&store).unwrap());
        assert!(store.get_setting_raw(APP_SETTINGS_KEY).unwrap().is_none());

        let mut cloud = AppSettings::default();
        cloud.summary_engine = "cloud".into();
        cloud.ai_profile = "local_light".into();
        cloud.llm_model_id = "qwen3.5:27b".into();
        save_raw(&store, &cloud);
        assert!(migrate_to_builtin_llm(&store).unwrap());
        let s = load_app_settings(&store).unwrap();
        assert_eq!(s.summary_engine, "cloud");
        assert_eq!(s.llm_model_id, "qwen3.5-4b-gguf");
    }
}
