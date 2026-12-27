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

    let state = AppState {
        config: config.clone(),
        db,
        storage,
        guard,
        ws: ws_hub,
        push,
    };

    // Background worker: finalize expired communist votes + clean up expired files
    let worker_state = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        let mut sweep = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tokio::select! {
                _=tick.tick()=>{},
                _=sweep.tick()=>{
                    if let Err(e)=sweep_unused(&worker_state.db).await{tracing::warn!(error=%e,"Cleanup deferred");}
                    continue;
                }
            }
            routes::votes::finalize_expired_votes(&worker_state).await;
            routes::calls::finalize_idle_solo_calls(&worker_state).await;
            worker_state.guard.prune();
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

async fn sweep_unused(db: &sqlx::PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM refresh_sessions WHERE expires_at<NOW() OR revoked_at<NOW()-interval '1 day'",
    )
    .execute(db)
    .await?;
    let mut tx = db.begin().await?;
    let ids:Vec<uuid::Uuid>=sqlx::query_scalar(
        "WITH used AS MATERIALIZED (
            SELECT image_file AS id FROM messages WHERE image_file IS NOT NULL
            UNION SELECT (a->>'id')::uuid FROM messages m CROSS JOIN LATERAL jsonb_array_elements(m.attachments) a
         )
         SELECT f.id FROM files f WHERE f.chat_id IS NOT NULL AND f.created_at<NOW()-interval '7 days'
         AND (f.expires_at IS NULL OR f.expires_at>NOW())
         AND NOT EXISTS (SELECT FROM used WHERE id=f.id)
         LIMIT 500 FOR UPDATE SKIP LOCKED").fetch_all(&mut *tx).await?;
    if !ids.is_empty() {
        sqlx::query("UPDATE files f SET expires_at=NOW() WHERE f.id=ANY($1)
             AND NOT EXISTS (SELECT FROM messages m WHERE m.chat_id=f.chat_id
               AND (m.image_file=f.id OR m.attachments @> jsonb_build_array(jsonb_build_object('id', f.id))))")
             .bind(ids).execute(&mut *tx).await?;
    }
    tx.commit().await
}

async fn cleanup_expired_files(state: &AppState) {
    let rows: Vec<(uuid::Uuid, String)> = match sqlx::query_as(
        "SELECT id, storage_key FROM files WHERE expires_at IS NOT NULL AND expires_at <= NOW() ORDER BY expires_at LIMIT 100",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(_) => return,
    };

    for (id, key) in rows {
        if let Err(e) = state.storage.delete(&key).await {
            tracing::warn!(%id,code=e.code,"File deletion will be retried");
            let _ = sqlx::query("UPDATE files SET expires_at=clock_timestamp() WHERE id=$1")
                .bind(id)
                .execute(&state.db)
                .await;
            continue;
        }
        let _ = sqlx::query("DELETE FROM files WHERE id = $1")
            .bind(id)
            .execute(&state.db)
            .await;
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
