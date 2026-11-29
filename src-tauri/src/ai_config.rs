//! Settings for answering questions with a large language model (opt-in).
//!
//! Nothing here is used until the user enters an endpoint, a model and an API
//! key and switches it on. The key lives in an owner-only file next to the
//! remembered sessions and never crosses the IPC boundary: the UI only
//! learns whether one is set.

use anyhow::{Context, Result};
use hust_course_hack::zhihuishu::AiAnswerConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

use crate::session::write_private;

const AI_CONFIG_FILE: &str = "ai-answer-config.json";

/// On-disk shape. Deliberately not `Debug`: that would print the key.
#[derive(Clone, Default, Serialize, Deserialize)]
struct StoredAiConfig {
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    enabled: bool,
}

/// Everything the UI may know about the settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiAnswerConfigDto {
    pub enabled: bool,
    pub base_url: String,
    pub model: String,
    pub has_key: bool,
}

fn dto(stored: &StoredAiConfig) -> AiAnswerConfigDto {
    AiAnswerConfigDto {
        enabled: stored.enabled,
        base_url: stored.base_url.clone(),
        model: stored.model.clone(),
        has_key: !stored.api_key.is_empty(),
    }
}

/// Apply what the UI sent. An empty `api_key` keeps the stored one, so the UI
/// never has to show it. Switching the model on validates the settings: ones
/// that cannot work would only yield "no answer" for every question.
fn apply_input(
    stored: &mut StoredAiConfig,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    enabled: bool,
) -> Result<(), String> {
    stored.base_url = base_url.trim().trim_end_matches('/').to_string();
    stored.model = model.trim().to_string();
    if let Some(api_key) = api_key
        && !api_key.trim().is_empty()
    {
        stored.api_key = api_key.trim().to_string();
    }
    if enabled {
        AiAnswerConfig::new(&stored.base_url, &stored.model, &stored.api_key)
            .map_err(|error| error.to_string())?;
    }
    stored.enabled = enabled;
    Ok(())
}

fn config_path(app: &AppHandle) -> Result<PathBuf> {
    let directory = app
        .path()
        .app_data_dir()
        .context("app data directory is not available")?;
    Ok(directory.join(AI_CONFIG_FILE))
}

fn load(app: &AppHandle) -> StoredAiConfig {
    let Ok(path) = config_path(app) else {
        return StoredAiConfig::default();
    };
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(app: &AppHandle, stored: &StoredAiConfig) -> Result<()> {
    let path = config_path(app)?;
    let bytes = serde_json::to_vec_pretty(stored).context("failed to encode the model settings")?;
    write_private(&path, &bytes)
}

/// The validated settings, when the user switched the model on.
pub(crate) fn enabled(app: &AppHandle) -> Option<AiAnswerConfig> {
    let stored = load(app);
    if !stored.enabled {
        return None;
    }
    AiAnswerConfig::new(&stored.base_url, &stored.model, &stored.api_key).ok()
}

#[tauri::command]
pub fn ai_answer_config_get(app: AppHandle) -> AiAnswerConfigDto {
    dto(&load(&app))
}

#[tauri::command]
pub fn ai_answer_config_set(
    app: AppHandle,
    base_url: String,
    model: String,
    api_key: Option<String>,
    enabled: bool,
) -> Result<AiAnswerConfigDto, String> {
    let mut stored = load(&app);
    apply_input(&mut stored, &base_url, &model, api_key.as_deref(), enabled)?;
    save(&app, &stored).map_err(|error| format!("无法保存大模型设置：{error:#}"))?;
    Ok(dto(&stored))
}

/// Forget the settings, key included.
#[tauri::command]
pub fn ai_answer_config_clear(app: AppHandle) -> Result<AiAnswerConfigDto, String> {
    config_path(&app)
        .and_then(|path| {
            std::fs::remove_file(&path).or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(error.into())
                }
            })
        })
        .map_err(|error| format!("无法清除大模型设置：{error:#}"))?;
    Ok(dto(&StoredAiConfig::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_stored_until_the_user_says_so() {
        let stored = StoredAiConfig::default();
        assert_eq!(
            dto(&stored),
            AiAnswerConfigDto {
                enabled: false,
                base_url: String::new(),
                model: String::new(),
                has_key: false,
            }
        );
    }

    #[test]
    fn an_empty_key_keeps_the_stored_one() {
        let mut stored = StoredAiConfig::default();
        apply_input(
            &mut stored,
            " https://api.example.com/v1/ ",
            " glm-4-flash ",
            Some(" sk-first "),
            false,
        )
        .expect("stored while switched off");
        assert_eq!(stored.base_url, "https://api.example.com/v1");
        assert_eq!(stored.model, "glm-4-flash");
        assert_eq!(stored.api_key, "sk-first");
        // The UI only ever sees whether there is a key.
        assert!(dto(&stored).has_key);
        assert!(
            !serde_json::to_string(&dto(&stored))
                .unwrap()
                .contains("sk-first")
        );

        // The UI sends its fields back as they are; the key alone may be blank.
        apply_input(
            &mut stored,
            "https://api.example.com/v1",
            " other-model ",
            Some("   "),
            true,
        )
        .expect("valid");
        assert_eq!(stored.api_key, "sk-first", "a blank key means unchanged");
        assert_eq!(stored.model, "other-model");
        assert!(stored.enabled);
    }

    #[test]
    fn switching_on_requires_settings_that_can_work() {
        let mut stored = StoredAiConfig::default();
        apply_input(
            &mut stored,
            "https://api.example.com/v1",
            "m",
            Some("k"),
            true,
        )
        .expect("complete settings switch on");
        assert!(stored.enabled);

        let mut stored = StoredAiConfig::default();
        let error = apply_input(&mut stored, "https://api.example.com/v1", "m", None, true)
            .expect_err("no key");
        assert!(error.contains("API Key"), "{error}");
        assert!(!stored.enabled, "a refused switch-on leaves the model off");

        let error = apply_input(
            &mut stored,
            "http://api.example.com/v1",
            "m",
            Some("k"),
            true,
        )
        .expect_err("plain http");
        assert!(error.contains("https"), "{error}");

        let error = apply_input(&mut stored, "", "m", Some("k"), true).expect_err("no endpoint");
        assert!(error.contains("URL"), "{error}");

        // Switched off, incomplete settings may still be kept for later.
        assert!(apply_input(&mut stored, "http://api.example.com/v1", "", None, false).is_ok());
        assert!(!stored.enabled);
    }

    #[test]
    fn a_file_without_the_newer_fields_still_loads() {
        let stored: StoredAiConfig =
            serde_json::from_str(r#"{"base_url":"https://api.example.com/v1","model":"m"}"#)
                .expect("older shape");
        assert_eq!(stored.base_url, "https://api.example.com/v1");
        assert!(!stored.enabled && stored.api_key.is_empty());
    }

    #[test]
    fn an_unreadable_file_means_no_settings() {
        let stored: Result<StoredAiConfig, _> = serde_json::from_str("not json");
        assert!(stored.is_err());
        // `load` falls back to the default in that case.
        let default = StoredAiConfig::default();
        assert!(!default.enabled && !dto(&default).has_key);
    }
}
