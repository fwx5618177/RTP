use super::{Result, Store};
use crate::store::Statement;
use serde_json::Value;

impl Store {
    pub async fn set_value(&self, key: &str, value: Value, ttl: Option<u32>) -> Result<()> {
        sqlx::query(self.sql(Statement::CachePurge))
            .execute(&self.pool)
            .await?;
        sqlx::query(self.sql(Statement::CacheSet))
            .bind(key)
            // SQLx otherwise binds JSONB, which rejects escaped NULs in strings.
            .bind(value.to_string())
            .bind(ttl.map(i64::from))
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn value(&self, key: &str) -> Result<Option<Value>> {
        Ok(sqlx::query_scalar(self.sql(Statement::CacheGet))
            .bind(key)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn has_value(&self, key: &str) -> Result<bool> {
        Ok(sqlx::query_scalar(self.sql(Statement::CacheExists))
            .bind(key)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn remove_value(&self, key: &str) -> Result<()> {
        sqlx::query(self.sql(Statement::CacheDelete))
            .bind(key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}
