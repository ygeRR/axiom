use crate::db::{now_iso, DbPool};
use crate::error::AppError;
use axiom_shared::prompts::{default_prompt_for_key, validate_prompt_text};
use axiom_shared::{ThemeId, UserSettingsDto};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::{Map, Value};

#[derive(Clone)]
pub struct SettingsService {
    db: DbPool,
}

impl SettingsService {
    pub fn new(db: DbPool) -> Self {
        Self { db }
    }

    pub async fn get_user_settings_json(&self, user_id: &str) -> Result<Value, AppError> {
        let uid = user_id.to_string();
        let rows: Vec<(String, String)> = self
            .db
            .call(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT key, value_json FROM user_settings WHERE user_id = ?1")?;
                let mapped = stmt.query_map(params![uid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                let mut out = Vec::new();
                for r in mapped {
                    out.push(r?);
                }
                Ok(out)
            })
            .await?;

        let mut base = serde_json::to_value(UserSettingsDto::default())
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let obj = base
            .as_object_mut()
            .ok_or_else(|| AppError::Internal("Settings default is not an object".to_string()))?;

        for (raw_key, val_json) in rows {
            if raw_key.starts_with("aiQueue") {
                continue;
            }
            let key = normalize_setting_key(&raw_key).unwrap_or(raw_key);
            if let Ok(parsed) = serde_json::from_str::<Value>(&val_json) {
                obj.insert(key, parsed);
            }
        }

        Ok(base)
    }

    pub async fn get_user_settings_dto(&self, user_id: &str) -> Result<UserSettingsDto, AppError> {
        let val = self.get_user_settings_json(user_id).await?;
        serde_json::from_value(val).map_err(|e| AppError::Internal(e.to_string()))
    }

    pub async fn update_user_settings(
        &self,
        user_id: &str,
        patch: Value,
    ) -> Result<Value, AppError> {
        let (updated, _) = self.update_user_settings_with_changes(user_id, patch).await?;
        Ok(updated)
    }

    /// Validates and persists a settings patch, returning `(effective_settings, audit_changes)`.
    /// Only keys whose effective value actually changed appear in `audit_changes`; large
    /// `prompt:*` values record lengths instead of raw text.
    pub async fn update_user_settings_with_changes(
        &self,
        user_id: &str,
        patch: Value,
    ) -> Result<(Value, Map<String, Value>), AppError> {
        let patch_map = patch
            .as_object()
            .ok_or_else(|| AppError::BadRequest("Settings payload must be a JSON object".to_string()))?;

        let mut validated: Map<String, Value> = Map::new();
        for (raw_k, v) in patch_map {
            let key = normalize_setting_key(raw_k).ok_or_else(|| {
                AppError::BadRequest(format!("Unknown settings key '{raw_k}'"))
            })?;
            let clean_val = validate_setting_entry(&key, v)?;
            validated.insert(key, clean_val);
        }

        let defaults = serde_json::to_value(UserSettingsDto::default())
            .map_err(|e| AppError::Internal(e.to_string()))?;
        let uid = user_id.to_string();
        let ts = now_iso();
        let changes = self
            .db
            .call(move |conn| {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut diff = Map::new();
                for (k, v) in validated {
                    let prev_raw: Option<String> = tx
                        .query_row(
                            "SELECT value_json FROM user_settings WHERE user_id = ?1 AND key = ?2",
                            params![uid, k],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let prev_val: Option<Value> = prev_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok());
                    let effective_prev = prev_val
                        .as_ref()
                        .or_else(|| defaults.get(&k));

                    if effective_prev == Some(&v) {
                        continue;
                    }

                    let v_json = serde_json::to_string(&v)?;
                    tx.execute(
                        "INSERT INTO user_settings (user_id, key, value_json, updated_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(user_id, key) DO UPDATE SET
                             value_json = excluded.value_json,
                             updated_at = excluded.updated_at",
                        params![uid, k, v_json, ts],
                    )?;

                    let entry = if k.starts_with("prompt:") {
                        serde_json::json!({
                            "oldLen": prev_val.as_ref().and_then(Value::as_str).map(|s| s.chars().count()),
                            "newLen": v.as_str().map(|s| s.chars().count()).unwrap_or(0),
                        })
                    } else {
                        serde_json::json!({
                            "from": effective_prev.cloned().unwrap_or(Value::Null),
                            "to": v,
                        })
                    };
                    diff.insert(k, entry);
                }
                tx.commit()?;
                Ok(diff)
            })
            .await?;

        let updated = self.get_user_settings_json(user_id).await?;
        Ok((updated, changes))
    }

    pub async fn get_effective_prompt(&self, user_id: &str, key: &str) -> Result<String, AppError> {
        let norm = normalize_setting_key(key)
            .filter(|k| k.starts_with("prompt:"))
            .ok_or_else(|| AppError::BadRequest(format!("Invalid prompt key '{key}'")))?;

        let uid = user_id.to_string();
        let norm_q = norm.clone();
        let override_val: Option<String> = self
            .db
            .call(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM user_settings WHERE user_id = ?1 AND key = ?2",
                        params![uid, norm_q],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(raw.and_then(|s| serde_json::from_str::<String>(&s).ok()))
            })
            .await?;

        if let Some(val) = override_val {
            if !val.trim().is_empty() {
                return Ok(val);
            }
        }

        default_prompt_for_key(&norm)
            .map(|s| s.to_string())
            .ok_or_else(|| AppError::NotFound(format!("No default prompt for '{norm}'")))
    }

    pub async fn reset_prompt(&self, user_id: &str, key: &str) -> Result<String, AppError> {
        let norm = normalize_setting_key(key)
            .filter(|k| k.starts_with("prompt:"))
            .ok_or_else(|| AppError::BadRequest(format!("Invalid prompt key '{key}'")))?;
        let default_val = default_prompt_for_key(&norm)
            .ok_or_else(|| AppError::NotFound(format!("No default prompt for '{norm}'")))?;

        let uid = user_id.to_string();
        let norm_q = norm.clone();
        self.db
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM user_settings WHERE user_id = ?1 AND key = ?2",
                    params![uid, norm_q],
                )?;
                Ok(())
            })
            .await?;

        Ok(default_val.to_string())
    }

    pub async fn get_embedding_provider_id(&self, user_id: &str) -> Result<Option<String>, AppError> {
        let uid = user_id.to_string();
        self.db
            .call(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM user_settings WHERE user_id = ?1 AND key = 'embeddingProviderId'",
                        params![uid],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(raw
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
                    .filter(|s| !s.is_empty()))
            })
            .await
            .map_err(Into::into)
    }

    pub async fn set_embedding_provider_id(
        &self,
        user_id: &str,
        provider_id: Option<&str>,
    ) -> Result<(), AppError> {
        let uid = user_id.to_string();
        let cleaned = provider_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let ts = now_iso();
        self.db
            .call(move |conn| {
                match cleaned {
                    Some(pid) => {
                        let v_json = serde_json::to_string(&Value::String(pid))?;
                        conn.execute(
                            "INSERT INTO user_settings (user_id, key, value_json, updated_at)
                             VALUES (?1, 'embeddingProviderId', ?2, ?3)
                             ON CONFLICT(user_id, key) DO UPDATE SET
                                 value_json = excluded.value_json,
                                 updated_at = excluded.updated_at",
                            params![uid, v_json, ts],
                        )?;
                    }
                    None => {
                        conn.execute(
                            "DELETE FROM user_settings WHERE user_id = ?1 AND key = 'embeddingProviderId'",
                            params![uid],
                        )?;
                    }
                }
                Ok(())
            })
            .await
            .map_err(Into::into)
    }

    pub async fn get_enable_projects_auto_learn(&self, user_id: &str) -> Result<bool, AppError> {
        self.get_bool_setting(
            user_id,
            "enableProjectsAutoLearn",
            "enable_projects_auto_learn",
            false,
        )
        .await
    }

    pub async fn get_group_my_day_by_project(&self, user_id: &str) -> Result<bool, AppError> {
        self.get_bool_setting(
            user_id,
            "groupMyDayByProject",
            "group_my_day_by_project",
            false,
        )
        .await
    }

    async fn get_bool_setting(
        &self,
        user_id: &str,
        camel_key: &'static str,
        snake_key: &'static str,
        default_val: bool,
    ) -> Result<bool, AppError> {
        let uid = user_id.to_string();
        self.db
            .call(move |conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM user_settings
                         WHERE user_id = ?1 AND key IN (?2, ?3)
                         ORDER BY CASE WHEN key = ?2 THEN 0 ELSE 1 END
                         LIMIT 1",
                        params![uid, camel_key, snake_key],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(raw
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.as_bool())
                    .unwrap_or(default_val))
            })
            .await
            .map_err(Into::into)
    }
}

fn normalize_setting_key(raw: &str) -> Option<String> {
    if let Some(suffix) = raw.strip_prefix("prompt:") {
        if suffix.is_empty()
            || !suffix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return None;
        }
        return Some(raw.to_string());
    }

    match raw {
        "defaultTone" | "default_tone" => Some("defaultTone".to_string()),
        "undoSendSeconds" | "undo_send_seconds" => Some("undoSendSeconds".to_string()),
        "pollIntervalSecs" | "poll_interval_secs" => Some("pollIntervalSecs".to_string()),
        "initialSyncDays" | "initial_sync_days" => Some("initialSyncDays".to_string()),
        "quietHoursStart" | "quiet_hours_start" => Some("quietHoursStart".to_string()),
        "quietHoursEnd" | "quiet_hours_end" => Some("quietHoursEnd".to_string()),
        "digestSchedule" | "digest_schedule" => Some("digestSchedule".to_string()),
        "retentionDays" | "retention_days" => Some("retentionDays".to_string()),
        "disableOnboarding" | "disable_onboarding" => Some("disableOnboarding".to_string()),
        "enableChatBubble" | "enable_chat_bubble" => Some("enableChatBubble".to_string()),
        "muteMarketingNotifications" | "mute_marketing_notifications" => {
            Some("muteMarketingNotifications".to_string())
        }
        "enableDesktopNotifications" | "enable_desktop_notifications" => {
            Some("enableDesktopNotifications".to_string())
        }
        "timezoneOffsetMinutes" | "timezone_offset_minutes" => {
            Some("timezoneOffsetMinutes".to_string())
        }
        "enableEveningWrapup" | "enable_evening_wrapup" => {
            Some("enableEveningWrapup".to_string())
        }
        "eveningWrapupHour" | "evening_wrapup_hour" => {
            Some("eveningWrapupHour".to_string())
        }
        "enableSentViaAxiom" | "enable_sent_via_axiom" => {
            Some("enableSentViaAxiom".to_string())
        }
        "embeddingProviderId" | "embedding_provider_id" => {
            Some("embeddingProviderId".to_string())
        }
        "enableProjectsAutoLearn" | "enable_projects_auto_learn" => {
            Some("enableProjectsAutoLearn".to_string())
        }
        "groupMyDayByProject" | "group_my_day_by_project" => {
            Some("groupMyDayByProject".to_string())
        }
        "theme" => Some("theme".to_string()),
        "language" => Some("language".to_string()),
        _ => None,
    }
}

fn validate_setting_entry(key: &str, v: &Value) -> Result<Value, AppError> {
    if key.starts_with("prompt:") {
        let s = v.as_str().ok_or_else(|| {
            AppError::BadRequest(format!("Setting '{key}' must be a string"))
        })?;
        validate_prompt_text(key, s).map_err(AppError::BadRequest)?;
        return Ok(Value::String(s.trim().to_string()));
    }

    match key {
        "defaultTone" => {
            let s = v
                .as_str()
                .map(|x| x.trim().to_ascii_lowercase())
                .ok_or_else(|| AppError::BadRequest("defaultTone must be a string".to_string()))?;
            if !matches!(
                s.as_str(),
                "professional" | "friendly" | "brief" | "detailed"
            ) {
                return Err(AppError::BadRequest(
                    "defaultTone must be one of: professional, friendly, brief, detailed"
                        .to_string(),
                ));
            }
            Ok(Value::String(s))
        }
        "undoSendSeconds" => validate_u64_range(key, v, 0, 60),
        "quietHoursStart" | "quietHoursEnd" | "eveningWrapupHour" => {
            validate_u64_range(key, v, 0, 23)
        }
        "pollIntervalSecs" => validate_u64_range(key, v, 15, 86_400),
        "initialSyncDays" | "retentionDays" => validate_u64_range(key, v, 1, 3_650),
        "digestSchedule" => {
            let s = v.as_str().map(str::trim).ok_or_else(|| {
                AppError::BadRequest("digestSchedule must be a string".to_string())
            })?;
            if s.is_empty() || s.len() > 64 {
                return Err(AppError::BadRequest(
                    "digestSchedule must be a non-empty cron string or 'off'".to_string(),
                ));
            }
            Ok(Value::String(s.to_string()))
        }
        "disableOnboarding"
        | "enableChatBubble"
        | "muteMarketingNotifications"
        | "enableDesktopNotifications"
        | "enableEveningWrapup"
        | "enableSentViaAxiom"
        | "enableProjectsAutoLearn"
        | "groupMyDayByProject" => {
            let b = v.as_bool().ok_or_else(|| {
                AppError::BadRequest(format!("{key} must be a boolean"))
            })?;
            Ok(Value::Bool(b))
        }
        "embeddingProviderId" => match v {
            Value::Null => Ok(Value::Null),
            Value::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    Ok(Value::Null)
                } else if t.len() > 128 {
                    Err(AppError::BadRequest(
                        "embeddingProviderId exceeds maximum length".to_string(),
                    ))
                } else {
                    Ok(Value::String(t.to_string()))
                }
            }
            _ => Err(AppError::BadRequest(
                "embeddingProviderId must be a string or null".to_string(),
            )),
        },
        "timezoneOffsetMinutes" => {
            let n = v.as_i64().ok_or_else(|| {
                AppError::BadRequest("timezoneOffsetMinutes must be an integer".to_string())
            })?;
            if !(-720..=840).contains(&n) {
                return Err(AppError::BadRequest(
                    "timezoneOffsetMinutes must be between -720 and 840".to_string(),
                ));
            }
            Ok(Value::Number(n.into()))
        }
        "theme" => {
            let raw = v
                .as_str()
                .map(|x| x.trim().to_ascii_lowercase())
                .ok_or_else(|| AppError::BadRequest("theme must be a string".to_string()))?;
            let normalized = if raw == "solarized" {
                "solarized-light".to_string()
            } else {
                raw
            };
            if !ThemeId::ALL.iter().any(|t| t.as_str() == normalized) {
                return Err(AppError::BadRequest(
                    "theme must be one of: dark, light, solarized-light, solarized-dark, colorful"
                        .to_string(),
                ));
            }
            Ok(Value::String(normalized))
        }
        "language" => {
            let s = v.as_str().map(str::trim).ok_or_else(|| {
                AppError::BadRequest("language must be a string".to_string())
            })?;
            if s.is_empty()
                || s.len() > 24
                || !s
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(AppError::BadRequest(
                    "Invalid language code".to_string(),
                ));
            }
            Ok(Value::String(s.to_string()))
        }
        _ => Err(AppError::BadRequest(format!("Unknown settings key '{key}'"))),
    }
}

fn validate_u64_range(key: &str, v: &Value, min: u64, max: u64) -> Result<Value, AppError> {
    let n = v
        .as_u64()
        .ok_or_else(|| AppError::BadRequest(format!("{key} must be a non-negative integer")))?;
    if n < min || n > max {
        return Err(AppError::BadRequest(format!(
            "{key} must be between {min} and {max}"
        )));
    }
    Ok(Value::Number(n.into()))
}
