use crate::db::now_iso;
use crate::error::{AppError, AppResult};
use crate::middleware::auth::{AuthUser, SignedMediaAuth};
use crate::services::embeddings::IndexChunkInput;
use crate::services::ocr::{OcrService, RotatedPagesMetadata};
use crate::services::storage::{ensure_cas_blob_row, sanitize_zip_entry_name, LocalBlobStore};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use axiom_shared::{
    AttachmentLinkedEmailDto, AttachmentMetadataDto, AttachmentPagesResponseDto,
    AttachmentTextDto, RotatePdfRequest, RotatePdfResponseDto, SignedMediaUrlDto, TaskPriority,
    UpdateAttachmentTextRequest,
};
use chrono::Utc;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/download", get(download_signed_blob))
        .route("/{sha256}", get(get_attachment_metadata))
        .route("/{sha256}/signed-url", get(get_signed_url))
        .route("/{sha256}/text", get(get_attachment_text).put(update_attachment_text))
        .route("/{sha256}/pages", get(get_attachment_pages))
        .route("/{sha256}/rotate", post(rotate_attachment_pdf))
}

#[derive(Debug, Default, Deserialize)]
struct DownloadQuery {
    #[serde(default)]
    inline: Option<String>,
    #[serde(default, rename = "amp;inline")]
    amp_inline: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default, rename = "amp;filename")]
    amp_filename: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignedUrlQuery {
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    filename: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct PagesQuery {
    #[serde(default)]
    start: Option<usize>,
    #[serde(default)]
    end: Option<usize>,
}

fn validate_sha256_param(sha256: &str) -> Result<(), AppError> {
    if !LocalBlobStore::is_valid_sha256(sha256) {
        return Err(AppError::BadRequest(
            "Invalid SHA-256 identifier: expected 64 lowercase hex characters".to_string(),
        ));
    }
    Ok(())
}

fn is_unsafe_inline_mime(mime: &str) -> bool {
    let lower = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    lower.starts_with("text/html")
        || lower.starts_with("application/xhtml")
        || lower.starts_with("image/svg")
        || lower.starts_with("text/xml")
        || lower.starts_with("application/xml")
        || lower.contains("+xml")
        || lower.contains("javascript")
        || lower == "application/octet-stream"
        || lower.is_empty()
}

fn build_content_disposition(disposition: &str, filename: &str) -> HeaderValue {
    let clean = sanitize_zip_entry_name(filename).replace('"', "'");
    let header_str = format!("{disposition}; filename=\"{clean}\"");
    HeaderValue::from_str(&header_str)
        .unwrap_or_else(|_| HeaderValue::from_static("attachment; filename=\"attachment.bin\""))
}

async fn verify_user_owns_blob_filtered(
    state: &AppState,
    user_id: &str,
    sha256: &str,
    active_only: bool,
) -> AppResult<Vec<AttachmentLinkedEmailDto>> {
    let uid = user_id.to_string();
    let sha = sha256.to_string();

    let linked = state
        .db
        .call(move |conn| {
            let sql = if active_only {
                "SELECT ea.email_id, ea.id, ea.original_filename, e.subject, e.from_address, e.received_at
                 FROM email_attachments ea
                 JOIN emails e ON e.id = ea.email_id
                 WHERE ea.sha256 = ?1 AND ea.user_id = ?2 AND e.user_id = ?2 AND e.is_trashed = 0 AND ea.superseded_by_id IS NULL
                 ORDER BY e.received_at DESC"
            } else {
                "SELECT ea.email_id, ea.id, ea.original_filename, e.subject, e.from_address, e.received_at
                 FROM email_attachments ea
                 JOIN emails e ON e.id = ea.email_id
                 WHERE ea.sha256 = ?1 AND ea.user_id = ?2 AND e.user_id = ?2 AND e.is_trashed = 0
                 ORDER BY e.received_at DESC"
            };
            let mut stmt = conn.prepare(sql)?;
            let rows = stmt.query_map(params![sha, uid], |r| {
                Ok(AttachmentLinkedEmailDto {
                    email_id: r.get(0)?,
                    attachment_id: r.get(1)?,
                    original_filename: r.get(2)?,
                    subject: r.get(3)?,
                    from_address: r.get(4)?,
                    received_at: r.get(5)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await?;

    if linked.is_empty() {
        return Err(AppError::NotFound(format!(
            "Attachment '{sha256}' not found"
        )));
    }
    Ok(linked)
}

async fn verify_user_owns_blob(
    state: &AppState,
    user_id: &str,
    sha256: &str,
) -> AppResult<Vec<AttachmentLinkedEmailDto>> {
    verify_user_owns_blob_filtered(state, user_id, sha256, false).await
}

async fn verify_user_owns_active_blob(
    state: &AppState,
    user_id: &str,
    sha256: &str,
) -> AppResult<Vec<AttachmentLinkedEmailDto>> {
    verify_user_owns_blob_filtered(state, user_id, sha256, true).await
}

fn if_none_match_matches(headers: &HeaderMap, etag: &str) -> bool {
    let Some(raw) = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    raw.split(',').any(|part| {
        let trimmed = part.trim();
        let unweakened = trimmed.strip_prefix("W/").unwrap_or(trimmed);
        trimmed == "*" || unweakened == etag
    })
}

async fn download_signed_blob(
    auth: SignedMediaAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<DownloadQuery>,
) -> Result<Response, AppError> {
    let sha = auth.sha256.clone();
    let blob_row: Option<(String, String)> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT storage_key, mime_type FROM cas_blobs WHERE sha256 = ?1",
                params![sha],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((storage_key, mime_type)) = blob_row else {
        return Err(AppError::NotFound("Blob not found".to_string()));
    };

    let etag = format!("\"{}\"", auth.sha256);
    if if_none_match_matches(&headers, &etag) {
        let mut resp = Response::new(Body::empty());
        *resp.status_mut() = StatusCode::NOT_MODIFIED;
        if let Ok(etag_val) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, etag_val);
        }
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=300"),
        );
        resp.headers_mut().insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return Ok(resp);
    }

    let (stream, byte_len) = state
        .storage
        .open_stream(&storage_key)
        .await
        .map_err(|_| AppError::NotFound("Blob file missing from storage".to_string()))?;

    let inline_val = q.inline.as_deref().or(q.amp_inline.as_deref());
    let want_inline = matches!(inline_val, Some("1") | Some("true"));
    let disp = if want_inline && !is_unsafe_inline_mime(&mime_type) {
        "inline"
    } else {
        "attachment"
    };

    let fallback_name = format!("{}.bin", &auth.sha256[..12]);
    let fname = q
        .filename
        .as_deref()
        .or(q.amp_filename.as_deref())
        .unwrap_or(&fallback_name);

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    if let Ok(len_val) = HeaderValue::from_str(&byte_len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, len_val);
    }
    if let Ok(etag_val) = HeaderValue::from_str(&etag) {
        resp.headers_mut().insert(header::ETAG, etag_val);
    }
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        build_content_disposition(disp, fname),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    Ok(resp)
}

async fn get_attachment_metadata(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sha256): Path<String>,
) -> AppResult<Json<AttachmentMetadataDto>> {
    validate_sha256_param(&sha256)?;
    let linked_emails = verify_user_owns_blob(&state, &user.id, &sha256).await?;

    let sha_q = sha256.clone();
    let uid_q = user.id.clone();
    let row = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT cb.sha256, cb.byte_size, cb.mime_type, cb.page_count, cb.ocr_status,
                        cb.extracted_text, uco.edited_text,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_category END,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_severity END,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_reason END,
                        COALESCE(uco.rotated_pages_json, cb.rotated_pages_json),
                        cb.created_at, COALESCE(uco.updated_at, cb.updated_at)
                 FROM cas_blobs cb
                 LEFT JOIN user_cas_overlays uco ON uco.sha256 = cb.sha256 AND uco.user_id = ?2
                 WHERE cb.sha256 = ?1",
                params![sha_q, uid_q],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<String>>(8)?,
                        r.get::<_, Option<String>>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, String>(12)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((
        sha256,
        byte_size,
        mime_type,
        page_count,
        ocr_status,
        extracted_text,
        edited_text,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
        rotated_pages_json,
        created_at,
        updated_at,
    )) = row
    else {
        return Err(AppError::NotFound("Attachment metadata not found".to_string()));
    };

    let original_filename = linked_emails
        .first()
        .map(|l| l.original_filename.clone())
        .unwrap_or_else(|| format!("{}.bin", &sha256[..12]));
    let active_text = edited_text.as_deref().or(extracted_text.as_deref()).unwrap_or("");
    let extracted_text_chars = active_text.chars().count();
    let rotated_pages: Value = serde_json::from_str(&rotated_pages_json).unwrap_or_else(|_| json!({}));

    Ok(Json(AttachmentMetadataDto {
        sha256,
        original_filename,
        mime_type,
        byte_size,
        page_count,
        ocr_status,
        extracted_text_chars,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
        rotated_pages,
        created_at,
        updated_at,
        linked_emails,
    }))
}

async fn get_signed_url(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sha256): Path<String>,
    Query(q): Query<SignedUrlQuery>,
) -> AppResult<Json<SignedMediaUrlDto>> {
    validate_sha256_param(&sha256)?;
    let linked = verify_user_owns_blob(&state, &user.id, &sha256).await?;

    let sha_q = sha256.clone();
    let mime_type: String = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT mime_type FROM cas_blobs WHERE sha256 = ?1",
                params![sha_q],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .await?;

    let expires_in_seconds = q.expires_in.unwrap_or(3600).clamp(60, 86_400);
    let exp = Utc::now().timestamp() + expires_in_seconds as i64;
    let sig = state.crypto.sign_media_token(&sha256, exp);

    let filename = q
        .filename
        .filter(|s| !s.trim().is_empty())
        .or_else(|| linked.first().map(|l| l.original_filename.clone()))
        .unwrap_or_else(|| format!("{}.bin", &sha256[..12]));
    let encoded_fn = url::form_urlencoded::byte_serialize(filename.as_bytes()).collect::<String>();
    let url = format!(
        "/api/attachments/download?sha256={sha256}&exp={exp}&sig={sig}&filename={encoded_fn}"
    );

    Ok(Json(SignedMediaUrlDto {
        url,
        sha256,
        filename,
        mime_type,
        expires_at: exp,
        expires_in_seconds,
    }))
}

async fn get_attachment_text(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sha256): Path<String>,
) -> AppResult<Json<AttachmentTextDto>> {
    validate_sha256_param(&sha256)?;
    verify_user_owns_blob(&state, &user.id, &sha256).await?;

    let sha_q = sha256.clone();
    let uid_q = user.id.clone();
    let row = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT cb.ocr_status, cb.extracted_text, cb.original_text, cb.ocr_text, uco.edited_text,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_category END,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_severity END,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_reason END
                 FROM cas_blobs cb
                 LEFT JOIN user_cas_overlays uco ON uco.sha256 = cb.sha256 AND uco.user_id = ?2
                 WHERE cb.sha256 = ?1",
                params![sha_q, uid_q],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((
        ocr_status,
        extracted_text,
        original_text,
        ocr_text,
        edited_text,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
    )) = row
    else {
        return Err(AppError::NotFound("Attachment not found".to_string()));
    };

    let active_text = edited_text
        .clone()
        .or_else(|| extracted_text.clone())
        .or_else(|| ocr_text.clone())
        .or_else(|| original_text.clone());
    let text_chars = active_text.as_deref().map(|s| s.chars().count()).unwrap_or(0);

    Ok(Json(AttachmentTextDto {
        sha256,
        ocr_status,
        text: active_text,
        original_text,
        ocr_text,
        edited_text,
        text_chars,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
    }))
}

async fn update_attachment_text(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sha256): Path<String>,
    Json(req): Json<UpdateAttachmentTextRequest>,
) -> AppResult<Json<AttachmentTextDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot edit attachment text".to_string(),
        ));
    }
    validate_sha256_param(&sha256)?;
    verify_user_owns_blob(&state, &user.id, &sha256).await?;

    let edited = req.edited_text.trim().to_string();
    if edited.is_empty() {
        return Err(AppError::BadRequest(
            "Edited attachment text cannot be empty".to_string(),
        ));
    }
    let dismiss = req.dismiss_anomaly.unwrap_or(false);
    let ts = now_iso();
    let sha_q = sha256.clone();
    let uid_q = user.id.clone();

    let updated_row = state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let dismiss_flag: i64 = if dismiss { 1 } else { 0 };
            tx.execute(
                "INSERT INTO user_cas_overlays (user_id, sha256, edited_text, anomaly_dismissed, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(user_id, sha256) DO UPDATE SET
                     edited_text = excluded.edited_text,
                     anomaly_dismissed = CASE WHEN excluded.anomaly_dismissed != 0 THEN 1 ELSE user_cas_overlays.anomaly_dismissed END,
                     updated_at = excluded.updated_at",
                params![uid_q, sha_q, edited, dismiss_flag, ts],
            )?;

            // Mirror edited_text to cas_blobs only when this user is the sole owner of the blob
            // (preserves single-tenant cas_blobs.edited_text schema expectations without leaking cross-tenant).
            let owner_count: i64 = tx.query_row(
                "SELECT COUNT(DISTINCT user_id) FROM email_attachments WHERE sha256 = ?1",
                params![sha_q],
                |r| r.get(0),
            )?;
            if owner_count <= 1 {
                tx.execute(
                    "UPDATE cas_blobs SET edited_text = ?1, updated_at = ?2 WHERE sha256 = ?3",
                    params![edited, ts, sha_q],
                )?;
            }

            let row = tx.query_row(
                "SELECT cb.ocr_status, cb.extracted_text, cb.original_text, cb.ocr_text, uco.edited_text,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_category END,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_severity END,
                        CASE WHEN COALESCE(uco.anomaly_dismissed, 0) != 0 THEN NULL ELSE cb.anomaly_reason END
                 FROM cas_blobs cb
                 LEFT JOIN user_cas_overlays uco ON uco.sha256 = cb.sha256 AND uco.user_id = ?2
                 WHERE cb.sha256 = ?1",
                params![sha_q, uid_q],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                    ))
                },
            )?;
            tx.commit()?;
            Ok(row)
        })
        .await?;

    // Re-chunk and re-embed the attachment for this user so RAG vectors match edited_text
    let sha_rag = sha256.clone();
    let uid_rag = user.id.clone();
    type AttachmentRagMeta = (String, String, String, String, String, String, Option<String>);
    let rag_meta: Option<AttachmentRagMeta> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT e.account_id, e.id, e.subject, ea.original_filename, e.from_address, e.received_at, acc.llm_provider_id
                 FROM email_attachments ea
                 JOIN emails e ON e.id = ea.email_id
                 LEFT JOIN email_accounts acc ON acc.id = e.account_id
                 WHERE ea.sha256 = ?1 AND ea.user_id = ?2 AND e.user_id = ?2
                   AND e.is_trashed = 0 AND ea.superseded_by_id IS NULL
                 ORDER BY e.received_at DESC
                 LIMIT 1",
                params![sha_rag, uid_rag],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    if let Some((account_id, email_id, subj, fname, sender, received_at, llm_provider_id)) = rag_meta {
        let input = IndexChunkInput {
            user_id: user.id.clone(),
            account_id,
            source_type: "attachment".to_string(),
            source_id: sha256.clone(),
            email_id: Some(email_id),
            title: format!("{subj} [{fname}]"),
            sender,
            received_at,
            content_text: req.edited_text.trim().to_string(),
        };
        if let Err(e) = state
            .rag
            .reindex_attachment_for_user(input, llm_provider_id.as_deref(), TaskPriority::High)
            .await
        {
            tracing::warn!(sha256 = %sha256, error = %e, "Failed re-embedding edited attachment; clearing stale RAG chunks");
            let uid_del = user.id.clone();
            let sha_del = sha256.clone();
            let _ = state
                .db
                .call(move |conn| {
                    conn.execute(
                        "DELETE FROM rag_chunks WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2",
                        params![uid_del, sha_del],
                    )?;
                    Ok(())
                })
                .await;
        }
    }

    state
        .audit
        .record(
            Some(&user.id),
            "ATTACHMENT_TEXT_EDITED",
            "cas_blob",
            Some(&sha256),
            json!({ "chars": req.edited_text.chars().count(), "dismissAnomaly": dismiss }),
        )
        .await;

    let (
        ocr_status,
        extracted_text,
        original_text,
        ocr_text,
        edited_text,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
    ) = updated_row;
    let active = edited_text.clone().or_else(|| extracted_text.clone());
    let text_chars = active.as_deref().map(|s| s.chars().count()).unwrap_or(0);

    Ok(Json(AttachmentTextDto {
        sha256,
        ocr_status,
        text: active,
        original_text,
        ocr_text,
        edited_text,
        text_chars,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
    }))
}

async fn get_attachment_pages(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sha256): Path<String>,
    Query(q): Query<PagesQuery>,
) -> AppResult<Json<AttachmentPagesResponseDto>> {
    validate_sha256_param(&sha256)?;
    verify_user_owns_blob(&state, &user.id, &sha256).await?;

    let sha_q = sha256.clone();
    let row: Option<(String, String, Option<i64>)> = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT storage_key, mime_type, page_count FROM cas_blobs WHERE sha256 = ?1",
                params![sha_q],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((storage_key, mime_type, stored_pages)) = row else {
        return Err(AppError::NotFound("Attachment not found".to_string()));
    };

    if mime_type != "application/pdf" && !storage_key.to_ascii_lowercase().ends_with(".pdf") {
        return Err(AppError::BadRequest(
            "Page thumbnail rendering is only supported for PDF attachments".to_string(),
        ));
    }

    let pdf_bytes = state
        .storage
        .get_bytes(&storage_key)
        .await
        .map_err(|_| AppError::NotFound("PDF blob missing from storage".to_string()))?;

    let start = q.start.unwrap_or(1).max(1);
    let end = q.end.unwrap_or(start + 19).max(start);
    let ocr = state.ocr.clone();

    let (page_count, pages) = tokio::task::spawn_blocking(move || {
        ocr.render_pdf_thumbnails(&pdf_bytes, start, end)
    })
    .await
    .map_err(|e| AppError::Internal(format!("Render task failed: {e}")))?
    .map_err(|e| AppError::BadRequest(format!("PDF rendering failed: {e}")))?;

    if stored_pages != Some(page_count as i64) {
        let sha_u = sha256.clone();
        let ts = now_iso();
        let _ = state
            .db
            .call(move |conn| {
                conn.execute(
                    "UPDATE cas_blobs SET page_count = ?1, updated_at = ?2 WHERE sha256 = ?3",
                    params![page_count as i64, ts, sha_u],
                )?;
                Ok(())
            })
            .await;
    }

    Ok(Json(AttachmentPagesResponseDto {
        sha256,
        page_count,
        pages,
    }))
}

async fn rotate_attachment_pdf(
    user: AuthUser,
    State(state): State<AppState>,
    Path(sha256): Path<String>,
    Json(req): Json<RotatePdfRequest>,
) -> AppResult<Json<RotatePdfResponseDto>> {
    if !user.role.can_write() {
        return Err(AppError::Forbidden(
            "Viewer role cannot rotate PDF attachments".to_string(),
        ));
    }
    validate_sha256_param(&sha256)?;
    let linked_emails = verify_user_owns_active_blob(&state, &user.id, &sha256).await?;
    if let Some(ref target_att) = req.email_attachment_id {
        if !linked_emails.iter().any(|l| &l.attachment_id == target_att) {
            return Err(AppError::NotFound(format!(
                "Active attachment '{target_att}' not found for '{sha256}'"
            )));
        }
    }

    let mut rotations_map: HashMap<usize, i32> = HashMap::new();
    for (k, v) in &req.rotations {
        let p_num: usize = k.trim().parse().map_err(|_| {
            AppError::BadRequest(format!("Invalid page number key '{k}' in rotations"))
        })?;
        let norm = v.rem_euclid(360);
        if matches!(norm, 90 | 180 | 270) {
            rotations_map.insert(p_num, norm);
        }
    }
    if rotations_map.is_empty() {
        return Err(AppError::BadRequest(
            "No valid 90/180/270 page rotations supplied".to_string(),
        ));
    }

    let sha_q = sha256.clone();
    let uid_q = user.id.clone();
    let old_blob = state
        .db
        .call(move |conn| {
            conn.query_row(
                "SELECT cb.storage_key, cb.mime_type, cb.extracted_text, uco.edited_text,
                        cb.rotated_pages_json, uco.rotated_pages_json
                 FROM cas_blobs cb
                 LEFT JOIN user_cas_overlays uco ON uco.sha256 = cb.sha256 AND uco.user_id = ?2
                 WHERE cb.sha256 = ?1",
                params![sha_q, uid_q],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                    ))
                },
            )
            .optional()
            .map_err(Into::into)
        })
        .await?;

    let Some((
        storage_key,
        mime_type,
        base_extracted_text,
        user_edited_text,
        base_rot_json,
        user_rot_json_opt,
    )) = old_blob
    else {
        return Err(AppError::NotFound("Attachment not found".to_string()));
    };
    if mime_type != "application/pdf" && !storage_key.to_ascii_lowercase().ends_with(".pdf") {
        return Err(AppError::BadRequest(
            "Lossless rotation is only supported for PDF attachments".to_string(),
        ));
    }

    let pdf_bytes = state
        .storage
        .get_bytes(&storage_key)
        .await
        .map_err(|_| AppError::NotFound("PDF blob missing from storage".to_string()))?;

    let rot_for_blocking = rotations_map.clone();
    let (rotated_bytes, page_count, applied_count) = tokio::task::spawn_blocking(move || {
        OcrService::rotate_pdf_pages_losslessly(&pdf_bytes, &rot_for_blocking)
    })
    .await
    .map_err(|e| AppError::Internal(format!("Rotation task failed: {e}")))?
    .map_err(|e| AppError::BadRequest(format!("PDF rotation failed: {e}")))?;

    let new_blob = state
        .storage
        .put_bytes(&rotated_bytes, "pdf")
        .await
        .map_err(|e| AppError::Internal(format!("Failed storing rotated PDF: {e}")))?;

    let mut re_ocr_pages: Vec<usize> = rotations_map.keys().copied().collect();
    re_ocr_pages.sort_unstable();

    let should_re_ocr = req.re_ocr.unwrap_or(true);
    let primary_filename = linked_emails
        .first()
        .map(|l| l.original_filename.clone())
        .unwrap_or_else(|| "rotated.pdf".to_string());

    let (
        extracted_text,
        original_text,
        ocr_text,
        db_ocr_status,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
        hints,
    ) = if should_re_ocr {
        let ocr_res = state
            .ocr
            .process_pdf_with_filename(
                &primary_filename,
                &rotated_bytes,
                Some(&re_ocr_pages),
                base_extracted_text.as_deref(),
                Some(&state.vision_ocr),
                Some(&user.id),
                TaskPriority::High,
            )
            .await;
        let status = ocr_res.db_ocr_status().to_string();
        (
            ocr_res.extracted_text,
            ocr_res.original_text,
            ocr_res.ocr_text,
            status,
            ocr_res.anomaly_category,
            ocr_res.anomaly_severity,
            ocr_res.anomaly_reason,
            ocr_res.rotated_pages,
        )
    } else {
        re_ocr_pages.clear();
        let ex = base_extracted_text.unwrap_or_default();
        (
            ex.clone(),
            ex,
            String::new(),
            "completed".to_string(),
            None,
            None,
            None,
            Vec::new(),
        )
    };

    let new_user_edited_text = match user_edited_text {
        Some(edited) if !should_re_ocr => Some(edited),
        Some(edited) => crate::services::ocr::merge_unrotated_page_blocks(
            &edited,
            &extracted_text,
            &re_ocr_pages,
            page_count,
        ),
        None => None,
    };

    let mut base_rot_meta = RotatedPagesMetadata::from_json_str(&base_rot_json);
    base_rot_meta.hints = hints.clone();
    for (p, delta) in &rotations_map {
        let entry = base_rot_meta.applied.entry(*p).or_insert(0);
        *entry = (*entry + delta).rem_euclid(360);
    }
    let base_rot_meta_json =
        serde_json::to_string(&base_rot_meta).unwrap_or_else(|_| "{}".to_string());

    let user_rot_src = user_rot_json_opt.as_deref().unwrap_or(&base_rot_json);
    let mut user_rot_meta = RotatedPagesMetadata::from_json_str(user_rot_src);
    user_rot_meta.hints = hints;
    for (p, delta) in &rotations_map {
        let entry = user_rot_meta.applied.entry(*p).or_insert(0);
        *entry = (*entry + delta).rem_euclid(360);
    }
    let user_rot_meta_json =
        serde_json::to_string(&user_rot_meta).unwrap_or_else(|_| "{}".to_string());

    ensure_cas_blob_row(
        &state.db,
        &new_blob,
        "application/pdf",
        Some(page_count as i64),
        &db_ocr_status,
    )
    .await
    .map_err(|e| AppError::Internal(format!("Failed persisting cas_blobs row: {e}")))?;

    let new_sha = new_blob.sha256.clone();
    let old_sha = sha256.clone();
    let uid = user.id.clone();
    let ts = now_iso();
    let extracted_chars = new_user_edited_text
        .as_deref()
        .unwrap_or(&extracted_text)
        .chars()
        .count();
    let ex_clone = extracted_text.clone();
    let orig_clone = original_text.clone();
    let ocr_clone = ocr_text.clone();
    let status_clone = db_ocr_status.clone();
    let cat_clone = anomaly_category.clone();
    let sev_clone = anomaly_severity.clone();
    let rsn_clone = anomaly_reason.clone();
    let target_att_id = req.email_attachment_id.clone();

    state
        .db
        .call(move |conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing_done: bool = tx
                .query_row(
                    "SELECT ocr_status = 'completed' AND extracted_text IS NOT NULL FROM cas_blobs WHERE sha256 = ?1",
                    params![new_sha],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(false);
            if !existing_done || new_sha != old_sha {
                tx.execute(
                    "UPDATE cas_blobs
                     SET page_count = ?1, ocr_status = ?2, extracted_text = ?3, original_text = ?4,
                         ocr_text = ?5, anomaly_category = ?6, anomaly_severity = ?7,
                         anomaly_reason = ?8, rotated_pages_json = ?9, updated_at = ?10
                     WHERE sha256 = ?11 AND (ocr_status != 'completed' OR extracted_text IS NULL)",
                    params![
                        page_count as i64,
                        status_clone,
                        ex_clone,
                        orig_clone,
                        ocr_clone,
                        cat_clone,
                        sev_clone,
                        rsn_clone,
                        base_rot_meta_json,
                        ts,
                        new_sha,
                    ],
                )?;
            }
            tx.execute(
                "INSERT INTO user_cas_overlays (user_id, sha256, edited_text, rotated_pages_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(user_id, sha256) DO UPDATE SET
                     edited_text = COALESCE(excluded.edited_text, user_cas_overlays.edited_text),
                     rotated_pages_json = excluded.rotated_pages_json,
                     updated_at = excluded.updated_at",
                params![uid, new_sha, new_user_edited_text, user_rot_meta_json, ts],
            )?;

            if new_sha != old_sha {
                // Create replacement email_attachments rows with lineage for this user
                let mut stmt = tx.prepare(
                    "SELECT ea.id, ea.email_id, ea.provider_attachment_id, ea.original_filename, ea.mime_type, ea.content_id, ea.is_inline, ea.ai_summary
                     FROM email_attachments ea
                     JOIN emails e ON e.id = ea.email_id
                     WHERE ea.sha256 = ?1 AND ea.user_id = ?2 AND e.user_id = ?2 AND e.is_trashed = 0 AND ea.superseded_by_id IS NULL",
                )?;
                type OldAttRow = (
                    String,
                    String,
                    Option<String>,
                    String,
                    String,
                    Option<String>,
                    i64,
                    Option<String>,
                );
                let old_rows: Vec<OldAttRow> = stmt
                    .query_map(params![old_sha, uid], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(stmt);

                for (old_id, email_id, prov_att_id, fname, mtype, cid, is_inline, ai_sum) in
                    old_rows
                {
                    if let Some(ref only_att) = target_att_id {
                        if &old_id != only_att {
                            continue;
                        }
                    }
                    let new_att_id = format!("att_{}", uuid::Uuid::new_v4().simple());
                    tx.execute(
                        "INSERT INTO email_attachments (
                            id, email_id, user_id, sha256, provider_attachment_id, original_filename,
                            mime_type, byte_size, content_id, is_inline, ai_summary,
                            replaces_attachment_id, superseded_by_id, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13)",
                        params![
                            new_att_id,
                            email_id,
                            uid,
                            new_sha,
                            prov_att_id,
                            fname,
                            mtype,
                            new_blob.byte_size as i64,
                            cid,
                            is_inline,
                            ai_sum,
                            old_id,
                            ts,
                        ],
                    )?;
                    tx.execute(
                        "UPDATE email_attachments SET superseded_by_id = ?1 WHERE id = ?2",
                        params![new_att_id, old_id],
                    )?;
                }
            }

            tx.commit()?;
            Ok(())
        })
        .await?;

    if new_blob.sha256 != sha256 || should_re_ocr {
        let old_sha_rag = sha256.clone();
        let new_sha_rag = new_blob.sha256.clone();
        let uid_rag = user.id.clone();
        type RotateRagMeta = (
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            String,
        );
        let rag_meta: Option<RotateRagMeta> = state
            .db
            .call(move |conn| {
                if new_sha_rag != old_sha_rag {
                    let surviving_old_owner: Option<(
                        String,
                        String,
                        String,
                        String,
                        String,
                        String,
                    )> = conn
                        .query_row(
                            "SELECT e.id, e.account_id, e.subject, ea.original_filename, e.from_address, e.received_at
                             FROM email_attachments ea
                             JOIN emails e ON e.id = ea.email_id
                             WHERE ea.user_id = ?1 AND e.user_id = ?1 AND e.is_trashed = 0
                               AND ea.sha256 = ?2 AND ea.superseded_by_id IS NULL
                             ORDER BY e.received_at DESC, e.rowid DESC, ea.rowid DESC
                             LIMIT 1",
                            params![uid_rag, old_sha_rag],
                            |r| {
                                Ok((
                                    r.get(0)?,
                                    r.get(1)?,
                                    r.get(2)?,
                                    r.get(3)?,
                                    r.get(4)?,
                                    r.get(5)?,
                                ))
                            },
                        )
                        .optional()?;
                    if let Some((surv_eid, surv_aid, subj, fname, sender, rec_at)) =
                        surviving_old_owner
                    {
                        let title_nfc: String = format!("{subj} [{fname}]").nfc().collect();
                        let sender_nfc: String = sender.nfc().collect();
                        conn.execute(
                            "UPDATE rag_chunks
                             SET email_id = ?1,
                                 account_id = ?2,
                                 title = ?3,
                                 sender = ?4,
                                 received_at = ?5
                             WHERE user_id = ?6
                               AND source_type = 'attachment'
                               AND source_id = ?7
                               AND NOT EXISTS (
                                   SELECT 1
                                   FROM email_attachments ea
                                   JOIN emails e ON e.id = ea.email_id
                                   WHERE ea.email_id = rag_chunks.email_id
                                     AND ea.user_id = ?6
                                     AND e.user_id = ?6
                                     AND e.is_trashed = 0
                                     AND ea.sha256 = ?7
                                     AND ea.superseded_by_id IS NULL
                               )",
                            params![
                                surv_eid,
                                surv_aid,
                                title_nfc,
                                sender_nfc,
                                rec_at,
                                uid_rag,
                                old_sha_rag
                            ],
                        )?;
                    } else {
                        conn.execute(
                            "DELETE FROM rag_chunks
                             WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2",
                            params![uid_rag, old_sha_rag],
                        )?;
                    }
                }

                conn.query_row(
                    "SELECT e.account_id, e.id, e.subject, ea.original_filename, e.from_address, e.received_at,
                            acc.llm_provider_id, COALESCE(uco.edited_text, cb.extracted_text, '')
                     FROM email_attachments ea
                     JOIN emails e ON e.id = ea.email_id
                     JOIN cas_blobs cb ON cb.sha256 = ea.sha256
                     LEFT JOIN user_cas_overlays uco ON uco.sha256 = ea.sha256 AND uco.user_id = ea.user_id
                     LEFT JOIN email_accounts acc ON acc.id = e.account_id
                     WHERE ea.sha256 = ?1 AND ea.user_id = ?2 AND e.user_id = ?2
                       AND e.is_trashed = 0 AND ea.superseded_by_id IS NULL
                     ORDER BY e.received_at DESC
                     LIMIT 1",
                    params![new_sha_rag, uid_rag],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(Into::into)
            })
            .await?;

        if let Some((
            account_id,
            email_id,
            subj,
            fname,
            sender,
            received_at,
            llm_provider_id,
            effective_text,
        )) = rag_meta
        {
            let input = IndexChunkInput {
                user_id: user.id.clone(),
                account_id,
                source_type: "attachment".to_string(),
                source_id: new_blob.sha256.clone(),
                email_id: Some(email_id),
                title: format!("{subj} [{fname}]"),
                sender,
                received_at,
                content_text: effective_text.trim().to_string(),
            };
            if let Err(e) = state
                .rag
                .reindex_attachment_for_user(input, llm_provider_id.as_deref(), TaskPriority::High)
                .await
            {
                tracing::warn!(
                    sha256 = %new_blob.sha256,
                    error = %e,
                    "Failed re-embedding rotated attachment; clearing stale RAG chunks"
                );
                let uid_del = user.id.clone();
                let sha_del = new_blob.sha256.clone();
                let _ = state
                    .db
                    .call(move |conn| {
                        conn.execute(
                            "DELETE FROM rag_chunks
                             WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2",
                            params![uid_del, sha_del],
                        )?;
                        Ok(())
                    })
                    .await;
            }
        } else {
            let uid_del = user.id.clone();
            let sha_del = new_blob.sha256.clone();
            let _ = state
                .db
                .call(move |conn| {
                    conn.execute(
                        "DELETE FROM rag_chunks
                         WHERE user_id = ?1 AND source_type = 'attachment' AND source_id = ?2",
                        params![uid_del, sha_del],
                    )?;
                    Ok(())
                })
                .await;
        }
    }

    state
        .audit
        .record(
            Some(&user.id),
            "ATTACHMENT_ROTATED",
            "cas_blob",
            Some(&new_blob.sha256),
            json!({
                "oldSha256": sha256,
                "newSha256": new_blob.sha256,
                "appliedCount": applied_count,
                "reOcrPages": re_ocr_pages,
            }),
        )
        .await;

    Ok(Json(RotatePdfResponseDto {
        success: true,
        old_sha256: sha256,
        new_sha256: new_blob.sha256,
        page_count,
        applied_count,
        re_ocr_pages,
        ocr_status: db_ocr_status,
        extracted_text_chars: extracted_chars,
        anomaly_category,
        anomaly_severity,
        anomaly_reason,
    }))
}
