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

use futures_util::{FutureExt, StreamExt};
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
                eprintln!("[SEIKA-SRV-9006] config error: {e}");
                std::process::exit(1);
            }
        }
    }

    let config = match Config::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            tracing::error!(code = "SEIKA-SRV-9006", error = %e, "invalid server configuration");
            std::process::exit(1);
        }
    };

    let storage = Storage::new(config.storage_mode.clone(), config.storage_key);
    if let Err(e) = storage.ensure_ready().await {
        tracing::error!(code = "SEIKA-SRV-9007", error = %e.message, "storage initialization failed");
        std::process::exit(1);
    }

    let db = match db::connect_and_migrate(&config).await {
        Ok(pool) => pool,
        Err(e) => {
            tracing::error!(code = "SEIKA-SRV-9008", error = %e, "database initialization failed");
            std::process::exit(1);
        }
    };

    let guard = Arc::new(SecurityGuard::new(
        config.rate_limit_per_minute,
        config.login_lockout_attempts,
        config.login_lockout_seconds,
    ));
    let ws_hub = WsHub::new(config.redis_url.as_deref(), db.clone());
    let push = PushDispatcher::new(config.ntfy_url.clone(), config.ntfy_token.clone());

    let state = AppState {
        config: config.clone(),
        db,
        storage,
        guard,
        ws: ws_hub,
        push,
    };

    tokio::spawn(state.push.clone().run(state.db.clone()));
    let calls = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            routes::calls::finalize_idle_solo_calls(&calls).await;
        }
    });
    let votes = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        loop {
            tick.tick().await;
            votes.guard.prune();
            routes::votes::finalize_expired_votes(&votes).await;
        }
    });
    let storage = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut sweep = tokio::time::interval(Duration::from_secs(3600));
        loop {
            tokio::select! {
                _=tick.tick()=>cleanup_expired_files(&storage).await,
                _=sweep.tick()=>{
                    if let Err(e)=sweep_unused(&storage.db).await{tracing::warn!(code="SEIKA-SRV-9013",error=%e,"Cleanup deferred");}
                }
            }
        }
    });

    let public_app = routes::build_public_router(state.clone());
    let admin_app = routes::build_admin_router(state);

    let public_listener = TcpListener::bind(config.public_bind)
        .await
        .expect("[SEIKA-SRV-9009] failed to bind PUBLIC_BIND_ADDR");
    let admin_listener = TcpListener::bind(config.admin_bind)
        .await
        .expect("[SEIKA-SRV-9010] failed to bind ADMIN_BIND_ADDR");

    tracing::info!(
        public_addr = %config.public_bind,
        admin_addr = %config.admin_bind,
        domain = %config.domain,
        registration_mode = ?config.registration_mode,
        "seika-server listening"
    );

    let shutdown = shutdown_signal().shared();
    let public_srv =
        axum::serve(public_listener, public_app).with_graceful_shutdown(shutdown.clone());
    let admin_srv = axum::serve(admin_listener, admin_app).with_graceful_shutdown(shutdown.clone());
    let servers = async { tokio::try_join!(public_srv, admin_srv) };
    tokio::pin!(servers);
    let result = tokio::select! {
        result=&mut servers=>result,
        _=shutdown=>{
            // Leave time for the container runtime to stop the process normally.
            match tokio::time::timeout(Duration::from_secs(8),servers).await {
                Ok(result)=>result,
                Err(_)=> {
                    tracing::warn!(code="SEIKA-SRV-9003","Shutdown grace period elapsed");
                    return;
                }
            }
        }
    };
    if let Err(e) = result {
        tracing::error!(code = "SEIKA-SRV-9011", error = %e, "server error");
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
    let ids: Vec<uuid::Uuid> = match sqlx::query_scalar(
        "SELECT id FROM files WHERE expires_at<=NOW() ORDER BY expires_at LIMIT 100",
    )
    .fetch_all(&state.db)
    .await
    {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(code="SEIKA-SRV-3003",error=%e,"Cleanup deferred");
            return;
        }
    };
    futures_util::stream::iter(ids)
        .for_each_concurrent(4, |id| async move {
            if let Err(e) = delete_expired_file(state, id).await {
                tracing::warn!(%id,code="SEIKA-SRV-3003",error=%e,"Cleanup deferred");
            }
        })
        .await;
}

async fn delete_expired_file(state: &AppState, id: uuid::Uuid) -> Result<(), sqlx::Error> {
    let mut tx = state.db.begin().await?;
    // Only the configured lifetime may expire a referenced file. Reuse rejects expired rows.
    let key: Option<String>=sqlx::query_scalar(
        "SELECT storage_key FROM files WHERE id=$1 AND expires_at<=clock_timestamp() FOR UPDATE SKIP LOCKED"
    ).bind(id).fetch_optional(&mut *tx).await?;
    let Some(key) = key else { return Ok(()) };
    if matches!(
        tokio::time::timeout(Duration::from_secs(8), state.storage.delete(&key)).await,
        Ok(Ok(()))
    ) {
        sqlx::query("DELETE FROM files WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    } else {
        tracing::warn!(%id,code="SEIKA-SRV-3002","File deletion will be retried");
        sqlx::query("UPDATE files SET expires_at=clock_timestamp() WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term =
            signal(SignalKind::terminate()).expect("[SEIKA-SRV-9012] install SIGTERM listener");
        tokio::select! {
            _=term.recv()=>{},
            _=tokio::signal::ctrl_c()=>{},
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}
