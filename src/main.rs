mod auth;
mod config;
mod db;
mod errors;
mod i18n;
mod livekit;
mod push;
mod routes;
mod state;
mod storage;
mod webhooks;
mod ws;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

use crate::auth::SecurityGuard;
use crate::config::Config;
use crate::push::PushDispatcher;
use crate::state::AppState;
use crate::storage::Storage;
use crate::webhooks::WebhookClient;
use crate::ws::WsHub;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .json()
        .init();

    if std::env::args().any(|a| a == "--version") {
        println!("seika-server {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if std::env::args().any(|a| a == "--check-config") {
        match Config::from_env() {
            Ok(_) => {
                println!("config ok");
                return;
            }
            Err(e) => {
                eprintln!("config error: {e}");
                std::process::exit(1);
            }
        }
    }

    let config = match Config::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            tracing::error!(error = %e, "invalid server configuration");
            std::process::exit(1);
        }
    };

    let storage = Storage::new(config.storage_mode.clone(), config.storage_key);
    if let Err(e) = storage.ensure_ready().await {
        tracing::error!(error = %e.message, "storage initialization failed");
        std::process::exit(1);
    }

    let db = match db::connect_and_migrate(&config).await {
        Ok(pool) => pool,
        Err(e) => {
            tracing::error!(error = %e, "database initialization failed");
            std::process::exit(1);
        }
    };

    let guard = Arc::new(SecurityGuard::new(
        config.rate_limit_per_minute,
        config.login_lockout_attempts,
        config.login_lockout_seconds,
    ));
    let ws_hub = WsHub::new(config.redis_url.as_deref());
    let push = PushDispatcher::new(config.ntfy_url.clone(), config.ntfy_token.clone());
    let webhooks = WebhookClient::new(config.webhook_allowed_private_hosts.clone());

    let state = AppState {
        config: config.clone(),
        db,
        storage,
        guard,
        ws: ws_hub,
        push,
        webhooks,
    };

    // Background worker: finalize expired communist votes + clean up expired files/messages + retry bot webhooks
    let worker_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            tick.tick().await;
            routes::votes::finalize_expired_votes(&worker_state).await;
            routes::calls::finalize_idle_solo_calls(&worker_state).await;
            routes::bots::cleanup_expired_messages(&worker_state).await;
            routes::bots::process_pending_deliveries(&worker_state).await;
            cleanup_expired_files(&worker_state).await;
        }
    });

    let public_app = routes::build_public_router(state.clone());
    let admin_app = routes::build_admin_router(state);

    let public_listener = TcpListener::bind(config.public_bind)
        .await
        .expect("failed to bind PUBLIC_BIND_ADDR");
    let admin_listener = TcpListener::bind(config.admin_bind)
        .await
        .expect("failed to bind ADMIN_BIND_ADDR");

    tracing::info!(
        public_addr = %config.public_bind,
        admin_addr = %config.admin_bind,
        domain = %config.domain,
        registration_mode = ?config.registration_mode,
        "seika-server listening"
    );

    let public_srv =
        axum::serve(public_listener, public_app).with_graceful_shutdown(shutdown_signal());
    let admin_srv =
        axum::serve(admin_listener, admin_app).with_graceful_shutdown(shutdown_signal());

    if let Err(e) = tokio::try_join!(public_srv, admin_srv) {
        tracing::error!(error = %e, "server error");
        std::process::exit(1);
    }
}

async fn cleanup_expired_files(state: &AppState) {
    let rows: Vec<(uuid::Uuid, String)> = match sqlx::query_as(
        "SELECT id, storage_key FROM files WHERE expires_at IS NOT NULL AND expires_at <= NOW() LIMIT 100",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(_) => return,
    };

    for (id, key) in rows {
        let _ = state.storage.delete(&key).await;
        let _ = sqlx::query("DELETE FROM files WHERE id = $1")
            .bind(id)
            .execute(&state.db)
            .await;
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
