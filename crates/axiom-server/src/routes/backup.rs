use crate::error::{AppError, AppResult};
use crate::middleware::auth::AdminOnly;
use crate::services::backup::{
    create_backup_zip_sync, validate_and_stage_backup_zip_sync, TempBackupArchive,
    MAX_BACKUP_UPLOAD_BYTES,
};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Multipart, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use axiom_shared::{ExportBackupRequest, ImportBackupResponseDto};
use chrono::Utc;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/export", post(export_backup_handler))
        .route(
            "/import",
            post(import_backup_handler)
                .layer(DefaultBodyLimit::max(MAX_BACKUP_UPLOAD_BYTES as usize + (4 * 1024 * 1024))),
        )
}

struct ArchiveStreamGuard<S> {
    inner: S,
    _archive: TempBackupArchive,
}

impl<S: futures_util::Stream + Unpin> futures_util::Stream for ArchiveStreamGuard<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

async fn export_backup_handler(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Json(req): Json<ExportBackupRequest>,
) -> AppResult<Response> {
    let data_dir = state.data_dir.clone();
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let req_for_task = req.clone();

    let (archive, manifest) = tokio::task::spawn_blocking(move || {
        create_backup_zip_sync(&data_dir, &db, &crypto, &req_for_task)
    })
    .await
    .map_err(|e| AppError::Internal(format!("Backup export worker failed: {e}")))??;

    state
        .audit
        .record(
            Some(&admin.id),
            "WORKSPACE_BACKUP_EXPORTED",
            "system",
            Some("backup"),
            json!({
                "includeAttachments": manifest.includes_attachments,
                "encryptedMasterKey": manifest.encrypted_master_key,
                "emails": manifest.stats.emails,
                "projects": manifest.stats.projects,
                "storageBlobs": manifest.stats.storage_blobs,
            }),
        )
        .await;

    let file = tokio::fs::File::open(archive.zip_path())
        .await
        .map_err(|e| AppError::Internal(format!("Failed opening generated backup zip: {e}")))?;
    let file_len = file.metadata().await.map(|m| m.len()).ok();
    let stream = ArchiveStreamGuard {
        inner: ReaderStream::with_capacity(file, 64 * 1024),
        _archive: archive,
    };

    let filename = format!("axiom-backup-{}.zip", Utc::now().format("%Y-%m-%d-%H%M%S"));
    let disposition = format!("attachment; filename=\"{filename}\"");

    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(hv) = HeaderValue::from_str(&disposition) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
    }
    if let Some(len) = file_len {
        if let Ok(hv) = HeaderValue::from_str(&len.to_string()) {
            resp.headers_mut().insert(header::CONTENT_LENGTH, hv);
        }
    }
    Ok(resp)
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportBackupQuery {
    #[serde(default)]
    skip_restart: bool,
}

struct TempUploadFile(std::path::PathBuf);

impl Drop for TempUploadFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn import_backup_handler(
    AdminOnly(admin): AdminOnly,
    State(state): State<AppState>,
    Query(query): Query<ImportBackupQuery>,
    mut multipart: Multipart,
) -> AppResult<Json<ImportBackupResponseDto>> {
    tokio::fs::create_dir_all(&state.data_dir)
        .await
        .map_err(|e| AppError::Internal(format!("Failed preparing data directory: {e}")))?;

    let upload_path = state
        .data_dir
        .join(format!(".backup_upload_{}.zip.tmp", Uuid::new_v4()));
    let _upload_guard = TempUploadFile(upload_path.clone());

    let mut saw_file = false;
    let mut passphrase: Option<String> = None;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| AppError::BadRequest(format!("Invalid multipart upload: {e}")))?
    {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" => {
                if saw_file {
                    return Err(AppError::BadRequest(
                        "Only a single backup ZIP file may be uploaded.".to_string(),
                    ));
                }
                let mut out = tokio::fs::File::create(&upload_path)
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed creating temp upload: {e}")))?;
                let mut total: u64 = 0;
                while let Some(chunk) = field
                    .next()
                    .await
                    .transpose()
                    .map_err(|e| AppError::BadRequest(format!("Upload stream error: {e}")))?
                {
                    total = total.saturating_add(chunk.len() as u64);
                    if total > MAX_BACKUP_UPLOAD_BYTES {
                        return Err(AppError::BadRequest(
                            "Backup file exceeds maximum upload limit (1 GiB).".to_string(),
                        ));
                    }
                    out.write_all(&chunk)
                        .await
                        .map_err(|e| AppError::Internal(format!("Failed writing upload: {e}")))?;
                }
                out.flush()
                    .await
                    .map_err(|e| AppError::Internal(format!("Failed flushing upload: {e}")))?;
                if total == 0 {
                    return Err(AppError::BadRequest("Uploaded backup file is empty.".to_string()));
                }
                saw_file = true;
            }
            "passphrase" => {
                let txt = field
                    .text()
                    .await
                    .map_err(|e| AppError::BadRequest(format!("Invalid passphrase field: {e}")))?;
                if !txt.trim().is_empty() {
                    passphrase = Some(txt);
                }
            }
            _ => {}
        }
    }

    if !saw_file {
        return Err(AppError::BadRequest(
            "Missing backup ZIP file in multipart request.".to_string(),
        ));
    }

    let data_dir = state.data_dir.clone();
    let zip_path = upload_path.clone();
    let pw = passphrase.clone();
    let manifest = tokio::task::spawn_blocking(move || {
        validate_and_stage_backup_zip_sync(&data_dir, &zip_path, pw.as_deref())
    })
    .await
    .map_err(|e| AppError::Internal(format!("Backup import worker failed: {e}")))??;

    state
        .audit
        .record(
            Some(&admin.id),
            "WORKSPACE_BACKUP_IMPORT_STAGED",
            "system",
            Some("backup"),
            json!({
                "backupCreatedAt": manifest.created_at,
                "encryptedMasterKey": manifest.encrypted_master_key,
                "emails": manifest.stats.emails,
                "projects": manifest.stats.projects,
                "storageBlobs": manifest.stats.storage_blobs,
            }),
        )
        .await;

    let restart_initiated = !query.skip_restart;
    if restart_initiated {
        state.restart_requested.store(true, Ordering::SeqCst);
        state.shutdown_requested.store(true, Ordering::SeqCst);
        state
            .ai_queue
            .terminate_all(&admin.username, "Applying imported workspace backup");
        let _ = state
            .db
            .call(|conn| {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                Ok(())
            })
            .await;

        let token = state.shutdown_token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            token.cancel();
        });
    }

    Ok(Json(ImportBackupResponseDto {
        staged: true,
        restart_initiated,
        backup_created_at: manifest.created_at,
        stats: manifest.stats,
        message: "Backup verified and staged. Restarting Axiom to apply restore.".to_string(),
    }))
}
