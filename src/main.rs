use axum::{routing::get, Json, Router};
use entry::handler::EntryHandler;
use entry::manager::biz::EntryBiz;
use entry::manager::client::notification::GrpcNotificationSink;
use entry::manager::client::BudgetClient;
use entry::manager::repository::EntryRepository;
use entry::manager::scheduler;
use entry::pb::service::entry::entry_service_server::EntryServiceServer;
use std::{net::SocketAddr, sync::Arc};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let rust_log = std::env::var("RUST_LOG").ok();
    philand_logging::init("entry", rust_log.as_deref().or(Some("entry=debug")));

    let app_info = philand_application::from_env_with_prefix("ENTRY_APP");
    tracing::info!("starting {}", app_info.user_agent());

    let database_url =
        std::env::var("DATABASE_URL").map_err(|_| anyhow::anyhow!("DATABASE_URL not set"))?;
    let grpc_host = std::env::var("GRPC_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let grpc_port: u16 = std::env::var("GRPC_PORT")
        .unwrap_or_else(|_| "50105".to_string())
        .parse()?;
    let http_host = std::env::var("HTTP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let http_port: u16 = std::env::var("HTTP_PORT")
        .unwrap_or_else(|_| "9105".to_string())
        .parse()?;
    let budget_url =
        std::env::var("BUDGET_GRPC_URL").unwrap_or_else(|_| "http://127.0.0.1:50103".to_string());

    let repo = EntryRepository::new(&database_url)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to init repository: {e}"))?;
    tracing::info!("Storage initialized");

    let budget_channel = philand_application::connect::connect_default(&budget_url)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to connect to budget gRPC: {e}"))?;
    let budget_client = BudgetClient::from_channel(budget_channel);
    tracing::info!("Budget gRPC client connected to {}", budget_url);

    let repo = Arc::new(repo);

    let scheduler_repo = Arc::clone(&repo);

    // Notifications (plan 2026-11-09): off unless NOTIFY_PUBLISH_ENABLED.
    let (_notify_shutdown_tx, notify_shutdown_rx) = tokio::sync::watch::channel(false);
    let notify_cfg = philand_configs::NotifyPublisherConfig::from_env()
        .map_err(|e| anyhow::anyhow!("Failed to load notification publisher config: {e}"))?;
    let mut biz = EntryBiz::new_with_arc(repo, budget_client);
    if notify_cfg.enabled {
        let pool = sqlx::MySqlPool::connect(&database_url)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to open notify outbox pool: {e}"))?;
        let outbox = philand_event::MySqlOutbox::new(pool.clone(), "entry_notify_outbox")?;
        let sink = Arc::new(GrpcNotificationSink::new(
            &notify_cfg.notification_grpc_url,
            &notify_cfg.internal_token,
        )?);
        tokio::spawn(philand_event::run_outbox_drainer(
            Arc::new(outbox.clone()),
            sink,
            philand_event::DrainerConfig::from_env(),
            notify_shutdown_rx,
        ));
        biz = biz.with_notifier(entry::manager::notifier::Notifier::new(outbox, pool));
        tracing::info!("notification publishing enabled");
    }
    let biz = Arc::new(biz);

    // Spawn recurring entry scheduler (runs every hour). RECURRING_V2 re-checks the
    // creator's permission through EntryBiz before each spawn.
    let guard: Arc<dyn scheduler::RecurringGuard> = biz.clone();
    tokio::spawn(async move {
        scheduler::run(scheduler_repo, guard).await;
    });
    tracing::info!("Recurring entry scheduler started");

    let grpc_handler = EntryHandler::new(biz);

    let grpc_addr: SocketAddr = format!("{grpc_host}:{grpc_port}").parse()?;
    let grpc_server = tonic::transport::Server::builder()
        .add_service(EntryServiceServer::new(grpc_handler))
        .serve(grpc_addr);
    tracing::info!("gRPC server listening on {}", grpc_addr);

    let http_addr: SocketAddr = format!("{http_host}:{http_port}").parse()?;
    let http_app = Router::new().route("/health", get(health_check));
    let http_listener = tokio::net::TcpListener::bind(http_addr).await?;
    tracing::info!("HTTP server listening on {}", http_addr);

    tokio::select! {
        res = grpc_server => { if let Err(e) = res { tracing::error!("gRPC error: {}", e); } }
        res = axum::serve(http_listener, http_app) => { if let Err(e) = res { tracing::error!("HTTP error: {}", e); } }
    }
    Ok(())
}

async fn health_check() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "status": "ok", "service": "entry" }))
}
