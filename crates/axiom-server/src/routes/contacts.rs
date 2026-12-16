use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::AuthUser;
use crate::services::embeddings::relink_or_cleanup_attachment_rag_on_removal;
use crate::services::pipeline::recompute_thread_stats;
use crate::services::ssrf::UrlPolicy;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use axiom_shared::{
    fold_for_search, ContactDto, ContactPolicy, ContactsListResponseDto, ContactsQuery,
    PurgeContactResponse, SetSenderPolicyRequest, UnsubscribeResponse, UpdateContactRequest,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::collections::HashSet;
use std::str::FromStr;
use std::time::Duration;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/", get(list_contacts))
        .route("/policy-by-email", post(set_policy_by_email))
        .route("/{id}", get(get_contact).patch(update_contact))
        .route("/{id}/unsubscribe", post(unsubscribe_contact))
        .route("/{id}/purge", delete(purge_contact))
}

fn map_contact_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ContactDto> {
    let policy_str: String = r.get(5)?;
    let topics_json: String = r.get(11)?;
    Ok(ContactDto {
        id: r.get(0)?,
        user_id: r.get(1)?,
        account_id: r.get(2)?,
        email_address: r.get(3)?,
        display_name: r.get(4)?,
        organization: r.get(13)?,
        policy: ContactPolicy::from_str(&policy_str).unwrap_or(ContactPolicy::Normal),
        allow_remote_images: r.get::<_, i64>(6)? != 0,
        unsubscribe_url: r.get(7)?,
        email_count: r.get(8)?,
        avg_priority: r.get(9)?,
        last_contacted_at: r.get(10)?,
        topics: serde_json::from_str(&topics_json).unwrap_or_default(),
        notes: r.get(12)?,
        updated_at: r.get(14)?,
    })
}

async fn get_contact_by_id(state: &AppState, user_id: &str, id: &str) -> AppResult<ContactDto> {
    let uid = user_id.to_string();
    let cid = id.to_string();
    state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT id, user_id, account_id, email_address, display_name,
                        policy, allow_remote_images, unsubscribe_url, email_count,
                        avg_priority, last_contacted_at, topics_json, notes,
                        organization, updated_at
                 FROM contacts WHERE id = ?1 AND user_id = ?2",
                params![cid, uid],
                map_contact_row,
            )
            .optional()
            .map_err(Into::into)
        })
        .await?
        .ok_or_else(|| AppError::NotFound("Contact not found".to_string()))
}

async fn list_contacts(
    user: AuthUser,
    State(state): State<AppState>,
    Query(q): Query<ContactsQuery>,
) -> AppResult<Json<ContactsListResponseDto>> {
    let uid = user.id;
    let policy_filter = q
        .policy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(|s| ContactPolicy::from_str(s).map(|p| p.as_str().to_string()))
        .transpose()
        .map_err(AppError::BadRequest)?;
    let search_folded = q
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_for_search);
    let limit = q.limit.unwrap_or(50).clamp(1, 200) as usize;
    let offset = q.offset.unwrap_or(0).max(0) as usize;

    let all_rows = state
        .db
        .call(move |conn| {
            let mut out = Vec::new();
            if let Some(ref pol) = policy_filter {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, email_address, display_name,
                            policy, allow_remote_images, unsubscribe_url, email_count,
                            avg_priority, last_contacted_at, topics_json, notes,
                            organization, updated_at
                     FROM contacts
                     WHERE user_id = ?1 AND policy = ?2
                     ORDER BY email_count DESC, updated_at DESC",
                )?;
                let rows = stmt.query_map(params![uid, pol], map_contact_row)?;
                for row in rows {
                    out.push(row?);
                }
            } else {
                let mut stmt = conn.prepare(
                    "SELECT id, user_id, account_id, email_address, display_name,
                            policy, allow_remote_images, unsubscribe_url, email_count,
                            avg_priority, last_contacted_at, topics_json, notes,
                            organization, updated_at
                     FROM contacts
                     WHERE user_id = ?1
                     ORDER BY email_count DESC, updated_at DESC",
                )?;
                let rows = stmt.query_map(params![uid], map_contact_row)?;
                for row in rows {
                    out.push(row?);
                }
            }
            Ok(out)
        })
        .await?;

    let filtered: Vec<ContactDto> = if let Some(ref needle) = search_folded {
        all_rows
            .into_iter()
            .filter(|c| {
                fold_for_search(&c.email_address).contains(needle)
                    || c.display_name
                        .as_deref()
                        .map(|d| fold_for_search(d).contains(needle))
                        .unwrap_or(false)
                    || c.organization
                        .as_deref()
                        .map(|o| fold_for_search(o).contains(needle))
                        .unwrap_or(false)
            })
            .collect()
    } else {
        all_rows
    };

    let total = filtered.len() as i64;
    let contacts = filtered
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect();

    Ok(Json(ContactsListResponseDto { contacts, total }))
}

async fn get_contact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<ContactDto>> {
    let dto = get_contact_by_id(&state, &user.id, &id).await?;
    Ok(Json(dto))
}

async fn update_contact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateContactRequest>,
) -> AppResult<Json<ContactDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let existing = get_contact_by_id(&state, &user.id, &id).await?;
    let policy = req.policy.unwrap_or(existing.policy);
    let allow_remote = req
        .allow_remote_images
        .unwrap_or(existing.allow_remote_images);
    let notes = req.notes.unwrap_or(existing.notes);
    let display_name = req.display_name.or(existing.display_name);
    let organization = req.organization.or(existing.organization);
    let now = now_iso();

    let cid = id.clone();
    let uid = user.id.clone();
    let pol_str = policy.as_str().to_string();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE contacts
                 SET policy = ?1, allow_remote_images = ?2, notes = ?3,
                     display_name = ?4, organization = ?5, updated_at = ?6
                 WHERE id = ?7 AND user_id = ?8",
                params![
                    pol_str,
                    if allow_remote { 1 } else { 0 },
                    notes,
                    display_name,
                    organization,
                    now,
                    cid,
                    uid,
                ],
            )?;
            Ok(())
        })
        .await?;

    let updated = get_contact_by_id(&state, &user.id, &id).await?;
    Ok(Json(updated))
}

async fn set_policy_by_email(
    user: AuthUser,
    State(state): State<AppState>,
    Json(req): Json<SetSenderPolicyRequest>,
) -> AppResult<Json<ContactDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let norm_email = req.email_address.trim().to_ascii_lowercase();
    if norm_email.is_empty() || !norm_email.contains('@') {
        return Err(AppError::BadRequest(
            "Valid emailAddress is required".to_string(),
        ));
    }
    let display_name = req
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let pol_str = req.policy.as_str().to_string();
    let archive_existing = req.archive_existing_unread && req.policy == ContactPolicy::Ignored;
    let uid = user.id.clone();
    let email_db = norm_email.clone();
    let now = now_iso();

    let (contact_id, archived_count) = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing_id: Option<String> = tx
                .query_row(
                    "SELECT id FROM contacts WHERE user_id = ?1 AND lower(email_address) = ?2 LIMIT 1",
                    params![uid, email_db],
                    |r| r.get(0),
                )
                .optional()?;

            let cid = if let Some(cid) = existing_id {
                tx.execute(
                    "UPDATE contacts
                     SET policy = ?1,
                         display_name = COALESCE(?2, NULLIF(display_name, '')),
                         updated_at = ?3
                     WHERE id = ?4 AND user_id = ?5",
                    params![pol_str, display_name, now, cid, uid],
                )?;
                cid
            } else {
                let inferred_account: Option<String> = tx
                    .query_row(
                        "SELECT account_id FROM emails
                         WHERE user_id = ?1 AND lower(from_address) = ?2
                         ORDER BY received_at DESC LIMIT 1",
                        params![uid, email_db],
                        |r| r.get(0),
                    )
                    .optional()?;
                let email_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM emails
                     WHERE user_id = ?1 AND lower(from_address) = ?2 AND is_trashed = 0",
                    params![uid, email_db],
                    |r| r.get(0),
                )?;
                let new_id = Uuid::new_v4().to_string();
                tx.execute(
                    "INSERT INTO contacts (
                        id, user_id, account_id, email_address, display_name,
                        policy, allow_remote_images, email_count, avg_priority,
                        topics_json, notes, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, 0.0, '[]', '', ?8)",
                    params![
                        new_id,
                        uid,
                        inferred_account,
                        email_db,
                        display_name,
                        pol_str,
                        email_count,
                        now
                    ],
                )?;
                new_id
            };

            let mut archived = 0usize;
            if archive_existing {
                let mut stmt = tx.prepare(
                    "SELECT DISTINCT thread_id FROM emails
                     WHERE user_id = ?1 AND lower(from_address) = ?2
                       AND is_trashed = 0 AND (is_archived = 0 OR is_read = 0)",
                )?;
                let tids: Vec<String> = stmt
                    .query_map(params![uid, email_db], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(stmt);

                archived = tx.execute(
                    "UPDATE emails
                     SET is_archived = 1, is_read = 1
                     WHERE user_id = ?1 AND lower(from_address) = ?2
                       AND is_trashed = 0 AND (is_archived = 0 OR is_read = 0)",
                    params![uid, email_db],
                )?;

                for tid in tids {
                    recompute_thread_stats(&tx, &tid)?;
                }
            }

            tx.commit()?;
            Ok((cid, archived))
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "CONTACT_POLICY_UPDATED",
            "contact",
            Some(&contact_id),
            json!({
                "email": norm_email,
                "policy": req.policy.as_str(),
                "archivedExisting": archive_existing,
                "archivedCount": archived_count
            }),
        )
        .await;

    if archived_count > 0 {
        state.ws.emit_to_user(
            &user.id,
            "email:updated",
            json!({ "senderEmail": norm_email, "archivedCount": archived_count }),
        );
    }

    let dto = get_contact_by_id(&state, &user.id, &contact_id).await?;
    Ok(Json(dto))
}

async fn unsubscribe_contact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<UnsubscribeResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let contact = get_contact_by_id(&state, &user.id, &id).await?;
    let raw_url = contact
        .unsubscribe_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::BadRequest("Contact has no List-Unsubscribe URL".to_string())
        })?;

    let cleaned_url = raw_url.trim_start_matches('<').trim_end_matches('>').trim();
    let lower = cleaned_url.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Err(AppError::BadRequest(
            "Only HTTP/HTTPS List-Unsubscribe URLs are supported".to_string(),
        ));
    }

    let (parsed_url, client) = state
        .ssrf
        .validate_and_build_client(cleaned_url, UrlPolicy::StrictExternal, Duration::from_secs(15))
        .await?;

    let resp = client
        .post(parsed_url.clone())
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body("List-Unsubscribe=One-Click")
        .send()
        .await
        .map_err(|e| AppError::BadRequest(format!("Unsubscribe request failed: {e}")))?;

    let final_status = if resp.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED
        || resp.status() == reqwest::StatusCode::NOT_FOUND
    {
        let get_resp = client
            .get(parsed_url.clone())
            .send()
            .await
            .map_err(|e| AppError::BadRequest(format!("Unsubscribe GET fallback failed: {e}")))?;
        get_resp.status()
    } else {
        resp.status()
    };

    if !final_status.is_success() && !final_status.is_redirection() {
        return Err(AppError::BadRequest(format!(
            "Unsubscribe endpoint returned HTTP {final_status}"
        )));
    }

    let cid = id.clone();
    let uid = user.id.clone();
    let now = now_iso();
    state
        .db
        .call(move |conn| {
            conn.execute(
                "UPDATE contacts SET policy = 'ignored', updated_at = ?1 WHERE id = ?2 AND user_id = ?3",
                params![now, cid, uid],
            )?;
            Ok(())
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "CONTACT_UNSUBSCRIBE",
            "contact",
            Some(&id),
            json!({ "email": contact.email_address, "url": parsed_url.as_str() }),
        )
        .await;

    Ok(Json(UnsubscribeResponse {
        success: true,
        message: format!("Unsubscribed from {}", contact.email_address),
        policy: ContactPolicy::Ignored,
    }))
}

async fn purge_contact(
    user: AuthUser,
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> AppResult<Json<PurgeContactResponse>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden("Write permission required".to_string()));
    }
    let contact = get_contact_by_id(&state, &user.id, &id).await?;
    let uid = user.id.clone();
    let cid = id.clone();
    let contact_email = contact.email_address.to_ascii_lowercase();

    let emails_deleted = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut stmt = tx.prepare(
                "SELECT id, thread_id FROM emails WHERE user_id = ?1 AND lower(from_address) = ?2",
            )?;
            let pairs = stmt
                .query_map(params![uid, contact_email], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let mut affected_threads = HashSet::new();
            let count = pairs.len();
            let purge_eids: Vec<String> = pairs.iter().map(|(eid, _)| eid.clone()).collect();
            if !purge_eids.is_empty() {
                relink_or_cleanup_attachment_rag_on_removal(&tx, &uid, &purge_eids, false)?;
            }
            for (eid, tid) in pairs {
                affected_threads.insert(tid);
                tx.execute(
                    "DELETE FROM sla_reminders WHERE user_id = ?1 AND (email_id = ?2 OR action_item_id IN (SELECT id FROM action_items WHERE user_id = ?1 AND source_type = 'email' AND source_id = ?2))",
                    params![uid, eid],
                )?;
                tx.execute(
                    "DELETE FROM action_items WHERE user_id = ?1 AND source_type = 'email' AND source_id = ?2",
                    params![uid, eid],
                )?;
                tx.execute(
                    "DELETE FROM rag_chunks WHERE user_id = ?1 AND email_id = ?2",
                    params![uid, eid],
                )?;
                tx.execute(
                    "DELETE FROM email_attachments WHERE user_id = ?1 AND email_id = ?2",
                    params![uid, eid],
                )?;
                tx.execute(
                    "DELETE FROM emails WHERE user_id = ?1 AND id = ?2",
                    params![uid, eid],
                )?;
            }

            for tid in affected_threads {
                recompute_thread_stats(&tx, &tid)?;
            }

            tx.execute(
                "DELETE FROM contacts WHERE id = ?1 AND user_id = ?2",
                params![cid, uid],
            )?;

            tx.commit()?;
            Ok(count)
        })
        .await?;

    state
        .audit
        .record(
            Some(&user.id),
            "CONTACT_PURGE",
            "contact",
            Some(&id),
            json!({ "email": contact.email_address, "emailsDeleted": emails_deleted }),
        )
        .await;

    Ok(Json(PurgeContactResponse {
        success: true,
        emails_deleted,
    }))
}
