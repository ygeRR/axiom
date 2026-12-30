use crate::db::{now_iso, DbPool};
use crate::services::ai::AiService;
use crate::services::ai_queue::AiQueueService;
use crate::services::audit::AuditService;
use crate::services::chat_agent::ChatAgentService;
use crate::services::crypto::CryptoService;
use crate::services::digest::DigestService;
use crate::services::email::OwaSessionRegistry;
use crate::services::embeddings::EmbeddingService;
use crate::services::notifications::NotificationDispatcher;
use crate::services::ocr::{OcrService, VisionOcrProvider};
use crate::services::outbound::OutboundService;
use crate::services::parser::ParserService;
use crate::services::pipeline::PipelineService;
use crate::services::projects::{ProjectBrainService, ProjectService};
use crate::services::settings::SettingsService;
use crate::services::sla::SlaService;
use crate::services::ssrf::SsrfGuard;
use crate::services::storage::{BlobStore, LocalBlobStore};
use crate::services::telegram::TelegramBotService;
use crate::services::updater::UpdaterService;
use crate::services::webhooks::WebhookService;
use crate::services::ws::WsHub;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct StreamTicketEntry {
    pub user_id: String,
    pub session_id: String,
    pub expires_at: Instant,
}

#[derive(Clone, Default)]
pub struct StreamTicketStore {
    tickets: Arc<RwLock<HashMap<String, StreamTicketEntry>>>,
}

impl StreamTicketStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn issue_with_ttl(&self, user_id: String, session_id: String, ttl: Duration) -> (String, String) {
        let ticket = CryptoService::generate_opaque_token();
        let now_inst = Instant::now();
        let expires_inst = now_inst + ttl;
        let chrono_ttl = ChronoDuration::from_std(ttl).unwrap_or_else(|_| ChronoDuration::seconds(30));
        let expires_at_iso = (Utc::now() + chrono_ttl).to_rfc3339_opts(SecondsFormat::Millis, true);

        let mut guard = self.tickets.write().expect("StreamTicketStore lock poisoned");
        guard.retain(|_, v| v.expires_at > now_inst);
        guard.insert(
            ticket.clone(),
            StreamTicketEntry {
                user_id,
                session_id,
                expires_at: expires_inst,
            },
        );
        (ticket, expires_at_iso)
    }

    pub fn issue(&self, user_id: String, session_id: String) -> (String, String) {
        self.issue_with_ttl(user_id, session_id, Duration::from_secs(30))
    }

    pub fn consume(&self, ticket: &str) -> Option<StreamTicketEntry> {
        let now_inst = Instant::now();
        let mut guard = self.tickets.write().expect("StreamTicketStore lock poisoned");
        guard.retain(|_, v| v.expires_at > now_inst);
        let entry = guard.remove(ticket)?;
        if entry.expires_at > now_inst {
            Some(entry)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct OAuthStateEntry {
    pub user_id: String,
    pub expires_at: Instant,
}

#[derive(Clone, Default)]
pub struct OAuthStateStore {
    states: Arc<RwLock<HashMap<String, OAuthStateEntry>>>,
}

impl OAuthStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn store(&self, state_token: String, user_id: String) {
        let now_inst = Instant::now();
        let expires_inst = now_inst + Duration::from_secs(900);
        let mut guard = self.states.write().expect("OAuthStateStore lock poisoned");
        guard.retain(|_, v| v.expires_at > now_inst);
        guard.insert(
            state_token,
            OAuthStateEntry {
                user_id,
                expires_at: expires_inst,
            },
        );
    }

    pub fn consume(&self, state_token: &str, user_id: &str) -> bool {
        let now_inst = Instant::now();
        let mut guard = self.states.write().expect("OAuthStateStore lock poisoned");
        guard.retain(|_, v| v.expires_at > now_inst);
        let Some(entry) = guard.get(state_token) else {
            return false;
        };
        if entry.user_id != user_id || entry.expires_at <= now_inst {
            return false;
        }
        guard.remove(state_token);
        true
    }
}

#[derive(Clone)]
pub struct AppState {
    pub started_at: Instant,
    pub data_dir: PathBuf,
    pub langs_dir: PathBuf,
    pub db: DbPool,
    pub crypto: CryptoService,
    pub settings: SettingsService,
    pub audit: AuditService,
    pub ssrf: SsrfGuard,
    pub ws: WsHub,
    pub storage: Arc<dyn BlobStore>,
    pub ocr: OcrService,
    pub parser: ParserService,
    pub ai_queue: AiQueueService,
    pub ai: AiService,
    pub vision_ocr: Arc<dyn VisionOcrProvider>,
    pub rag: EmbeddingService,
    pub owa_sessions: OwaSessionRegistry,
    pub webhooks: WebhookService,
    pub notifications: NotificationDispatcher,
    pub pipeline: PipelineService,
    pub outbound: OutboundService,
    pub projects: ProjectService,
    pub project_brain: ProjectBrainService,
    pub chat_agent: ChatAgentService,
    pub sla: SlaService,
    pub digest: DigestService,
    pub telegram: TelegramBotService,
    pub updater: UpdaterService,
    pub stream_tickets: StreamTicketStore,
    pub oauth_states: OAuthStateStore,
    pub shutdown_requested: Arc<AtomicBool>,
    pub restart_requested: Arc<AtomicBool>,
    pub shutdown_token: CancellationToken,
}

impl AppState {
    pub fn initialize(data_dir: &Path, langs_dir: Option<&Path>) -> anyhow::Result<Self> {
        #[cfg(not(windows))]
        #[allow(deprecated)]
        {
            let _ = rustls::crypto::ring::default_provider().install_default();
        }

        std::fs::create_dir_all(data_dir)?;
        crate::services::backup::apply_pending_restore_if_present(data_dir)?;
        std::fs::create_dir_all(data_dir.join("storage"))?;

        let db = DbPool::new(data_dir.join("sqlite.db"))?;
        let crypto = CryptoService::new(data_dir)?;
        let settings = SettingsService::new(db.clone());
        let audit = AuditService::new(db.clone());
        let ssrf = SsrfGuard::new();
        let ws = WsHub::new();
        let storage: Arc<dyn BlobStore> = Arc::new(LocalBlobStore::new(data_dir)?);
        let ocr = OcrService::new(data_dir);
        let parser = ParserService::new(ocr.clone());
        let ai_queue = AiQueueService::new(Some(ws.clone()));
        if let Ok(conn) = db.connect() {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT us.key, us.value_json
                 FROM user_settings us
                 JOIN users u ON u.id = us.user_id
                 WHERE u.role = 'admin'
                   AND us.key IN (
                       'aiQueueGenerationConcurrency',
                       'aiQueueEmbeddingConcurrency',
                       'aiQueueOcrVisionConcurrency'
                   )
                 ORDER BY us.updated_at ASC",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for (key, val_json) in rows.flatten() {
                        if let (Some(lane), Ok(limit)) = (
                            crate::services::ai_queue::lane_for_setting_key(&key),
                            serde_json::from_str::<usize>(&val_json),
                        ) {
                            ai_queue.set_concurrency(lane, limit);
                        }
                    }
                }
            }
        }
        let ai = AiService::new(
            db.clone(),
            crypto.clone(),
            ssrf.clone(),
            ai_queue.clone(),
            settings.clone(),
        );
        let vision_ocr: Arc<dyn VisionOcrProvider> = Arc::new(ai.clone());
        let rag = EmbeddingService::new(db.clone(), ai.clone());
        let owa_sessions = OwaSessionRegistry::new();
        let webhooks = WebhookService::new(ssrf.clone());
        let notifications = NotificationDispatcher::new(
            db.clone(),
            crypto.clone(),
            settings.clone(),
            audit.clone(),
            webhooks.clone(),
        )
        .with_ws(ws.clone());
        let project_brain = ProjectBrainService::new(
            db.clone(),
            ai.clone(),
            ai_queue.clone(),
            settings.clone(),
            ws.clone(),
            notifications.clone(),
        );
        let pipeline = PipelineService::new(
            db.clone(),
            crypto.clone(),
            settings.clone(),
            audit.clone(),
            ws.clone(),
            storage.clone(),
            parser.clone(),
            ai.clone(),
            vision_ocr.clone(),
            rag.clone(),
            notifications.clone(),
            data_dir.to_path_buf(),
            owa_sessions.clone(),
            ssrf.clone(),
        )
        .with_project_brain(project_brain.clone());
        let outbound = OutboundService::new(
            db.clone(),
            settings.clone(),
            audit.clone(),
            ws.clone(),
            pipeline.clone(),
        );
        let projects = ProjectService::new(db.clone(), settings.clone(), ws.clone())
            .with_brain(project_brain.clone())
            .with_outbound(outbound.clone());
        let shutdown_token = CancellationToken::new();
        let chat_agent = ChatAgentService::new(
            db.clone(),
            settings.clone(),
            audit.clone(),
            ai.clone(),
            rag.clone(),
            pipeline.clone(),
            outbound.clone(),
            ws.clone(),
            shutdown_token.clone(),
        )
        .with_projects(projects.clone());
        let sla = SlaService::new(
            db.clone(),
            settings.clone(),
            audit.clone(),
            ws.clone(),
            notifications.clone(),
        );
        let digest = DigestService::new(
            db.clone(),
            settings.clone(),
            audit.clone(),
            notifications.clone(),
        )
        .with_ai(ai.clone());
        let telegram = TelegramBotService::new(
            db.clone(),
            crypto.clone(),
            audit.clone(),
            ai.clone(),
            rag.clone(),
            pipeline.clone(),
            chat_agent.clone(),
            digest.clone(),
            ws.clone(),
            shutdown_token.clone(),
        )
        .with_outbound(outbound.clone());
        let stream_tickets = StreamTicketStore::new();
        let oauth_states = OAuthStateStore::new();
        let updater = UpdaterService::new();

        let resolved_langs = langs_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("langs"));

        tracing::info!(
            data_dir = %data_dir.display(),
            langs_dir = %resolved_langs.display(),
            started_at_iso = %now_iso(),
            "AppState initialized"
        );

        Ok(Self {
            started_at: Instant::now(),
            data_dir: data_dir.to_path_buf(),
            langs_dir: resolved_langs,
            db,
            crypto,
            settings,
            audit,
            ssrf,
            ws,
            storage,
            ocr,
            parser,
            ai_queue,
            ai,
            vision_ocr,
            rag,
            owa_sessions,
            webhooks,
            notifications,
            pipeline,
            outbound,
            projects,
            project_brain,
            chat_agent,
            sla,
            digest,
            telegram,
            updater,
            stream_tickets,
            oauth_states,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            restart_requested: Arc::new(AtomicBool::new(false)),
            shutdown_token,
        })
    }

    pub fn with_langs_dir(mut self, langs_dir: PathBuf) -> Self {
        self.langs_dir = langs_dir;
        self
    }

    pub fn with_updater(mut self, updater: UpdaterService) -> Self {
        self.updater = updater;
        self
    }
}
