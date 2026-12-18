use super::{Error, Result, Store};
use crate::store::Statement;
use crate::{
    access::token_hash,
    account::{Profile, User, uuid},
};
use sqlx::{Row, postgres::PgRow};

fn profile(row: PgRow) -> sqlx::Result<User> {
    let first_name: String = row.try_get("first_name")?;
    let last_name: String = row.try_get("last_name")?;
    Ok(User {
        id: row.try_get("id")?,
        uuid: row.try_get("uuid")?,
        username: row.try_get("username")?,
        email: row.try_get("email")?,
        full_name: format!("{first_name} {last_name}").trim().to_owned(),
        first_name,
        last_name,
        phone: row.try_get("phone")?,
        is_active: row.try_get("is_active")?,
        roles: row.try_get("roles")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        last_login_at: row.try_get("last_login_at")?,
    })
}

impl Store {
    pub async fn user(&self, id: i64) -> Result<User> {
        Ok(sqlx::query(self.sql(Statement::UsersFind))
            .bind(id)
            .try_map(profile)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn users(&self, limit: Option<u32>, offset: i64) -> Result<(Vec<User>, Option<i64>)> {
        let list = sqlx::query(self.sql(Statement::UsersList))
            .bind(limit.map(i64::from))
            .bind(offset)
            .try_map(profile);
        if limit.is_none() {
            return Ok((list.fetch_all(&self.pool).await?, None));
        }

        // Count and page must use the same snapshot, even for an empty page.
        let mut session = self.session();
        let mut tx = session
            .begin_with(Some(self.sql(Statement::UsersBeginPage).to_owned()))
            .await?;
        let users = list.fetch_all(&mut *tx).await?;
        let total = sqlx::query_scalar(self.sql(Statement::UsersCount))
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok((users, Some(total)))
    }

    pub async fn create_user(&self, fields: Profile, password_hash: String) -> Result<User> {
        Ok(sqlx::query(self.sql(Statement::UsersInsert))
            .bind(uuid())
            .bind(fields.username)
            .bind(fields.email)
            .bind(password_hash)
            .bind(fields.first_name.unwrap_or_default())
            .bind(fields.last_name.unwrap_or_default())
            .bind(fields.phone)
            .bind(fields.is_active.unwrap_or(true))
            .try_map(profile)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn update_user(
        &self,
        id: i64,
        fields: Profile,
        password_hash: Option<String>,
    ) -> Result<User> {
        let mut session = self.session();
        let mut tx = session.begin().await?;
        let user = sqlx::query(self.sql(Statement::UsersUpdate))
            .bind(id)
            .bind(fields.username)
            .bind(fields.email)
            .bind(password_hash)
            .bind(fields.first_name)
            .bind(fields.last_name)
            .bind(fields.phone)
            .bind(fields.is_active)
            .try_map(profile)
            .fetch_one(&mut *tx)
            .await?;
        // A new statement after locking the user sees any racing login that
        // committed while the profile update was waiting for that row.
        sqlx::query(self.sql(Statement::UsersRevoke))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(user)
    }

    pub async fn delete_user(&self, id: i64) -> Result<()> {
        let result = sqlx::query(self.sql(Statement::UsersDelete))
            .bind(id)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    pub async fn credentials(&self, name: &str) -> Result<Option<(i64, String)>> {
        Ok(sqlx::query_as(self.sql(Statement::UsersCredentials))
            .bind(name)
            .fetch_optional(&self.pool)
            .await?)
    }

    pub async fn record_login(
        &self,
        id: i64,
        name: &str,
        password_hash: &str,
        token: &str,
    ) -> Result<bool> {
        let result = sqlx::query(self.sql(Statement::UsersRecordLogin))
            .bind(id)
            .bind(name)
            .bind(password_hash)
            .bind(token_hash(token))
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() == 1)
    }
}
