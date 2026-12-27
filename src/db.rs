use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use crate::auth::{generate_totp_secret, hash_password};
use crate::config::Config;

pub async fn connect_and_migrate(config: &Config) -> Result<PgPool, String> {
    let pool = PgPoolOptions::new()
        .max_connections(30)
        .connect(&config.database_url)
        .await
        .map_err(|e| format!("failed to connect to PostgreSQL: {e}"))?;

    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);

    // Accept the known pre-squash schema without rewriting the applied history.
    let applied: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .map_err(|e| e.to_string())?;
    if applied {
        let legacy:Option<Vec<u8>>=sqlx::query_scalar(
            "SELECT checksum FROM _sqlx_migrations WHERE version=1 AND success
             AND encode(checksum,'hex')='bae519958ede8a96891eae2e64aba399431fb2a5237c4504f2ca59e3fa566142593147faa1fc2400f582f926bc28613f'
             AND EXISTS (SELECT FROM _sqlx_migrations WHERE version=3 AND success
             AND encode(checksum,'hex')='311f56c6133fc1c6584b587299e1093c711cba4aebdfb7d7409770a8b0b1f5a8c4d0b302887f5644450cd07b71db674d')
             AND EXISTS (SELECT FROM information_schema.columns WHERE table_schema=current_schema()
               AND table_name='bots' AND column_name='username' AND is_nullable='NO')
             AND to_regclass('idx_bots_username_lower') IS NOT NULL"
        ).fetch_optional(&pool).await.map_err(|e|e.to_string())?;
        if let Some(checksum) = legacy
            && let Some(base) = migrator
                .migrations
                .to_mut()
                .iter_mut()
                .find(|m| m.version == 1)
        {
            base.checksum = checksum.into();
        }
    }

    migrator
        .run(&pool)
        .await
        .map_err(|e| format!("failed to run migrations: {e}"))?;

    bootstrap_root(&pool, config).await?;
    Ok(pool)
}

async fn bootstrap_root(pool: &PgPool, config: &Config) -> Result<(), String> {
    let existing: Option<(Uuid,)> =
        sqlx::query_as("SELECT id FROM users WHERE is_root = TRUE LIMIT 1")
            .fetch_optional(pool)
            .await
            .map_err(|e| format!("failed to check root user: {e}"))?;

    if existing.is_some() {
        return Ok(());
    }

    let password = config
        .root_password
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or("Set SEIKA_ROOT_PASSWORD before the first start")?;
    let hash = hash_password(password).map_err(|e| e.message)?;
    let totp_secret = generate_totp_secret();
    let id = Uuid::now_v7();

    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, is_root, totp_secret, totp_verified, gender)
         VALUES ($1, $2, $3, $4, TRUE, $5, FALSE, 'male')",
    )
    .bind(id)
    .bind(&config.root_username)
    .bind("Root Administrator")
    .bind(hash)
    .bind(totp_secret)
    .execute(pool)
    .await
    .map_err(|e| format!("failed to create bootstrap root account: {e}"))?;

    tracing::info!(username = %config.root_username, "created bootstrap root account (TOTP enrollment required on first login)");
    Ok(())
}

pub async fn record_audit(
    pool: &PgPool,
    actor_id: Option<Uuid>,
    action: &str,
    target_type: &str,
    target_id: &str,
    details: serde_json::Value,
) {
    let _ = sqlx::query(
        "INSERT INTO audit_logs (id, actor_id, action, target_type, target_id, details)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Uuid::now_v7())
    .bind(actor_id)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(details)
    .execute(pool)
    .await;
}
