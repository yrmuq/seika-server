use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use crate::auth::{generate_random_token, generate_totp_secret, hash_password};
use crate::config::Config;

pub async fn connect_and_migrate(config: &Config) -> Result<PgPool, String> {
    let pool = PgPoolOptions::new()
        .max_connections(30)
        .connect(&config.database_url)
        .await
        .map_err(|e| format!("failed to connect to PostgreSQL: {e}"))?;

    let mut migrator = sqlx::migrate!("./migrations");
    migrator.set_ignore_missing(true);

    // Keep already-migrated dev databases working seamlessly after squashing 0003 into 0001.
    if let Ok(Some((true,))) = sqlx::query_as::<_, (bool,)>(
        "SELECT EXISTS (
             SELECT 1 FROM information_schema.tables
             WHERE table_schema = 'public' AND table_name = '_sqlx_migrations'
         )",
    )
    .fetch_optional(&pool)
    .await
    {
        let _ = sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 3")
            .execute(&pool)
            .await;
        if let Some(m1) = migrator.iter().find(|m| m.version == 1) {
            let _ = sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = 1")
                .bind(m1.checksum.as_ref())
                .execute(&pool)
                .await;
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

    let password = match &config.root_password {
        Some(p) => p.clone(),
        None => {
            let generated = generate_random_token(16);
            tracing::warn!(
                username = %config.root_username,
                generated_password = %generated,
                "SEIKA_ROOT_PASSWORD was empty; generated one-time bootstrap root password"
            );
            generated
        }
    };

    let hash = hash_password(&password).map_err(|e| e.message)?;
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
