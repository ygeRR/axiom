use crate::db::now_iso;
use axiom_shared::projects::DiscoveryStatusDto;
use axiom_shared::WsEnvelope;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tokio::sync::broadcast;

#[derive(Clone, Default)]
pub struct WsHub {
    channels: Arc<RwLock<HashMap<String, broadcast::Sender<WsEnvelope>>>>,
}

impl WsHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe(&self, user_id: &str) -> broadcast::Receiver<WsEnvelope> {
        let mut guard = self.channels.write().expect("WsHub lock poisoned");
        let sender = guard
            .entry(user_id.to_string())
            .or_insert_with(|| broadcast::channel(256).0);
        sender.subscribe()
    }

    pub fn emit_to_user(&self, user_id: &str, event: &str, payload: Value) {
        let envelope = WsEnvelope {
            event: event.to_string(),
            payload,
            timestamp: now_iso(),
        };
        let guard = self.channels.read().expect("WsHub lock poisoned");
        if let Some(sender) = guard.get(user_id) {
            let _ = sender.send(envelope);
        }
    }

    pub fn cleanup_if_empty(&self, user_id: &str) {
        let mut guard = self.channels.write().expect("WsHub lock poisoned");
        if let Some(sender) = guard.get(user_id) {
            if sender.receiver_count() == 0 {
                guard.remove(user_id);
            }
        }
    }

    pub fn subscriber_count(&self, user_id: &str) -> usize {
        let guard = self.channels.read().expect("WsHub lock poisoned");
        guard
            .get(user_id)
            .map(|sender| sender.receiver_count())
            .unwrap_or(0)
    }

    pub fn emit_email_synced(&self, user_id: &str, account_id: &str, email_id: &str, subject: &str) {
        self.emit_to_user(
            user_id,
            "email:synced",
            json!({
                "accountId": account_id,
                "emailId": email_id,
                "subject": subject,
            }),
        );
    }

    pub fn emit_sync_complete(
        &self,
        user_id: &str,
        account_id: &str,
        processed: u32,
        skipped: u32,
        errors: u32,
    ) {
        self.emit_to_user(
            user_id,
            "sync:complete",
            json!({
                "accountId": account_id,
                "processed": processed,
                "skipped": skipped,
                "errors": errors,
            }),
        );
    }

    pub fn emit_ai_queue(&self, user_id: &str, payload: Value) {
        self.emit_to_user(user_id, "ai:queue", payload);
    }

    pub fn emit_pipeline_status(
        &self,
        user_id: &str,
        email_id: &str,
        account_id: &str,
        subject: &str,
        phase: &str,
    ) {
        self.emit_to_user(
            user_id,
            "pipeline:status",
            json!({
                "emailId": email_id,
                "accountId": account_id,
                "subject": subject,
                "phase": phase,
            }),
        );
    }

    pub fn emit_outbound_updated(
        &self,
        user_id: &str,
        pending_id: &str,
        status: &str,
        subject: Option<&str>,
        error: Option<&str>,
    ) {
        self.emit_to_user(
            user_id,
            "outbound:updated",
            json!({
                "pendingId": pending_id,
                "status": status,
                "subject": subject,
                "error": error,
            }),
        );
    }

    pub fn emit_email_analyzing(
        &self,
        user_id: &str,
        email_id: &str,
        account_id: &str,
        subject: &str,
        phase: &str,
    ) {
        self.emit_to_user(
            user_id,
            "email:analyzing",
            json!({
                "emailId": email_id,
                "accountId": account_id,
                "subject": subject,
                "phase": phase,
            }),
        );
    }

    pub fn emit_email_analyzed(
        &self,
        user_id: &str,
        email_id: &str,
        account_id: &str,
        classification: &str,
        priority: &str,
    ) {
        self.emit_to_user(
            user_id,
            "email:analyzed",
            json!({
                "emailId": email_id,
                "accountId": account_id,
                "classification": classification,
                "priority": priority,
            }),
        );
    }

    pub fn emit_project_updated(
        &self,
        user_id: &str,
        project_id: Option<&str>,
        needs_review_count: i64,
    ) {
        self.emit_to_user(
            user_id,
            "project:updated",
            json!({
                "projectId": project_id,
                "needsReviewCount": needs_review_count,
            }),
        );
    }

    pub fn emit_project_discovery_progress(&self, user_id: &str, status: &DiscoveryStatusDto) {
        let payload = serde_json::to_value(status).unwrap_or_else(|_| json!({}));
        self.emit_to_user(user_id, "project:discovery_progress", payload);
    }
}
