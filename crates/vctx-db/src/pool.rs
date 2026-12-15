//! Connection pool wrapper.

use sqlx::postgres::{PgPool, PgPoolOptions};
use std::time::Duration;

/// The database handle shared by all storage modules and the server.
#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    /// Connect with retry: the server commonly starts next to its database
    /// container and should wait, not crash-loop.
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let mut last = None;
        for attempt in 1..=10 {
            match PgPoolOptions::new()
                .max_connections(16)
                .acquire_timeout(Duration::from_secs(5))
                .connect(url)
                .await
            {
                Ok(pool) => {
                    sqlx::query("SELECT 1").execute(&pool).await?;
                    tracing::info!("connected to postgres");
                    return Ok(Self { pool });
                }
                Err(e) => {
                    tracing::warn!(attempt, error = %e, "postgres not ready, retrying");
                    last = Some(e);
                    tokio::time::sleep(Duration::from_millis(750)).await;
                }
            }
        }
        anyhow::bail!("could not connect to postgres: {last:?}")
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}
